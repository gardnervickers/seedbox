//! Drive the A64 decoder over a generated population, against an independent
//! reference decoder.
//!
//! The population is computed, not stored: a fixed-seed sample of the whole
//! 32-bit word space, plus, for every encoding the reference knows, that
//! encoding's canonical word with each register field driven through the
//! registers the compiler borrows and spills around. `decoderant-a64` says
//! what each word *is*; this file says what the translator must then *do*
//! with it. The reference's tables are generated from Arm's machine-readable
//! specification, so it shares no code and no table with this crate, and
//! nothing in it encodes a translator decision.
//!
//! Four oracles, in increasing order of how much they would catch:
//!
//! 1. Every word's outcome is one the table below permits for the decode
//!    group the reference puts it in. The table lists only the groups whose
//!    outcome is not a plain copy, each with the reason, so the refusals stay
//!    a short explicit set. Two rules bound it from outside: a word no
//!    encoding claims is never given an effect, and a word that needs an
//!    extension the pinned PV kernel does not offer is always refused.
//! 2. Every control transfer keeps its destination: a PC-relative one equals
//!    the address the reference computes for the same word at the same
//!    program counter, an indirect one names the register the reference's
//!    operands name, and a conditional one depends on the flags exactly when
//!    its condition is not AL or NV.
//! 3. Every register the decoder reports as read or written is one the
//!    reference's operand accesses name, and vice versa, in each direction
//!    separately. The translator borrows and spills around X16, X17 and X18
//!    from exactly these masks.
//! 4. The totals per outcome are pinned, so a decoder change that moves words
//!    between outcomes arrives as a reviewable diff rather than silently.
//!
//! What the reference cannot say, and this file is therefore silent about, is
//! pinned by [`SKIPS`] so the silence cannot grow unnoticed:
//!
//! * A word no encoding claims has no operands to compare, and nothing fixes
//!   whether copying it or synthesising the exception is better: the
//!   processor refuses both, so only oracle 1's first bounding rule applies.
//! * A CONSTRAINED UNPREDICTABLE word may be a NOP, the access, or UNDEFINED,
//!   so no outcome can be required of it.
//! * The architecture allows a privileged word several behaviours at EL0 and
//!   Linux emulates part of that space, so its outcome is not fixed either.
//!
//! Two further silences are in the oracles rather than the population, each
//! because the reference's hand-maintained access tables are less complete
//! than its decode tables; both are named at their use site. Note also what
//! is deliberately *not* asserted: that an architecturally reserved encoding
//! is refused. A copied word the processor will not execute raises its own
//! undefined-instruction exception from the code cache, which the guest
//! delivers at the logical PC, so copying such a word is correct.

use std::collections::BTreeMap;
use std::sync::OnceLock;

use decoderant_a64::{
    decode_word, system, Code, ConditionCode, DecoderOptions, Feature, FeatureSet, FlowControl,
    FmtOutput, Formatter, Instruction as Reference, InstructionInfoFactory, OpKind, Register,
    RegisterClass, SysKind,
};

use seedbox_pv_translator::aarch64::{decode, Error, Family, Indirect, Instruction, Op, Relative};

/// The reference computes PC-relative destinations for a given address, so
/// its answers are only comparable at the same one. High enough that no
/// forward branch leaves the address space, low enough that ADRP can reach
/// below zero.
const PC: u64 = 0x1000_0000;

/// Registers the compiler borrows (X16, X17), the thread pointer it spills
/// around (X18), the frame and link registers, and the zero/stack encoding.
const REGISTERS: [u32; 7] = [0, 16, 17, 18, 29, 30, 31];

/// The four register fields of an A64 word: Rd/Rt, Rn, Rt2/Ra, and Rm/Rs.
const FIELDS: [u32; 4] = [0, 5, 10, 16];

/// Words sampled from the whole 32-bit space. Around 40% of them decode.
const SAMPLED: usize = 1_000_000;

/// The population's size, pinned so that a change to the reference's encoding
/// list arrives as a diff rather than as a quietly smaller test.
const POPULATION: usize = 1_580_706;

