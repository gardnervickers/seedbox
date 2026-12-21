//! Drive the A64 decoder over DynamoRIO's disassembly vectors.
//!
//! `data/dis-a64*.txt` are 52,250 lines of `<word> : <ARM syntax> : [<canonical
//! re-encoding> :] <DynamoRIO syntax>`, copied unchanged from the DynamoRIO
//! fork; `data/NOTICE` records their provenance, what was left out and the
//! licence. They are the only large A64 population Seedbox has, and nothing in
//! them encodes a translator decision, so they can say what each word *is*
//! while this file says what the translator must then *do* with it.
//!
//! Four oracles, in increasing order of how much they would catch:
//!
//! 1. Every word's outcome is one the table below permits for its disassembled
//!    mnemonic. The table lists only the mnemonics whose outcome is not a plain
//!    copy, each with the reason, so the refusals stay a short explicit set.
//! 2. Every control transfer keeps its destination: a PC-relative one equals
//!    the absolute address DynamoRIO printed for the same word at the same
//!    program counter, an indirect one names the register DynamoRIO printed,
//!    and a conditional one depends on the flags exactly when its condition is
//!    not AL or NV. DynamoRIO arrived at all of that with its own decoder.
//! 3. Every register the decoder reports as a dependency is one DynamoRIO's
//!    operand list names, and vice versa. The translator borrows and spills
//!    around X16, X17 and X18 from exactly these masks.
//! 4. The totals per outcome are pinned, so a decoder change that moves words
//!    between outcomes arrives as a reviewable diff rather than silently.
//!
//! Note what is deliberately *not* asserted: that an architecturally reserved
//! encoding is refused. A copied word the processor will not execute raises its
//! own undefined-instruction exception from the code cache, which the guest
//! delivers at the logical PC, so copying such a word is correct and the 169
//! reserved-field SIMD words here are expected to be copies.

use std::collections::BTreeMap;

use seedbox_pv_translator::aarch64::{decode, Error, Family, Indirect, Instruction, Op, Relative};

/// DynamoRIO's own decoder ran at this address, so its printed destinations
/// are only comparable at the same one. High enough that no forward branch
/// leaves the address space, low enough that ADRP can reach below zero.
const PC: u64 = 0x1000_0000;

const FILES: [(&str, &str, usize); 6] = [
    ("dis-a64.txt", include_str!("data/dis-a64.txt"), 49869),
    ("dis-a64-v82.txt", include_str!("data/dis-a64-v82.txt"), 437),
    ("dis-a64-v83.txt", include_str!("data/dis-a64-v83.txt"), 708),
    ("dis-a64-v84.txt", include_str!("data/dis-a64-v84.txt"), 465),
    ("dis-a64-v85.txt", include_str!("data/dis-a64-v85.txt"), 743),
    ("dis-a64-v87.txt", include_str!("data/dis-a64-v87.txt"), 28),
];

struct Vector {
    origin: String,
    line: String,
    word: u32,
    mnemonic: String,
    operands: String,
}

fn vectors() -> Vec<Vector> {
    let mut all = Vec::new();
    for (name, body, expected) in FILES {
        let before = all.len();
        for (index, line) in body.lines().enumerate() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let fields: Vec<&str> = line.split(':').map(str::trim).collect();
            // Three fields, or four when the canonical re-encoding differs.
            assert!(
                matches!(fields.len(), 3 | 4),
                "{name}:{}: {line}",
                index + 1
            );
            let word = u32::from_str_radix(fields[0], 16)
                .unwrap_or_else(|e| panic!("{name}:{}: {e}", index + 1));
            let dr = fields[fields.len() - 1];
            let mnemonic = dr.split_whitespace().next().unwrap_or_default();
            all.push(Vector {
                origin: format!("{name}:{}", index + 1),
                line: line.to_string(),
                word,
                mnemonic: mnemonic.to_string(),
                operands: dr[mnemonic.len()..].trim_start().to_string(),
            });
        }
        assert_eq!(all.len() - before, expected, "{name} vector count");
    }
    all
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
        // Every vector is a complete, aligned word.
        Err(e) => panic!("{word:#010x}: {e:?}"),
    }
}

use Class::*;
use Family::{Atomic, Memory, System, Unpredictable};

