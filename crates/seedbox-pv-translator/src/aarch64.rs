//! Decode one little-endian A64 instruction from an already fetched window.
//! Every copyable class has an explicit mask. Unknown encodings never become
//! copies just because they do not look like branches.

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
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Memory {
    None,
    Load(u8),
    Store(u8),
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
    let rd = w & 31;
    let rn = (w >> 5) & 31;
    let rm = (w >> 16) & 31;
    let wide = w >> 31 != 0;
    let opc = (w >> 29) & 3;
    let mut insn = Instruction {
        word: w,
        op: Op::Copy,
        reads: 0,
        writes: 0,
        reads_nzcv: false,
        writes_nzcv: false,
        memory: Memory::None,
    };

    // B/BL, B.cond, CBZ/CBNZ, TBZ/TBNZ. Bit 4 distinguishes B.cond from BC.cond.
    if w & 0x7c00_0000 == 0x1400_0000 {
        let kind = if wide {
            insn.writes = 1 << 30;
            Relative::Call
        } else {
            Relative::Jump
        };
        insn.op = Op::Relative(kind, target(pc, w, 26, 2)?);
    } else if w & 0xff00_0010 == 0x5400_0000 {
        insn.reads_nzcv = w & 14 != 14;
        insn.op = Op::Relative(Relative::Condition, target(pc, w >> 5, 19, 2)?);
    } else if w & 0x7e00_0000 == 0x3400_0000 {
        insn.reads = gpr(rd);
        insn.op = Op::Relative(Relative::Compare, target(pc, w >> 5, 19, 2)?);
    } else if w & 0x7e00_0000 == 0x3600_0000 {
        insn.reads = gpr(rd);
        insn.op = Op::Relative(Relative::TestBit, target(pc, w >> 5, 14, 2)?);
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
    } else if w & 0xffe0_001f == 0xd400_0001 {
        insn.op = Op::Svc((w >> 5) as u16);
        insn.reads = 0x13f; // Linux X0..X5 and X8
        insn.writes = 1;
    } else if w & 0xffe0_001f == 0xd420_0000 {
        insn.op = Op::Brk((w >> 5) as u16);
    } else if w & 0x1f00_0000 == 0x1000_0000 {
        let imm = ((w >> 5) & 0x7ffff) << 2 | ((w >> 29) & 3);
        insn.op = if wide {
            Op::Relative(Relative::Adrp, target(pc & !4095, imm, 21, 12)?)
        } else {
            Op::Relative(Relative::Adr, target(pc, imm, 21, 0)?)
        };
        insn.writes = gpr(rd);
    } else if w & 0x3f00_0000 == 0x1800_0000 && w >> 30 != 3 {
        // Integer LDR W, LDR X, LDRSW. Exclude SIMD and PRFM.
        insn.op = Op::Relative(Relative::Literal, target(pc, w >> 5, 19, 2)?);
        insn.writes = gpr(rd);
        insn.memory = Memory::Load(if w >> 30 == 1 { 8 } else { 4 });
    } else if w & 0x1f80_0000 == 0x1100_0000 {
        // ADD/SUB immediate. Register 31 in Rd is SP unless setting flags.
        insn.writes_nzcv = opc & 1 != 0;
        insn.reads = 1 << rn;
        insn.writes = if insn.writes_nzcv { gpr(rd) } else { 1 << rd };
    } else if w & 0x1f20_0000 == 0x0b00_0000 || w & 0x1f00_0000 == 0x0a00_0000 {
        // Shifted-register arithmetic and logic. ROR is logical only.
        let arithmetic = w & (1 << 24) != 0;
        if (!wide && w & (1 << 15) != 0) || (arithmetic && (w >> 22) & 3 == 3) {
            return Err(Error::Unsupported(w));
        }
        insn.reads = gpr(rn) | gpr(rm);
        insn.writes = gpr(rd);
        insn.writes_nzcv = if arithmetic { opc & 1 != 0 } else { opc == 3 };
    } else if w & 0x1f80_0000 == 0x1280_0000 {
        // MOVN, MOVZ, MOVK. Only MOVK reads the previous value.
        if opc == 1 || (!wide && w & (1 << 22) != 0) {
            return Err(Error::Unsupported(w));
        }
        insn.reads = if opc == 3 { gpr(rd) } else { 0 };
        insn.writes = gpr(rd);
    } else if w & 0x3f00_0000 == 0x3900_0000 || w & 0x3f20_0000 == 0x3800_0000 {
        // Integer loads and stores with unsigned, unscaled or indexed offsets.
        let unsigned = w & (1 << 24) != 0;
        let mode = (w >> 10) & 3;
        let writeback = !unsigned && mode & 1 != 0;
        let size = w >> 30;
        let op = (w >> 22) & 3;
        if (!unsigned && mode == 2)
            || (writeback && rn == rd && rn != 31)
            || (op >= 2 && size + op > 4)
        {
            return Err(Error::Unsupported(w));
        }
        insn.reads = 1 << rn;
        if writeback {
            insn.writes = 1 << rn;
        }
        if op == 0 {
            insn.reads |= gpr(rd);
            insn.memory = Memory::Store(1 << size);
        } else {
            insn.writes |= gpr(rd);
            insn.memory = Memory::Load(1 << size);
        }
    } else if w != 0xd503_201f {
        // Only NOP is safe among hints, system instructions and barriers.
        return Err(Error::Unsupported(w));
    }
    Ok(insn)
}

#[cfg(test)]
mod tests;