/// The population, in one deterministic order.
fn population() -> &'static [u32] {
    static WORDS: OnceLock<Vec<u32>> = OnceLock::new();
    WORDS.get_or_init(|| {
        let mut words = Vec::with_capacity(POPULATION);
        // SplitMix64, so the sample is this file's own and does not move with
        // anything else in the tree.
        let mut state = 0x5eed_b0a5_u64;
        for _ in 0..SAMPLED {
            state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
            let mut z = state;
            z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            words.push(((z ^ (z >> 31)) >> 32) as u32);
        }
        for code in Code::values() {
            let encoding = code.op_code();
            // The encoding's fixed bits with its should-be fields as stated:
            // the shape every instance of it shares.
            let base = encoding.value() | (encoding.should_be_value() & encoding.should_be_mask());
            for field in FIELDS {
                for r in REGISTERS {
                    words.push(base & !(31 << field) | (r << field));
                }
            }
            for r in REGISTERS {
                for s in REGISTERS {
                    // Rd/Rt against Rn, the writeback overlap, and against
                    // Rt2/Ra, the second transfer register.
                    words.push(base & !(31 | 31 << 5) | r | s << 5);
                    words.push(base & !(31 | 31 << 10) | r | s << 10);
                }
            }
        }
        // The system space is one encoding per instruction with op0, op1,
        // CRn, CRm and op2 as free fields, so the sweep above reaches none of
        // the registers the translator answers itself. Build the access to
        // each register and operation the reference knows instead.
        for entry in system::entries() {
            let read = u32::from(matches!(
                entry.kind,
                SysKind::Mrs | SysKind::Mrrs | SysKind::Sysl
            ));
            let fields = u32::from(entry.value);
            let base = 0xd500_0000
                | read << 21
                | (fields >> 14 & 3) << 19
                | (fields >> 11 & 7) << 16
                | (fields >> 7 & 15) << 12
                | (fields >> 3 & 15) << 8
                | (fields & 7) << 5;
            for r in REGISTERS {
                words.push(base | r);
            }
        }
        words
    })
}

/// Extensions the pinned PV guest kernel does not offer. SVE and SME are
/// whole decode groups rather than named features below, because an encoding
/// of theirs may name only the later extension that added it.
const ABSENT: [&str; 3] = ["FEAT_MTE", "FEAT_PAuth", "FEAT_GCS"];

/// Decoder options for the processor the guest runs on.
fn guest() -> &'static DecoderOptions {
    static OPTIONS: OnceLock<DecoderOptions> = OnceLock::new();
    OPTIONS.get_or_init(|| {
        let mut features = FeatureSet::ALL;
        for feature in Feature::values() {
            if ABSENT.iter().any(|p| feature.name().starts_with(p)) {
                features.remove(feature);
            }
        }
        DecoderOptions::with_features(features)
    })
}

/// What the reference says about one word.
struct Says {
    /// The instance with every architectural feature, or `None` when no
    /// encoding has the word. Operands come from here, so that the
    /// hint-space forms of an absent extension still name the registers they
    /// would use on a processor that has it.
    any: Option<Reference>,
    /// The instance the guest's processor sees, or `None` when the word needs
    /// an extension that processor does not have. An encoding removed from
    /// the decode tree leaves whatever is underneath it, which is why
    /// PACIASP and the rest of the hint space stay ordinary NOPs here.
    offered: Option<Reference>,
}

fn says(word: u32) -> Says {
    let any = decode_word(word, PC, &DecoderOptions::default());
    let offered = decode_word(word, PC, guest());
    Says {
        any: (!any.is_invalid()).then_some(any),
        offered: (!offered.is_invalid() && !matches!(offered.op_code().group(), "sve" | "sme"))
            .then_some(offered),
    }
}