/// Mnemonics whose outcome is not a plain copy, with the outcomes permitted
/// for each and why. Anything absent from this table must be copied: that is
/// what keeps the undefined and unmodelled buckets a short explicit list.
#[rustfmt::skip]
const CLASSES: &[(&[Class], &str, &[&str])] = &[
    (&[Relative], "direct branches and PC-relative addresses are rewritten",
     &["adr", "b", "bl", "cbz", "cbnz", "tbz", "tbnz"]),
    (&[Relative, Overflow], "ADRP can name a page below the guest's address space",
     &["adrp"]),
    (&[Indirect], "indirect transfers leave through the cache lookup",
     &["br", "blr", "ret"]),
    (&[Svc], "the guest keeps the application's own syscall successor", &["svc"]),
    (&[Brk], "a breakpoint must reach the application as SIGTRAP", &["brk"]),
    (&[Skip], "wait hints have no effect the guest has to reproduce",
     &["wfe", "wfi", "wfet", "wfit"]),
    (&[Copy, Skip], "PRFM is an address hint; its literal form has no base to rewrite",
     &["prfm"]),
    (&[Publish], "instruction-cache publication ends the logical block",
     &["isb", "dsb", "dsbnxs", "ic_ivau"]),
    (&[ClearExclusive], "the reservation lives in the control page", &["clrex"]),
    (&[Copy, CacheType, ThreadReadOnly, Unmodelled(System)],
     "MRS: CTR_EL0 and TPIDRRO_EL0 are answered by the translator, the rest of \
      the EL0 identification page is copied, and the EL1 registers have no model",
     &["mrs"]),
    (&[Copy, Undefined, Unmodelled(System)],
     "MSR: the EL0 controls are copied, TCO needs absent FEAT_MTE", &["msr"]),
    (&[Undefined, Unmodelled(System)], "SYSL: GCSPOPM needs absent FEAT_GCS", &["sysl"]),
    (&[Unmodelled(System)],
     "cache and TLB maintenance outside the EL0 set. Linux emulates part of this \
      space for EL0, so a refusal here is not an undefined instruction",
     &["dc_cisw", "dc_csw", "dc_isw", "dc_ivac", "ic_iallu", "ic_ialluis", "sys"]),
    (&[LoadExclusive, Unmodelled(Atomic)],
     "load-exclusive; a reserved status or second-transfer field has no model",
     &["ldxr", "ldxrb", "ldxrh", "ldxp", "ldaxr", "ldaxrb", "ldaxrh", "ldaxp"]),
    (&[StoreExclusive, Unmodelled(Atomic)], "store-exclusive, likewise",
     &["stxr", "stxrb", "stxrh", "stxp", "stlxr", "stlxrb", "stlxrh", "stlxp"]),
    (&[Copy, Unmodelled(Atomic)],
     "ordered access with a reserved status or second-transfer field",
     &["ldar", "ldarb", "ldarh", "stlr", "stlrb", "stlrh"]),
    (&[Copy, Unmodelled(Memory)],
     "writeback overlapping a transferred register is CONSTRAINED UNPREDICTABLE",
     &["ldp", "ldpsw", "stp", "ldrb", "ldrh", "ldrsb", "ldrsh", "str", "strb", "strh"]),
    (&[Copy, Relative, Unmodelled(Memory)],
     "LDR and LDRSW have a literal form as well as the writeback shapes above",
     &["ldr", "ldrsw"]),
    (&[Copy, Unmodelled(Unpredictable)],
     "SMULH and UMULH with Ra not 31, a should-be-ones field",
     &["smulh", "umulh"]),
    (&[Unmodelled(Unpredictable)],
     "KNOWN GAP: tagged add/subtract with a nonzero should-be-zero field. \
      FEAT_MTE is absent, so the processor would refuse these as it does the \
      canonical ADDG and SUBG below; the translator stops the process instead. \
      Loud and fail-safe, but not the architectural answer",
     &["addg", "subg"]),
    (&[Copy, Undefined],
     "no DynamoRIO mnemonic: reserved-field words inside allocated groups. The \
      copies are refused by the processor from the code cache, which the guest \
      turns into the same SIGILL it synthesises for the rest",
     &["xx"]),
    (&[Undefined],
     "FEAT_PAuth is not offered. The hint-space forms (PACIASP, XPACLRI and the \
      rest) stay copies, because without the extension they really are NOPs",
     &["pacda", "pacdb", "pacdza", "pacdzb", "pacga", "pacia", "pacib", "paciza",
       "pacizb", "autda", "autdb", "autdza", "autdzb", "autia", "autib", "autiza",
       "autizb", "xpacd", "xpaci", "braa", "braaz", "brab", "brabz", "blraa",
       "blraaz", "blrab", "blrabz", "retaa", "retab", "ldraa", "ldrab"]),
    (&[Undefined], "FEAT_MTE is not offered",
     &["stg", "stzg", "st2g", "stz2g", "stgp", "stgm", "stzgm", "ldg", "ldgm",
       "irg", "gmi", "subp", "subps", "dc_gva", "dc_gzva"]),
    (&[Undefined], "UNDEFINED at EL0 or outside debug state",
     &["eret", "eretaa", "eretab", "drps", "hvc", "smc", "hlt",
       "dcps1", "dcps2", "dcps3"]),
    (&[Undefined], "permanently undefined", &["udf"]),
];

