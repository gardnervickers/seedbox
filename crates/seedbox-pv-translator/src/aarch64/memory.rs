use super::{gpr, Instruction, Memory, Op};

pub(super) fn decode(i: &mut Instruction) -> bool {
    let w = i.word;
    let rt = w & 31;
    let rn = w >> 5 & 31;
    let rt2 = w >> 10 & 31;
    let rm = w >> 16 & 31;
    let size = w >> 30;
    let op = w >> 22 & 3;
    let vector = w & 0x0400_0000 != 0;
    let mut load = op & 1 != 0;
    let mut width = 1u8 << size;
    let mut data = if vector { 0 } else { gpr(rt) };
    i.reads = 1 << rn;
    if w & 0x3a00_0000 == 0x2800_0000 {
        // Integer and SIMD pairs. Bit 23 distinguishes pre/post-index
        // from signed offset and non-temporal forms.
        let mode = w >> 23 & 3;
        if size == 3 || (!vector && size == 1 && (!load || mode == 0)) {
            return false;
        }
        if !vector {
            data |= gpr(rt2);
        }
        if mode & 1 != 0 {
            i.writes = 1 << rn;
        }
        width = if vector {
            4 << size
        } else if size == 2 {
            8
        } else {
            4
        };
    } else if w & 0x3b00_0000 == 0x3900_0000
        || w & 0x3b20_0000 == 0x3800_0000
        || w & 0x3b20_4c00 == 0x3820_4800
    {
        if w & (1 << 24) == 0 {
            if w & (1 << 21) != 0 {
                i.reads |= gpr(rm); // register offset
            } else if w & 0x400 != 0 {
                i.writes = 1 << rn;
            } else if vector && w & 0x800 != 0 {
                return false;
            }
        }
        if vector {
            if op >= 2 {
                if size != 0 {
                    return false;
                }
                width = 16;
            }
        } else if size == 3 && op == 2 {
            // PRFM/PRFUM address hint, never a data access.
            return i.writes == 0 && (w & 0x0100_0800 != 0x800 || w & 0x20_0000 != 0);
        } else {
            if size + op > 4 {
                return false;
            }
            load = op != 0;
        }
    } else if w & 0xbe00_0000 == 0x0c00_0000 {
        // SIMD structure loads/stores. Only the post-index form can
        // read an offset GPR. All data operands are vector registers.
        if w & 0x0080_0000 != 0 {
            i.reads |= gpr(rm);
            i.writes = 1 << rn;
        } else if rm != 0 {
            return false;
        }
        if w & 0x0100_0000 == 0 {
            let opcode = (w >> 12) & 15;
            if w & 0x20_0000 != 0
                || !matches!(opcode, 0 | 2 | 4 | 6 | 7 | 8 | 10)
                || (w & 0x4000_0c00 == 0x0c00 && matches!(opcode, 0 | 4 | 8))
            {
                return false;
            }
            width = 8 << (w >> 30);
        } else {
            width = match (w >> 14) & 3 {
                0 => 1,
                1 if w & 0x400 == 0 => 2,
                2 if w & 0x800 == 0 && w & 0x1400 != 0x1400 => 4 << (w >> 10 & 1),
                3 if load && w & 0x1000 == 0 => 1 << (w >> 10 & 3),
                _ => return false,
            };
        }
    } else if w & 0xfb20_0c00 == 0x1900_0400 {
        // MOPS copy/set. Preserve the original data instruction and the
        // live NZCV between the prologue, main operation and epilogue.
        let set = op == 3;
        if vector == set || (set && w & 0xc000 == 0xc000) {
            return false;
        }
        i.reads = gpr(rt) | gpr(rn) | gpr(rm);
        i.writes = gpr(rt) | gpr(rn) | if set { 0 } else { gpr(rm) };
        i.reads_nzcv = if set { w & 0xc000 != 0 } else { op != 0 };
        i.writes_nzcv = !i.reads_nzcv;
        i.memory = Memory::Block;
        return true;
    } else if w & 0x3f20_0c00 == 0x1900_0000 {
        // LDAPUR/STLUR, including sign-extending loads.
        if size + op > 4 {
            return false;
        }
        load = op != 0;
    } else if w & 0x3fbf_7c00 == 0x089f_7c00 || w & 0x3fff_fc00 == 0x38bf_c000 {
        // STLR/LDAR and their limited ordering variants, LDAPR.
        load = w & 0x0040_0000 != 0 || w & 0x3000_0000 != 0;
    } else if w & 0x3f80_0000 == 0x0800_0000 && (w & 0x0020_0000 == 0 || size >= 2) {
        if w & 0x0020_0000 != 0 {
            data |= gpr(rt2);
            width *= 2;
        } else if rt2 != 31 {
            return false;
        }
        if load {
            if rm != 31 {
                return false;
            }
            i.op = Op::LoadExclusive;
        } else {
            i.writes = gpr(rm);
            i.op = Op::StoreExclusive;
        }
    } else if w & 0x3fa0_7c00 == 0x08a0_7c00 {
        i.reads |= gpr(rm) | gpr(rt); // CAS
        i.writes = gpr(rm);
        i.memory = Memory::Atomic(width);
        return true;
    } else if w & 0xffe0_0c00 == 0xf820_0000 && matches!(w >> 12 & 15, 9..=11 | 13) {
        // LS64 transfers eight consecutive GPRs. The validating stores
        // also write a status register. All address checks stay native.
        let kind = w >> 12 & 15;
        if rt > 22 || rt & 1 != 0 || (matches!(kind, 9 | 13) && rm != 31) {
            return false;
        }
        if kind == 13 {
            i.writes = 0xff << rt;
        } else {
            i.reads |= 0xff << rt;
            i.writes = gpr(rm);
        }
        i.memory = Memory::Atomic(64);
        return true;
    } else if w & 0x3f20_0c00 == 0x3820_0000 && w >> 12 & 15 <= 8 {
        i.reads |= gpr(rm); // LSE fetch-and-op, SWP
        i.writes = gpr(rt);
        i.memory = Memory::Atomic(width);
        return true;
    } else if w & 0xbfa0_7c00 == 0x0820_7c00 && (rm | rt) & 1 == 0 {
        // CASP uses two even/odd register pairs.
        i.writes = gpr(rm) | gpr(rm + 1);
        i.reads |= i.writes | gpr(rt) | gpr(rt + 1);
        i.memory = Memory::Atomic(8 << size);
        return true;
    } else {
        return false;
    }
    if i.writes & data != 0 {
        return false; // constrained-unpredictable writeback
    }
    if load {
        i.writes |= data;
        i.memory = Memory::Load(width);
    } else {
        i.reads |= data;
        i.memory = Memory::Store(width);
    }
    true
}