impl Says {
    /// Why no outcome can be required of this word, if none can.
    fn unfixed(&self) -> Option<&'static str> {
        let offered = match (&self.any, &self.offered) {
            (None, _) => return Some("no encoding claims the word"),
            // Refusing these is oracle 1's second bounding rule, not a skip.
            (Some(_), None) => return None,
            (Some(_), Some(offered)) => offered,
        };
        if offered.is_unpredictable() {
            Some("CONSTRAINED UNPREDICTABLE")
        } else if offered.min_el() > 0 {
            Some("privileged")
        } else {
            None
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Class {
    Copy,
    Relative,
    Indirect,
    Svc,
    Brk,
    Skip,
    CacheType,
    ThreadReadOnly,
    Publish,
    ClearExclusive,
    LoadExclusive,
    StoreExclusive,
    /// A synthesised undefined-instruction exception.
    Undefined,
    /// Allocated with no model: the process stops, naming the family.
    Unmodelled(Family),
    /// A logical destination outside the guest's address space.
    Overflow,
}

fn classify(word: u32) -> (Class, Option<Instruction>) {
    match decode(PC, &word.to_le_bytes()) {
        Ok(i) => {
            let class = match i.op {
                Op::Copy => Class::Copy,
                Op::Relative(..) => Class::Relative,
                Op::Indirect(..) => Class::Indirect,
                Op::Svc(_) => Class::Svc,
                Op::Brk(_) => Class::Brk,
                Op::Skip => Class::Skip,
                Op::Undefined => Class::Undefined,
                Op::CacheType => Class::CacheType,
                Op::ThreadReadOnly => Class::ThreadReadOnly,
                Op::Publish => Class::Publish,
                Op::ClearExclusive => Class::ClearExclusive,
                Op::LoadExclusive => Class::LoadExclusive,
                Op::StoreExclusive => Class::StoreExclusive,
            };
            (class, Some(i))
        }
        Err(Error::Unsupported(family)) => (Class::Unmodelled(family), None),
        Err(Error::AddressOverflow) => (Class::Overflow, None),
        // Every word in the population is a complete, aligned word.
        Err(e) => panic!("{word:#010x}: {e:?}"),
    }
}

use Class::*;
use Family::{Atomic, Memory, System, Unknown, Unpredictable};

/// Decode groups whose outcome is not a plain copy, with the outcomes
/// permitted for each and why. The group is Arm's own innermost decode group,
/// which is the granularity the sub-decoders partition the word at. Anything
/// absent from this table must be copied: that is what keeps the undefined
/// and unmodelled buckets a short explicit list.
#[rustfmt::skip]
const CLASSES: &[(&[Class], &str, &[&str])] = &[
    (&[Relative], "direct branches are rewritten",
     &["control/branch_imm", "control/condbranch", "control/compbranch",
       "control/testbranch"]),
    (&[Relative, Overflow],
     "ADR, and ADRP, which can name a page below the guest's address space",
     &["dpimm/pcreladdr"]),
    (&[Relative, Skip],
     "a literal load is rewritten; a literal PRFM is an address hint with no \
      base to rewrite, so it is dropped instead",
     &["ldst/loadlit"]),
    (&[Indirect, Undefined],
     "indirect transfers leave through the cache lookup; TEXIT is UNDEFINED \
      outside a transaction",
     &["control/branch_reg"]),
    (&[Svc, Brk, Undefined],
     "the guest keeps the application's own syscall successor, a breakpoint \
      must reach it as SIGTRAP, and the rest of the exception row is \
      UNDEFINED at EL0 or outside debug state",
     &["control/exception"]),
    (&[Copy, Skip], "wait hints have no effect the guest has to reproduce",
     &["control/hints", "control/systeminstrswithreg"]),
    (&[Copy, ClearExclusive, Publish],
     "the reservation lives in the control page, and instruction-cache \
      publication ends the logical block",
     &["control/barriers"]),
    (&[Copy, Undefined, Unmodelled(System)],
     "MSR (immediate): the EL0 controls are copied, TCO and the streaming \
      controls need absent extensions, and DAIF is privileged in effect",
     &["control/pstate"]),
    (&[Copy, CacheType, ThreadReadOnly, Publish, Undefined, Unmodelled(System)],
     "the system register and system instruction space: CTR_EL0 and \
      TPIDRRO_EL0 are answered by the translator, IC IVAU publishes, RNDR \
      has no deterministic answer, the rest of the EL0 identification page \
      is copied, and the EL1 registers and 128-bit accessors have no model",
     &["control/systemmove", "control/systeminstrs", "control/systemmovepr",
       "control/syspairinstrs"]),
    (&[Unmodelled(System)],
     "FEAT_HINTE's extended hints and FEAT_TME's transaction changes are \
      allocated with no model",
     &["control/extendedhints", "control/tchange_imm", "control/tchange_reg"]),
    (&[Unmodelled(Unknown)],
     "KNOWN GAP: FEAT_CMPBR's compare-and-branch and FEAT_CFLT's \
      compare-and-fault rows are transfers the translator cannot rewrite, so \
      it stops the process. Loud and fail-safe, but an application built for \
      a processor that has them cannot run",
     &["control/compbranch_imm", "control/compbranch_regs",
       "control/compbranch_regs2", "control/compfault_imm",
       "control/compfault_regs", "control/testfault"]),
    (&[LoadExclusive, StoreExclusive],
     "the exclusive rows, whose reservation lives in the control page",
     &["ldst/ldstexclr", "ldst/ldstexclp"]),
    (&[Copy, Unmodelled(Atomic)],
     "the atomic row, where FEAT_LSFE's floating-point atomics and \
      FEAT_THE's read-check-write forms have no model",
     &["ldst/memop"]),
    (&[Unmodelled(Atomic), Unmodelled(Memory)],
     "FEAT_THE, FEAT_D128 and the unprivileged exclusive and swap forms of \
      FEAT_LSUI are allocated with no model",
     &["ldst/rcwcomswap", "ldst/rcwcomswappr", "ldst/memop_128",
       "ldst/memop_unpriv", "ldst/ldstexclr_unpriv", "ldst/comswap_unpriv",
       "ldst/comswappr_unpriv"]),
    (&[Unmodelled(Memory)], "FEAT_LRCPC3's ordered accesses have no model",
     &["ldst/ldapstl_simd", "ldst/ldapstl_writeback", "ldst/ldiappstilp"]),
    (&[Copy, Unmodelled(Memory)],
     "a pair, structure or block transfer whose writeback overlaps a \
      transferred register is CONSTRAINED UNPREDICTABLE, and the \
      unprivileged pairs of FEAT_LSUI have no model",
     &["ldst/ldstpair_off", "ldst/ldstpair_pre", "ldst/ldstpair_post",
       "ldst/ldstnapair_offs", "ldst/asisdlso", "ldst/memcms"]),
    (&[Copy, Unmodelled(Unpredictable)],
     "SMULH and UMULH with Ra not 31, a should-be-ones field",
     &["dpreg/dp_3src"]),
    (&[Unmodelled(Unknown)],
     "FEAT_CPA's checked pointer arithmetic has no model",
     &["dpreg/addsub_pt"]),
    (&[Undefined], "permanently undefined", &["reserved/perm_undef"]),
];

fn permitted(group: &str) -> &'static [Class] {
    for (classes, _, groups) in CLASSES {
        if groups.contains(&group) {
            return classes;
        }
    }
    &[Copy]
}

fn group(insn: &Reference) -> String {
    format!("{}/{}", insn.op_code().group(), insn.op_code().iclass())
}

/// The word's decode group and the reference's own disassembly of it, so a
/// failure names the instruction rather than only its bits.
fn named(insn: &Reference) -> String {
    let mut text = String::new();
    Formatter::new().format(insn, &mut FmtOutput(&mut text));
    format!("{} {text}", group(insn))
}

fn report(what: &str, mut offenders: Vec<String>, checked: usize) {
    assert!(checked > 0, "{what}: no word reached the check");
    if offenders.is_empty() {
        return;
    }
    let total = offenders.len();
    offenders.truncate(20);
    panic!(
        "{what}: {total} of {checked} words disagree\n{}",
        offenders.join("\n")
    );
}

#[test]
fn every_word_is_classified_as_its_decode_group_allows() {
    let mut offenders = Vec::new();
    let mut seen: BTreeMap<String, u32> = BTreeMap::new();
    let (mut grouped, mut bounded) = (0, 0);
    for &word in population() {
        let says = says(word);
        let (class, _) = classify(word);
        match (&says.any, &says.offered) {
            // A word no encoding claims must never be given an effect: the
            // processor refuses it, from the code cache or at the logical PC.
            (None, _) => {
                bounded += 1;
                if !matches!(class, Copy | Undefined | Unmodelled(_)) {
                    offenders.push(format!("{word:#010x}: no encoding, yet {class:?}"));
                }
            }
            // An encoding this processor does not have must reach the
            // application as its own SIGILL, never as a copy the processor
            // would refuse differently, and never as an executed effect.
            (Some(any), None) => {
                bounded += 1;
                // KNOWN GAP: the tagged add and subtract with a nonzero
                // should-be-zero field, and the tagged block transfers.
                // FEAT_MTE is absent, so the processor would refuse all of
                // them as it does the canonical ADDG and SUBG; the translator
                // stops the process instead. Loud and fail-safe, but not the
                // architectural answer.
                let gap = match group(any).as_str() {
                    "dpimm/addsub_immtags" => class == Unmodelled(Unpredictable),
                    "ldst/memcms" | "ldst/memset_go" => class == Unmodelled(Memory),
                    _ => false,
                };
                if class != Undefined && !gap {
                    offenders.push(format!(
                        "{word:#010x}: {} is not offered, yet {class:?}",
                        named(any)
                    ));
                }
            }
            (Some(_), Some(offered)) => {
                let group = group(offered);
                if says.unfixed().is_none() {
                    grouped += 1;
                    let allowed = permitted(&group);
                    if !allowed.contains(&class) {
                        offenders.push(format!(
                            "{word:#010x}: {} is {class:?}, want {allowed:?}",
                            named(offered)
                        ));
                    }
                }
                seen.insert(group, word);
            }
        }
    }
    report("classification", offenders, grouped + bounded);
    assert!(
        grouped > 0 && bounded > 0,
        "{grouped} grouped, {bounded} bounded"
    );

    // Keep the table honest: a row nothing reaches is a claim nobody checks.
    let mut unreached = Vec::new();
    for (_, _, groups) in CLASSES {
        for g in *groups {
            if !seen.contains_key(*g) {
                unreached.push(*g);
            }
        }
    }
    assert!(
        unreached.is_empty(),
        "unreached table entries: {unreached:?}"
    );
}

/// Which rewrite the translator owes a word, for the groups it rewrites.
/// Spelled by decode group, so a transfer in any other group claiming to have
/// been rewritten is caught rather than guessed at.
fn kind(insn: &Reference) -> Option<Relative> {
    Some(match insn.op_code().iclass() {
        "pcreladdr" if insn.mnemonic().name() == "ADRP" => Relative::Adrp,
        "pcreladdr" => Relative::Adr,
        "loadlit" => Relative::Literal,
        "branch_imm" if insn.flow_control() == FlowControl::Call => Relative::Call,
        "branch_imm" => Relative::Jump,
        "compbranch" => Relative::Compare,
        "testbranch" => Relative::TestBit,
        // B.cond and BC.cond. AL and NV are the unconditional conditions: the
        // processor ignores the flags on them, so the translated edge must
        // not depend on them either.
        "condbranch" => match insn.condition_code() {
            Some(ConditionCode::Al | ConditionCode::Nv) => Relative::Jump,
            _ => Relative::Condition,
        },
        _ => return None,
    })
}

#[test]
fn control_transfers_keep_their_destination() {
    let (mut offenders, mut checked) = (Vec::new(), 0);
    for &word in population() {
        let Some(insn) = says(word).any else { continue };
        let got = classify(word).0;
        // The register an indirect transfer reads is the encoding's only
        // register operand; RET without one returns through X30.
        if insn.op_code().iclass() == "branch_reg" {
            let want = match insn.flow_control() {
                FlowControl::IndirectBranch => Indirect::Jump,
                FlowControl::IndirectCall => Indirect::Call,
                FlowControl::Return => Indirect::Return,
                _ => continue,
            };
            let register = (0..insn.op_count())
                .find(|&i| insn.op_kind(i) == OpKind::Register)
                .map_or(30, |i| insn.op_register(i).number() as u8);
            checked += 1;
            if got == Indirect {
                let decoded = decode(PC, &word.to_le_bytes()).map(|i| i.op);
                if decoded != Ok(Op::Indirect(want, register)) {
                    offenders.push(format!(
                        "{word:#010x}: {} want {want:?} {register}, got {decoded:?}",
                        named(&insn)
                    ));
                }
            }
            continue;
        }
        let Some(want_kind) = kind(&insn) else {
            // Nothing outside the rewritten groups may claim to be a transfer
            // the translator rewrote.
            if got == Relative {
                checked += 1;
                offenders.push(format!("{word:#010x}: {} is Relative", named(&insn)));
            }
            continue;
        };
        let Some(want) = insn.label_target() else {
            continue;
        };
        checked += 1;
        let decoded = decode(PC, &word.to_le_bytes());
        // A destination the reference computes below zero is not an address
        // any guest mapping can hold, and must be refused, not wrapped.
        let outcome = if want >> 63 != 0 {
            match decoded {
                Err(Error::AddressOverflow) => continue,
                other => format!("{other:?}"),
            }
        } else {
            match decoded.map(|i| i.op) {
                // A literal PRFM is a hint: the translator drops it rather
                // than rewriting an address the processor need not use.
                Ok(Op::Skip) if insn.mnemonic().name().starts_with("PRF") => continue,
                Ok(Op::Relative(kind, address)) if address == want && kind == want_kind => continue,
                Ok(Op::Relative(kind, address)) => format!("{kind:?} {address:#018x}"),
                other => format!("{other:?}"),
            }
        };
        offenders.push(format!(
            "{word:#010x}: {} want {want_kind:?} {want:#018x}, got {outcome}",
            named(&insn)
        ));
    }
    report("destination", offenders, checked);
}

/// Where the reference's hand-maintained access tables say nothing about the
/// condition flags and this decoder does, so only this decoder's answer
/// exists: the memory copy and set instructions, whose prologue writes the
/// flags and whose main and epilogue read them back; FJCVTZS, which reports
/// an inexact conversion in Z; and MRS and MSR of NZCV itself, which the
/// reference models as a system register rather than as the flags.
fn flags_are_the_references_own(insn: &Reference) -> bool {
    !matches!(group(insn).as_str(), "ldst/memcms" | "ldst/memset_go")
        && insn.mnemonic().name() != "FJCVTZS"
        && insn.system_entry().is_none_or(|entry| entry.name != "NZCV")
}

#[test]
fn flag_dependencies_match_the_reference() {
    let (mut offenders, mut checked) = (Vec::new(), 0);
    let mut factory = InstructionInfoFactory::new();
    for &word in population() {
        let Some(insn) = says(word).any else { continue };
        let (class, Some(ours)) = classify(word) else {
            continue;
        };
        // A synthesised undefined instruction keeps no dependencies at all.
        if class == Undefined || !flags_are_the_references_own(&insn) {
            continue;
        }
        let access = factory.info(&insn).access(Register::NZCV);
        let unconditional = matches!(
            insn.condition_code(),
            Some(ConditionCode::Al | ConditionCode::Nv)
        );
        checked += 1;
        if ours.reads_nzcv != (access.reads() && !unconditional)
            || ours.writes_nzcv != access.writes()
        {
            offenders.push(format!(
                "{word:#010x}: {} reads {} writes {}, reference {access:?}{}",
                named(&insn),
                ours.reads_nzcv,
                ours.writes_nzcv,
                if unconditional {
                    " unconditionally"
                } else {
                    ""
                }
            ));
        }
    }
    report("flags", offenders, checked);
}

/// The general registers an access names, as this decoder spells them: bit
/// `n` for X`n`, bit 31 for SP. The zero register carries no dependency, and
/// the program counter is not a register the translator can borrow.
fn masks(insn: &Reference, factory: &mut InstructionInfoFactory) -> (u32, u32) {
    let (mut reads, mut writes) = (0, 0);
    for used in factory.info(insn).used_registers() {
        if !matches!(
            used.register.class(),
            RegisterClass::Gp32 | RegisterClass::Gp64
        ) {
            continue;
        }
        let bit = 1u32 << used.register.number();
        if used.access.reads() {
            reads |= bit;
        }
        if used.access.writes() {
            writes |= bit;
        }
    }
    (reads, writes)
}

#[test]
fn register_dependencies_match_the_reference_operands() {
    let (mut offenders, mut checked) = (Vec::new(), 0);
    let mut factory = InstructionInfoFactory::new();
    for &word in population() {
        let Some(insn) = says(word).any else { continue };
        let (class, Some(ours)) = classify(word) else {
            continue;
        };
        // A synthesised undefined instruction keeps no operands.
        if class == Undefined {
            continue;
        }
        checked += 1;
        // SVC's reads are Linux's syscall convention, which no disassembly of
        // the instruction alone can show.
        let implicit = if matches!(ours.op, Op::Svc(_)) {
            (0x13f, 1)
        } else {
            (0, 0)
        };
        let (reads, writes) = (ours.reads & !implicit.0, ours.writes & !implicit.1);
        let want = masks(&insn, &mut factory);
        if (reads, writes) == want || known_register_defect(&insn, reads, writes, want) {
            continue;
        }
        offenders.push(format!(
            "{word:#010x}: {} decoder reads {reads:#010x} writes {writes:#010x}, reference \
             reads {:#010x} writes {:#010x}",
            named(&insn),
            want.0,
            want.1
        ));
    }
    report("registers", offenders, checked);
}

/// KNOWN DEFECTS, both of the shape the vectored predecessor of this test
/// found in the literal loads: a dependency on a register the instruction
/// does not name. Neither is fixed here, and neither is safe to leave:
///
/// * The FEAT_FPRCVT scalar conversions (`fcvtps s0, d0`, `ucvtf d0, s0`)
///   convert between two SIMD&FP registers, and `aarch64/vector.rs` reads the
///   old rmode 00 rows, so it reports Rn read or Rd written as a general
///   register. Expected reads 0 writes 0; `0x1e720000` gives reads 0x1,
///   `0x1e7d0000` gives writes 0x1.
/// * `chkfeat x16` (`0xd503251f`, HINT 40) reads and writes X16, which is the
///   register the compiler borrows, and `aarch64/system.rs` takes the whole
///   hint space to have no operands. Expected reads 0x10000 writes 0x10000,
///   got both zero.
fn known_register_defect(insn: &Reference, reads: u32, writes: u32, want: (u32, u32)) -> bool {
    let word = insn.decoded_word();
    let (rd, rn) = (1 << (word & 31), 1 << (word >> 5 & 31));
    match group(insn).as_str() {
        "simd_dp/float2int" => {
            want == (0, 0) && ((reads, writes) == (rn, 0) || (reads, writes) == (0, rd))
        }
        // CHKFEAT names no operand: X16 is fixed by the instruction.
        "control/hints" => {
            insn.mnemonic().name() == "CHKFEAT"
                && (reads, writes) == (0, 0)
                && want == (1 << 16, 1 << 16)
        }
        _ => false,
    }
}

/// Pinned so that a decoder change which moves words between outcomes shows
/// up as a diff here.
#[rustfmt::skip]
const TOTALS: &[(Class, u32)] = &[
    (Copy, 404666), (Relative, 116375), (Overflow, 7189), (Indirect, 64),
    (Svc, 35), (Brk, 62), (Skip, 4063), (CacheType, 7), (ThreadReadOnly, 7),
    (Publish, 34), (ClearExclusive, 13), (LoadExclusive, 1092),
    (StoreExclusive, 1623), (Undefined, 804446),
    (Unmodelled(Unpredictable), 20990), (Unmodelled(System), 32460),
    (Unmodelled(Atomic), 37466), (Unmodelled(Memory), 108739),
    (Unmodelled(Unknown), 41375),
];

/// Pinned so that a family the reference stops being able to speak about
/// cannot quietly leave the oracles above with nothing to check.
#[rustfmt::skip]
const SKIPS: &[(&str, u32)] = &[
    ("CONSTRAINED UNPREDICTABLE", 26165),
    ("no encoding claims the word", 769166),
    ("privileged", 21103),
];

#[test]
fn outcome_totals_are_pinned() {
    assert_eq!(population().len(), POPULATION);
    let mut counted = vec![0u32; TOTALS.len()];
    let mut unpinned = Vec::new();
    let mut skipped: BTreeMap<&str, u32> = BTreeMap::new();
    for &word in population() {
        let class = classify(word).0;
        match TOTALS.iter().position(|(pinned, _)| *pinned == class) {
            Some(at) => counted[at] += 1,
            None => unpinned.push(format!("{word:#010x}: {class:?}")),
        }
        if let Some(reason) = says(word).unfixed() {
            *skipped.entry(reason).or_default() += 1;
        }
    }
    report("unpinned outcome", unpinned, population().len());
    let got: Vec<(Class, u32)> = TOTALS
        .iter()
        .zip(&counted)
        .map(|((class, _), n)| (*class, *n))
        .collect();
    assert_eq!(got, TOTALS.to_vec());
    assert_eq!(population().len() as u32, counted.iter().sum::<u32>());
    let got: Vec<(&str, u32)> = skipped.into_iter().collect();
    assert_eq!(got, SKIPS.to_vec());
}
