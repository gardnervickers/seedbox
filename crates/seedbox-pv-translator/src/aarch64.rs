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
    Unsupported(u32),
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
                let size = w >> 30;
                let vector = w & 0x0400_0000 != 0;
                if size == 3 {
                    if vector {
                        return Err(Error::Unsupported(w));
                    }
                    insn.op = Op::Skip; // literal PRFM
                } else {
                    insn.op = Op::Relative(Relative::Literal, target(pc, w >> 5, 19, 2)?);
                    insn.memory = if vector {
                        Memory::Load(4 << size)
                    } else {
                        insn.writes = gpr(rd);
                        Memory::Load(if size == 1 { 8 } else { 4 })
                    };
                }
                true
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
        if w < 0x10000
            || matches!(w & 0xffe0_001f, 0xd440_0000 | 0xd4a0_0001..=0xd4a0_0003)
            || disabled(w)
        {
            // UDF, HLT, DCPS1..3 outside debug state, or an unavailable extension.
            insn.op = Op::Undefined;
        } else {
            return Err(Error::Unsupported(w));
        }
    }
    Ok(())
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
