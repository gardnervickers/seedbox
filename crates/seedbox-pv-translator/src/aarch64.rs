//! Decode one little-endian A64 instruction from an already fetched window.
//! Every copyable class has an explicit mask. Unknown encodings never become
//! copies just because they do not look like branches.

mod integer;
mod memory;
mod system;
mod vector;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    Unaligned,
    Truncated,
    AddressOverflow,
    /// An allocated encoding this decoder does not model. Never faked as a
    /// logical SIGILL: the application would see an impossible signal and
    /// the evidence that the translator is incomplete would be lost.
    Unsupported(Family),
}

/// Which allocated encodings a refusal belongs to, for the kernel diagnostic.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Family {
    /// Reserved register fields and writeback shapes whose behavior is
    /// CONSTRAINED UNPREDICTABLE: a NOP, the access, or UNDEFINED.
    Unpredictable,
    /// MRS, MSR and the cache and address-translation space. Linux emulates
    /// part of it for EL0, so a refused word is not an undefined instruction.
    System,
    /// Exclusive, atomic and ordered accesses. The unmodelled extensions
    /// (LSE128, LRCPC3, THE, D128) all encode here.
    Atomic,
    /// Other loads and stores, including the tagged and block-transfer forms.
    Memory,
    /// Anything else the sub-decoders rejected without a known family.
    Unknown,
}