fn permitted(mnemonic: &str) -> &'static [Class] {
    // Every spelled-out condition is one row; which of them keep a flag
    // dependency is checked separately, against `kind` below.
    if mnemonic.starts_with("b.") || mnemonic.starts_with("bc.") {
        return &[Relative];
    }
    for (classes, _, mnemonics) in CLASSES {
        if mnemonics.contains(&mnemonic) {
            return classes;
        }
    }
    &[Copy]
}

fn report(what: &str, mut offenders: Vec<String>, checked: usize) {
    assert!(checked > 0, "{what}: no vector reached the check");
    if offenders.is_empty() {
        return;
    }
    let total = offenders.len();
    offenders.truncate(20);
    panic!(
        "{what}: {total} of {checked} vectors disagree\n{}",
        offenders.join("\n")
    );
}

#[test]
fn every_vector_is_classified_as_its_mnemonic_allows() {
    let all = vectors();
    let mut offenders = Vec::new();
    let mut seen: BTreeMap<&str, u32> = BTreeMap::new();
    for v in &all {
        let (class, _) = classify(v.word);
        let allowed = permitted(&v.mnemonic);
        if !allowed.contains(&class) {
            offenders.push(format!(
                "{}: {} is {class:?}, want {allowed:?}",
                v.origin, v.line
            ));
        }
        *seen.entry(v.mnemonic.as_str()).or_default() += 1;
    }
    report("classification", offenders, all.len());

    // Keep the table honest: a row nothing reaches is a claim nobody checks.
    let mut unused = Vec::new();
    for (_, _, mnemonics) in CLASSES {
        for m in *mnemonics {
            if !seen.contains_key(m) {
                unused.push(*m);
            }
        }
    }
    assert!(unused.is_empty(), "unreached table entries: {unused:?}");
}

#[test]
fn pc_relative_destinations_match_the_address_dynamorio_printed() {
    let all = vectors();
    let (mut offenders, mut checked) = (Vec::new(), 0);
    for v in &all {
        // Branches print their destination as an immediate, data references
        // as `<rel> 0x…`. Both are absolute addresses computed from PC.
        let printed = match v.operands.strip_prefix("<rel> 0x") {
            Some(rest) => rest,
            None => match kind(&v.mnemonic) {
                Some(_) => v.operands.strip_prefix("$0x").unwrap_or_default(),
                None => continue,
            },
        };
        let hex: String = printed
            .chars()
            .take_while(char::is_ascii_hexdigit)
            .collect();
        let Ok(want) = u64::from_str_radix(&hex, 16) else {
            continue;
        };
        checked += 1;
        let decoded = decode(PC, &v.word.to_le_bytes());
        // A destination DynamoRIO prints sign-extended below zero is not an
        // address any guest mapping can hold, and must be refused, not wrapped.
        let outcome = if want >> 63 != 0 {
            match decoded {
                Err(Error::AddressOverflow) => continue,
                other => format!("{other:?}"),
            }
        } else {
            match decoded.map(|i| i.op) {
                // A literal PRFM is a hint: the translator drops it rather
                // than rewriting an address the processor need not use.
                Ok(Op::Skip) if v.mnemonic == "prfm" => continue,
                Ok(Op::Relative(got, address))
                    if address == want && Some(got) == kind(&v.mnemonic) =>
                {
                    continue
                }
                other => format!("{other:?}"),
            }
        };
        offenders.push(format!(
            "{}: {} want {want:#018x}, got {outcome}",
            v.origin, v.line
        ));
    }
    report("destination", offenders, checked);
}

fn kind(mnemonic: &str) -> Option<Relative> {
    Some(match mnemonic {
        "adr" => Relative::Adr,
        "adrp" => Relative::Adrp,
        // AL and NV are the unconditional conditions: the processor ignores
        // the flags on them, so the translated edge must not depend on them.
        "b" | "b.al" | "b.nv" => Relative::Jump,
        "bl" => Relative::Call,
        "cbz" | "cbnz" => Relative::Compare,
        "tbz" | "tbnz" => Relative::TestBit,
        "ldr" | "ldrsw" => Relative::Literal,
        m if m.starts_with("b.") || m.starts_with("bc.") => Relative::Condition,
        _ => return None,
    })
}

#[test]
fn conditional_branches_read_the_flags_unless_the_condition_is_unconditional() {
    let all = vectors();
    let (mut offenders, mut checked) = (Vec::new(), 0);
    for v in &all {
        if !(v.mnemonic.starts_with("b.") || v.mnemonic.starts_with("bc.")) {
            continue;
        }
        checked += 1;
        let i = decode(PC, &v.word.to_le_bytes()).expect("conditional branch");
        let conditional = kind(&v.mnemonic) == Some(Relative::Condition);
        if i.reads_nzcv != conditional {
            offenders.push(format!(
                "{}: {} reads_nzcv {}",
                v.origin, v.line, i.reads_nzcv
            ));
        }
    }
    report("condition", offenders, checked);
}

