use super::{gpr, Instruction};

// The entire FP/SIMD arithmetic space is position independent. Classify
// the few operations that cross register banks. All vector state stays in
// hardware, including across the integer-only dispatcher and compiler.
pub(super) fn decode(i: &mut Instruction) -> bool {
    let w = i.word;
    let rn = gpr(w >> 5 & 31);
    let rd = gpr(w & 31);
    match w >> 24 {
        0x1e | 0x9e => {
            if w & 0x0020_0000 == 0 || w & 0xfc00 == 0 {
                // Conversions, which name a general register only in the
                // combinations below. Rounding mode (bits 20:19) selects the
                // row and opcode (bits 18:16) the operation; FEAT_FPRCVT
                // filled the rest of the rows with conversions between two
                // SIMD&FP registers, which have no general register at all.
                match ((w >> 19) & 3, (w >> 16) & 7) {
                    // SCVTF, UCVTF and FMOV from a general register, the
                    // latter also to the upper half of a 128-bit vector.
                    (0, 2 | 3) | (0 | 1, 7) => i.reads = rn,
                    // FCVT*S and FCVT*U to a general register, FMOV from one
                    // and from the upper half, and FJCVTZS.
                    (_, 0 | 1) | (0, 4..=6) | (1 | 3, 6) => i.writes = rd,
                    _ => {}
                }
                i.writes_nzcv = w & 0xffff_fc00 == 0x1e7e_0000; // FJCVTZS
            } else if w >> 24 == 0x9e {
                return false;
            } else if w & 0x3c00 == 0x2000 {
                i.writes_nzcv = true; // FCMP, FCMPE
            } else if w & 0xc00 == 0x400 || w & 0xc00 == 0xc00 {
                i.reads_nzcv = w & 0xe000 != 0xe000; // FCCMP, FCCMPE, FCSEL
                i.writes_nzcv = w & 0xc00 == 0x400;
            }
        }
        0x0e | 0x4e if w & 0x00e0_8400 == 0x400 => match w >> 11 & 15 {
            1 | 3 => i.reads = rn,  // DUP, INS
            5 | 7 => i.writes = rd, // SMOV, UMOV
            _ => {}
        },
        0x1f | 0x0e | 0x0f | 0x2e | 0x2f | 0x4e | 0x4f | 0x5e | 0x5f | 0x6e | 0x6f | 0x7e
        | 0x7f | 0xce => {}
        _ => return false,
    }
    true
}