/// What to do with a word no sub-decoder recognized.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Verdict {
    /// The guest raises an undefined-instruction exception here: the encoding
    /// is architecturally unallocated, UNDEFINED at EL0, or belongs to an
    /// extension this kernel does not offer. Op::Undefined reproduces it.
    Undefined,
    /// The CPU would execute it, or its behavior is IMPLEMENTATION DEFINED.
    Unmodelled(Family),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Relative {
    Adr,
    Adrp,
    Literal,
    Jump,
    Call,
    Condition,
    Compare,
    TestBit,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Indirect {
    Jump,
    Call,
    Return,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Op {
    Copy,
    Relative(Relative, u64),
    Indirect(Indirect, u8),
    Svc(u16),
    Brk(u16),
    Skip,
    Undefined,
    CacheType,
    ThreadReadOnly,
    Publish,
    ClearExclusive,
    LoadExclusive,
    StoreExclusive,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Memory {
    None,
    Load(u8),
    Store(u8),
    Atomic(u8),
    /// CPY and SET use the count in Rn and update the address registers.
    Block,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Instruction {
    pub word: u32,
    pub op: Op,
    /// Bits 0..30 denote X0..X30, bit 31 denotes SP. ZR has no dependency.
    pub reads: u32,
    pub writes: u32,
    pub reads_nzcv: bool,
    pub writes_nzcv: bool,
    /// Number of bytes in one data access. Traps have separate semantics.
    pub memory: Memory,
}

fn gpr(reg: u32) -> u32 {
    if reg == 31 {
        0
    } else {
        1 << reg
    }
}

fn target(pc: u64, imm: u32, bits: u32, shift: u32) -> Result<u64, Error> {
    let signed = ((imm << (32 - bits)) as i32) >> (32 - bits);
    pc.checked_add_signed(i64::from(signed) << shift)
        .ok_or(Error::AddressOverflow)
}

pub fn decode(pc: u64, bytes: &[u8]) -> Result<Instruction, Error> {
    if pc & 3 != 0 {
        return Err(Error::Unaligned);
    }
    let w = u32::from_le_bytes(*bytes.first_chunk().ok_or(Error::Truncated)?);
    let mut insn = Instruction::new(w);
    classify(pc, &mut insn)?;
    Ok(insn)
}

impl Instruction {
    pub(crate) fn new(w: u32) -> Self {
        Self {
            word: w,
            op: Op::Copy,
            reads: 0,
            writes: 0,
            reads_nzcv: false,
            writes_nzcv: false,
            memory: Memory::None,
        }
    }
}

// The guest already has an aligned, fetched word. Classify in place so
// returning the metadata never requires copying a large Result at EL0.
// Partition first by A64's top-level op0 group so ordinary instructions avoid
// branch checks and the cold disabled-extension table.
pub(crate) fn classify(pc: u64, insn: &mut Instruction) -> Result<(), Error> {
    let w = insn.word;
    let rd = w & 31;
    let rn = (w >> 5) & 31;
    let wide = w >> 31 != 0;
    let known = match (w >> 25) & 15 {
        8 | 9 => {
            if w & 0x1f00_0000 == 0x1000_0000 {
                let imm = ((w >> 5) & 0x7ffff) << 2 | ((w >> 29) & 3);
                insn.op = if wide {
                    Op::Relative(Relative::Adrp, target(pc & !4095, imm, 21, 12)?)
                } else {
                    Op::Relative(Relative::Adr, target(pc, imm, 21, 0)?)
                };
                insn.writes = gpr(rd);
                true
            } else {
                integer::decode(insn)
            }
        }
        5 | 13 => integer::decode(insn),
        4 | 6 | 12 | 14 => {
            if memory::decode(insn) {
                true
            } else if w & 0x3b00_0000 == 0x1800_0000 {
                // memory::decode records a base register before it rejects a
                // word. A literal form has no base: bits 9:5 are part of its
                // immediate, so start again rather than inherit that read.
                *insn = Instruction::new(w);
                let size = w >> 30;
                let vector = w & 0x0400_0000 != 0;
                if size == 3 {
                    // Literal PRFM. The vector form of opc 11 is unallocated.
                    if !vector {
                        insn.op = Op::Skip;
                    }
                    !vector
                } else {
                    insn.op = Op::Relative(Relative::Literal, target(pc, w >> 5, 19, 2)?);
                    insn.memory = if vector {
                        Memory::Load(4 << size)
                    } else {
                        insn.writes = gpr(rd);
                        Memory::Load(if size == 1 { 8 } else { 4 })
                    };
                    true
                }
            } else {
                false
            }
        }
        7 | 15 => vector::decode(insn),
        10 | 11 => {
            // B/BL, B.cond, CBZ/CBNZ, TBZ/TBNZ. Bit 4 distinguishes B.cond from BC.cond.
            if w & 0x7c00_0000 == 0x1400_0000 {
                let kind = if wide {
                    insn.writes = 1 << 30;
                    Relative::Call
                } else {
                    Relative::Jump
                };
                insn.op = Op::Relative(kind, target(pc, w, 26, 2)?);
                true
            } else if w & 0xff00_0000 == 0x5400_0000 {
                insn.reads_nzcv = w & 14 != 14;
                let kind = if insn.reads_nzcv {
                    Relative::Condition
                } else {
                    Relative::Jump
                };
                insn.op = Op::Relative(kind, target(pc, w >> 5, 19, 2)?);
                true
            } else if w & 0x7e00_0000 == 0x3400_0000 {
                insn.reads = gpr(rd);
                insn.op = Op::Relative(Relative::Compare, target(pc, w >> 5, 19, 2)?);
                true
            } else if w & 0x7e00_0000 == 0x3600_0000 {
                insn.reads = gpr(rd);
                insn.op = Op::Relative(Relative::TestBit, target(pc, w >> 5, 14, 2)?);
                true
            } else if w & 0xffff_fc1f == 0xd61f_0000
                || w & 0xffff_fc1f == 0xd63f_0000
                || w & 0xffff_fc1f == 0xd65f_0000
            {
                let kind = match (w >> 21) & 3 {
                    0 => Indirect::Jump,
                    1 => {
                        insn.writes = 1 << 30;
                        Indirect::Call
                    }
                    _ => Indirect::Return,
                };
                insn.reads = gpr(rn);
                insn.op = Op::Indirect(kind, rn as u8);
                true
            } else if w & 0xffe0_001f == 0xd400_0001 {
                insn.op = Op::Svc((w >> 5) as u16);
                insn.reads = 0x13f; // Linux X0..X5 and X8
                insn.writes = 1;
                true
            } else if w & 0xffe0_001f == 0xd420_0000 {
                insn.op = Op::Brk((w >> 5) as u16);
                true
            } else {
                system::decode(insn)
            }
        }
        _ => false,
    };
    if !known {
        match verdict(w) {
            // A sub-decoder can have recorded operands before rejecting the
            // word. An undefined instruction has none.
            Verdict::Undefined => {
                *insn = Instruction::new(w);
                insn.op = Op::Undefined;
            }
            Verdict::Unmodelled(family) => return Err(Error::Unsupported(family)),
        }
    }
    Ok(())
}

// Every rejected word is either an encoding the guest's CPU refuses, which
// must reach the application as its own SIGILL, or one the CPU would run,
// which must stay fatal. Each Undefined arm below holds for *all* the
// encodings this decoder rejects inside that space, so a decoder gap cannot
// turn into a faked signal; where that cannot be established the space stays
// Unmodelled. Spelled as the sub-decoders partition the word, so the two
// tables can be compared instruction by instruction.
fn verdict(w: u32) -> Verdict {
    if w < 0x10000
        || matches!(w & 0xffe0_001f, 0xd440_0000 | 0xd4a0_0001..=0xd4a0_0003)
        || disabled(w)
    {
        // UDF, HLT, DCPS1..3 outside debug state, or an unavailable extension.
        return Verdict::Undefined;
    }
    let undefined = match (w >> 25) & 15 {
        // Top level: the reserved group holds nothing but UDF, and op1 0001
        // and 0011 are unallocated. SVE and SME are disabled() above.
        0 => w >> 31 == 0,
        1 | 3 => true,
        // Data processing -- immediate. Every rejection is a reserved opc, a
        // reserved N:imms pattern, a 32-bit operation with a 64-bit field, or
        // an extend amount above 4. Add/subtract with tags, bits 25:23 011,
        // also has should-be-zero fields: CONSTRAINED UNPREDICTABLE, not
        // unallocated, and its tagged forms need absent FEAT_MTE.
        8 | 9 => (w >> 23) & 7 != 3,
        // Data processing -- register, for the same reasons, except the
        // three-source group, where Ra is should-be-ones in SMULH and UMULH,
        // and the add/subtract-with-carry row, which FEAT_CPA extends with
        // ADDPT and SUBPT.
        5 | 13 => w & 0x7f00_0000 != 0x1b00_0000 && w & 0x3fe0_0000 != 0x1a00_0000,
        // Loads and stores, the one group too large to exhaust: only the
        // spaces whose every rejection is unallocated.
        4 | 6 | 12 | 14 => memory_undefined(w),
        // Scalar floating-point and Advanced SIMD. The decoder rejects only
        // unallocated top bytes and the scalar rows with M set.
        7 | 15 => true,
        _ => branch_undefined(w),
    };
    if undefined {
        Verdict::Undefined
    } else {
        Verdict::Unmodelled(family(w))
    }
}

// Reserved size and opc pairs of the load/store register rows, which share
// one table across the immediate, unprivileged and register offset forms.
fn reserved_width(w: u32) -> bool {
    let size = w >> 30;
    let opc = (w >> 22) & 3;
    if w & 0x0400_0000 != 0 {
        // Only the 128-bit vector forms use opc 1x, and only with size 00.
        opc >= 2 && size != 0
    } else {
        // PRFM and PRFUM are the allocated size 11, opc 10 encodings.
        size + opc > 4 && !(size == 3 && opc == 2)
    }
}

fn memory_undefined(w: u32) -> bool {
    // Advanced SIMD load/store structures. Bit 31 set is unallocated, and
    // within the allocated half a set bit 21, a reserved opcode and a
    // reserved size with Q clear are too. A nonzero Rm without post-index
    // is not: FEAT_LRCPC3 encodes LDAP1 and STL1 in that field.
    if w & 0x3e00_0000 == 0x0c00_0000 {
        return w >> 31 != 0 || w & 0x0080_0000 != 0 || (w >> 16) & 31 == 0;
    }
    // Load register (literal): opc 11 is PRFM for V 0, unallocated for V 1.
    if w & 0x3b00_0000 == 0x1800_0000 {
        return w >> 30 == 3 && w & 0x0400_0000 != 0;
    }
    // Load/store pair: integer opc 01 is LDPSW, which has no store and no
    // non-temporal form, and the remaining shape there is STGP, which needs
    // absent FEAT_MTE. opc 11 is not unallocated: FEAT_LSUI puts the
    // unprivileged pairs there.
    if w & 0x3a00_0000 == 0x2800_0000 {
        return w >> 30 == 1
            && w & 0x0400_0000 == 0
            && (w & 0x0040_0000 == 0 || (w >> 23) & 3 == 0);
    }
    // Load/store register, immediate and unprivileged forms, and the
    // LDAPUR/STLUR row, which shares the same size and opc table.
    if w & 0x3b00_0000 == 0x3900_0000
        || w & 0x3b20_0000 == 0x3800_0000
        || w & 0x3f20_0c00 == 0x1900_0000
    {
        return reserved_width(w);
    }
    // Register offset: an extend option with bit 1 clear is unallocated.
    if w & 0x3b20_0c00 == 0x3820_0800 {
        return w & 0x4000 == 0 || reserved_width(w);
    }
    false
}

fn branch_undefined(w: u32) -> bool {
    match (w >> 29) & 7 {
        // Conditional branch (immediate) with the high op1 bit or o1 set.
        2 => w & 0x0300_0000 != 0,
        // Exception generation and unconditional branch (register): HVC,
        // SMC, TCANCEL, ERET and DRPS are all UNDEFINED at EL0, and every
        // other opc, op2, op3 and op4 combination is unallocated. The
        // system space, 0xd5, can be emulated by Linux for EL0 instead.
        6 => w >> 24 != 0xd5,
        // B, BL, CBZ, CBNZ, TBZ and TBNZ cover their rows completely, and
        // the rows below them hold FEAT_CMPBR's compare-and-branch forms.
        _ => false,
    }
}

// Best-effort name for the kernel diagnostic. Only the word is authoritative.
fn family(w: u32) -> Family {
    match (w >> 25) & 15 {
        // The exclusive, ordered and atomic rows, where the unmodelled
        // LSE128, LRCPC3, THE and D128 accesses and the reserved Rs, Rt2
        // and Rt fields of the modelled ones both live.
        4 | 6 | 12 | 14 if w & 0x3b00_0000 == 0x0800_0000 || w & 0x3b20_0c00 == 0x3820_0000 => {
            Family::Atomic
        }
        4 | 6 | 12 | 14 => Family::Memory,
        10 | 11 if w >> 24 == 0xd5 => Family::System,
        // A three-source Ra or a tagged add/subtract with a nonzero
        // should-be-zero field: the reserved-field refusals. The rest of
        // data-processing register, such as the FEAT_CPA carry row, has no
        // model rather than a reserved field.
        5 | 13 if w & 0x7f00_0000 == 0x1b00_0000 => Family::Unpredictable,
        8 | 9 => Family::Unpredictable,
        _ => Family::Unknown,
    }
}

// The pinned PV kernel has no SVE/SME, tagged memory, GCS or pointer
// authentication context. An application probing them must get a logical
// SIGILL. Never execute an authenticated branch as an ordinary copy.
fn disabled(w: u32) -> bool {
    // Vector and streaming state, including the EL0 controls.
    w & 0x1e00_0000 == 0x0400_0000 // SVE
        || w & 0x9e00_0000 == 0x8000_0000 // SME
        || w & 0xffff_f8ff == 0xd503_407f // MSR SVCR*
        || matches!(w & !0x20_001f, 0xd51b_4240 | 0xd51b_d0a0) // SVCR, TPIDR2
        // Tagged memory and guarded control stacks.
        || w & 0xff20_0000 == 0xd920_0000
        || w & 0xfe40_0000 == 0x6800_0000 // STGP
        || w & 0xbfc0_c000 == 0x9180_0000 // ADDG/SUBG
        || w & 0xdfe0_fc00 == 0x9ac0_0000 // SUBP/SUBPS
        || matches!(w & 0xffe0_fc00, 0x9ac0_1000 | 0x9ac0_1400) // IRG, GMI
        || w & 0xffff_ec00 == 0xd91f_0c00 // GCSSTR, GCSSTTR
        || w & 0xffff_f0ff == 0xd503_409f // MSR TCO, #imm
        || matches!(w & !0x20_001f, 0xd51b_42e0 | 0xd51b_2520) // TCO, GCSPR
        || matches!(w & !31, 0xd50b_7460 | 0xd50b_7480 | 0xd50b_7700 | 0xd50b_7740 | 0xd52b_7760 | 0xd52b_7720)
        // Non-hint authentication, authenticated data loads and transfers.
        || w & 0xffff_0000 == 0xdac1_0000
        || w & 0xffe0_fc00 == 0x9ac0_3000
        || w & 0xff20_0400 == 0xf820_0400
        || w & 0xffdf_f81f == 0xd61f_081f
        || w & 0xffdf_f800 == 0xd71f_0800
        || matches!(w, 0xd65f_0bff | 0xd65f_0fff | 0xd69f_0bff | 0xd69f_0fff)
}

#[cfg(test)]
mod tests;
