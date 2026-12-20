use super::{gpr, Instruction};

// The operands are used both to virtualize X16 and to choose a spill register.
// In particular, the accumulator of a multiply-add and Rd of BFM are inputs.
pub(super) fn decode(i: &mut Instruction) -> bool {
    let w = i.word;
    let rd = w & 31;
    let rn = w >> 5 & 31;
    let rm = w >> 16 & 31;
    let ra = w >> 10 & 31;
    let wide = w >> 31 != 0;
    let opc = w >> 29 & 3;
    let n = w >> 22 & 1;
    let imms = w >> 10 & 63;

    i.reads = gpr(rn);
    i.writes = gpr(rd);
    if w & 0x1f80_0000 == 0x1100_0000 || w & 0x1fe0_0000 == 0x0b20_0000 {
        // ADD/SUB immediate or extended register.
        i.reads = 1 << rn;
        if w & (1 << 28) == 0 {
            if (w >> 10) & 7 > 4 {
                return false;
            }
            i.reads |= gpr(rm);
        }
        i.writes_nzcv = opc & 1 != 0;
        if !i.writes_nzcv {
            i.writes = 1 << rd;
        }
    } else if w & 0x1f20_0000 == 0x0b00_0000 || w & 0x1f00_0000 == 0x0a00_0000 {
        let arithmetic = w & (1 << 24) != 0;
        if (!wide && imms >= 32) || (arithmetic && (w >> 22) & 3 == 3) {
            return false;
        }
        i.reads |= gpr(rm);
        i.writes_nzcv = if arithmetic { opc & 1 != 0 } else { opc == 3 };
    } else if w & 0x1f80_0000 == 0x1280_0000 {
        // MOVN, MOVZ, MOVK.
        if opc == 1 || (!wide && n != 0) {
            return false;
        }
        i.reads = if opc == 3 { gpr(rd) } else { 0 };
    } else if w & 0x1f80_0000 == 0x1200_0000 {
        // Logical immediate. The top set bit of N:~imms selects a power
        // of two. A one-bit element or all-ones element is reserved.
        let pattern = (n << 6) | (!imms & 63);
        if (!wide && n != 0) || pattern < 2 || pattern.is_power_of_two() {
            return false;
        }
        i.writes_nzcv = opc == 3;
        if !i.writes_nzcv {
            i.writes = 1 << rd;
        }
    } else if w & 0x1f80_0000 == 0x1300_0000 {
        // SBFM, BFM and UBFM.
        if opc == 3 || n != w >> 31 || (!wide && w & 0x20_8000 != 0) {
            return false;
        }
        if opc == 1 {
            i.reads |= gpr(rd);
        }
    } else if w & 0x7fa0_0000 == 0x1380_0000 {
        if n != w >> 31 || (!wide && imms >= 32) {
            return false;
        }
        i.reads |= gpr(rm); // EXTR
    } else if w & 0xffe0_7c10 == 0xba00_0400 || w & 0xffff_bc1f == 0x3a00_080d {
        i.writes = 0; // RMIF and SETF8/16
        i.reads_nzcv = true;
        i.writes_nzcv = true;
    } else if w & 0x1fe0_fc00 == 0x1a00_0000 {
        i.reads |= gpr(rm); // ADC, SBC
        i.reads_nzcv = true;
        i.writes_nzcv = opc & 1 != 0;
    } else if w & 0x3fe0_0800 == 0x1a80_0000 {
        i.reads |= gpr(rm); // conditional select
        i.reads_nzcv = w & 0xe000 != 0xe000;
    } else if w & 0x3fe0_0410 == 0x3a40_0000 {
        if w & 0x800 == 0 {
            i.reads |= gpr(rm); // conditional compare, register form
        }
        i.writes = 0;
        i.reads_nzcv = w & 0xe000 != 0xe000;
        i.writes_nzcv = true;
    } else if w & 0x7ff0_0000 == 0x11c0_0000 {
        // CSSC SMAX, UMAX, SMIN and UMIN immediate.
    } else if w & 0x7fff_0000 == 0x5ac0_0000 {
        // RBIT, REV, CLZ, CLS and CSSC CTZ, CNT, ABS.
        return imms <= 8 && (imms != 3 || wide);
    } else if w & 0x7fe0_0000 == 0x1ac0_0000 {
        // Divide, variable shifts and CRC32.
        i.reads |= gpr(rm);
        return matches!(imms, 2 | 3 | 8..=11 | 24..=27)
            || ((16..=23).contains(&imms) && wide == (imms & 3 == 3));
    } else if w & 0x7f00_0000 == 0x1b00_0000 {
        i.reads |= gpr(rm);
        match (w >> 21) & 7 {
            0 => i.reads |= gpr(ra),                     // MADD/MSUB
            1 | 5 if wide => i.reads |= gpr(ra),         // SMADDL/UMADDL and subtract
            2 | 6 if wide && w & 0xfc00 == 0x7c00 => (), // SMULH/UMULH
            _ => return false,
        }
    } else {
        return false;
    }
    true
}