#[test]
fn indirect_transfers_name_the_register_dynamorio_printed() {
    let all = vectors();
    let (mut offenders, mut checked) = (Vec::new(), 0);
    for v in &all {
        let want = match v.mnemonic.as_str() {
            "br" => Indirect::Jump,
            "blr" => Indirect::Call,
            "ret" => Indirect::Return,
            _ => continue,
        };
        checked += 1;
        let register = v
            .operands
            .strip_prefix("%x")
            .map(|r| {
                r.chars()
                    .take_while(char::is_ascii_digit)
                    .collect::<String>()
                    .parse()
                    .unwrap_or(31)
            })
            .unwrap_or(31);
        let got = decode(PC, &v.word.to_le_bytes()).map(|i| i.op);
        if got != Ok(Op::Indirect(want, register)) {
            offenders.push(format!(
                "{}: {} want {want:?} {register}, got {got:?}",
                v.origin, v.line
            ));
        }
    }
    report("indirect", offenders, checked);
}

/// Every `%x<n>`, `%w<n>`, `%sp` and `%wsp` the operand list names. ZR is
/// spelled `%xzr`, carries no dependency, and so contributes no bit.
fn named(operands: &str) -> u32 {
    let mut mask = 0;
    for (at, _) in operands.match_indices('%') {
        let rest = &operands[at + 1..];
        if rest.starts_with("sp") || rest.starts_with("wsp") {
            mask |= 1 << 31;
        } else if let Some(tail) = rest.strip_prefix('x').or_else(|| rest.strip_prefix('w')) {
            let digits: String = tail.chars().take_while(char::is_ascii_digit).collect();
            match digits.parse::<u32>() {
                Ok(n) if n < 31 => mask |= 1 << n,
                _ => {}
            }
        }
    }
    mask
}

#[test]
fn register_dependencies_match_the_operands_dynamorio_printed() {
    let all = vectors();
    let (mut offenders, mut checked) = (Vec::new(), 0);
    for v in &all {
        // `xx` carries a raw word, whose operand list is DynamoRIO's guess at
        // the shape of a word it could not name; and the synthesised undefined
        // instruction deliberately keeps no operands.
        let (class, Some(i)) = classify(v.word) else {
            continue;
        };
        if v.mnemonic == "xx" || class == Undefined {
            continue;
        }
        checked += 1;
        // SVC's reads are Linux's syscall convention, which no disassembly of
        // the instruction alone can show.
        let implicit = if matches!(i.op, Op::Svc(_)) { 0x13f } else { 0 };
        let ours = (i.reads | i.writes) & !implicit;
        let theirs = named(&v.operands);
        if ours != theirs {
            offenders.push(format!(
                "{}: {} decoder {ours:#010x} disassembly {theirs:#010x}",
                v.origin, v.line
            ));
        }
    }
    report("registers", offenders, checked);
}

/// Pinned so that a decoder change which moves words between outcomes shows up
/// as a diff here. Counts are of vector lines, which repeat a few words.
#[rustfmt::skip]
const TOTALS: &[(Class, u32)] = &[
    (Copy, 49609), (Relative, 435), (Overflow, 9), (Indirect, 105),
    (Svc, 19), (Brk, 19), (Skip, 12), (CacheType, 1), (ThreadReadOnly, 1),
    (Publish, 40), (ClearExclusive, 2), (LoadExclusive, 216), (StoreExclusive, 216),
    (Undefined, 1043), (Unmodelled(Unpredictable), 34), (Unmodelled(System), 425),
    (Unmodelled(Atomic), 28), (Unmodelled(Memory), 36),
];

#[test]
fn outcome_totals_are_pinned() {
    let all = vectors();
    let mut counted = vec![0u32; TOTALS.len()];
    let mut unpinned = Vec::new();
    for v in &all {
        let class = classify(v.word).0;
        match TOTALS.iter().position(|(pinned, _)| *pinned == class) {
            Some(at) => counted[at] += 1,
            None => unpinned.push(format!("{}: {} is {class:?}", v.origin, v.line)),
        }
    }
    report("unpinned outcome", unpinned, all.len());
    let got: Vec<(Class, u32)> = TOTALS
        .iter()
        .zip(&counted)
        .map(|((class, _), n)| (*class, *n))
        .collect();
    assert_eq!(got, TOTALS.to_vec());
    assert_eq!(all.len() as u32, counted.iter().sum::<u32>());
}
