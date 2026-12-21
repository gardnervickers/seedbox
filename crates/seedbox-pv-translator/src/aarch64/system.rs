use super::{gpr, Instruction, Op};

// Keep the application's TLS and clocks on their ordinary Linux paths.
// Do not expose the guest-return epoch, a physical wait, or host entropy.
pub(super) fn decode(i: &mut Instruction) -> bool {
    let w = i.word;
    let rt = gpr(w & 31);
    match w {
        0xd503_205f | 0xd503_207f => i.op = Op::Skip, // WFE, WFI
        0xd503_211f | 0xd503_215f | 0xd503_219f | 0xd503_21df => {
            // PAC*/AUT*1716 are HINTs on this guest. Keep both implicit
            // dependencies for a precise spill even on implementations with PAC.
            i.reads = (1 << 16) | (1 << 17);
            i.writes = 1 << 17;
        }
        0xd503_251f => {
            // CHKFEAT names no operand: X16 carries the query and the answer.
            // The remaining hint space really has none, so this is the one
            // encoding there that depends on the application's X16.
            i.reads = 1 << 16;
            i.writes = 1 << 16;
        }
        0xd503_231f | 0xd503_235f | 0xd503_239f | 0xd503_23df | 0xd503_20ff => {
            i.reads = 1 << 30;
            i.writes = 1 << 30;
        }
        0xd503_233f | 0xd503_237f | 0xd503_23bf | 0xd503_23ff => {
            i.reads = (1 << 30) | (1 << 31);
            i.writes = 1 << 30;
        }
        0xd503_405f | 0xd503_415f | 0xd503_403f | 0xd503_413f => {} // DIT, SSBS
        0xd500_401f | 0xd500_403f | 0xd500_405f => {
            i.reads_nzcv = true;
            i.writes_nzcv = true;
        }
        _ if w & 0xffff_ffc0 == 0xd503_1000 => {
            i.reads = rt;
            i.op = Op::Skip; // WFET, WFIT
        }
        _ if w & 0xffff_f01f == 0xd503_201f => {} // HINT including BTI
        _ if w & 0xffff_f0ff == 0xd503_305f => i.op = Op::ClearExclusive,
        _ if w & 0xffff_f0ff == 0xd503_309f
            || w & 0xffff_f3ff == 0xd503_323f
            || w & 0xffff_f0ff == 0xd503_30df =>
        {
            i.op = Op::Publish; // DSB (including nXS) and ISB
        }
        _ if w & 0xffff_f0ff == 0xd503_30bf || w == 0xd503_30ff => {}
        _ => {
            match w & !31 {
                0xd53b_0020 => {
                    i.writes = rt;
                    i.op = Op::CacheType;
                }
                0xd53b_d060 => {
                    i.writes = rt;
                    i.op = Op::ThreadReadOnly;
                }
                0xd53b_2400 | 0xd53b_2420 => i.op = Op::Undefined, // RNDR, RNDRRS
                0xd53b_4200 => {
                    i.reads_nzcv = true;
                    i.writes = rt;
                }
                0xd51b_4200 => {
                    i.reads = rt;
                    i.writes_nzcv = true;
                }
                0xd53b_42c0 | 0xd53b_a280 | 0xd53b_d040 | 0xd53b_4400 | 0xd53b_4420
                | 0xd53b_42a0 | 0xd53b_00e0 | 0xd53b_e000 | 0xd53b_e020 | 0xd53b_e040
                | 0xd53b_e0a0 | 0xd53b_e0c0 => i.writes = rt,
                0xd51b_42c0 | 0xd51b_a280 | 0xd51b_d040 | 0xd51b_4400 | 0xd51b_4420
                | 0xd51b_42a0 => i.reads = rt,
                0xd50b_7380 | 0xd50b_73a0 | 0xd50b_73e0 => i.reads = rt, // CFP, DVP, CPP
                // EL0 CPU identification registers, handled by Linux.
                _ if w & 0xffff_f000 == 0xd538_0000 => i.writes = rt,
                0xd50b_7520 => {
                    i.reads = rt;
                    i.op = Op::Publish; // IC IVAU
                }
                0xd50b_7420 | 0xd50b_7a20 | 0xd50b_7b20 | 0xd50b_7c20 | 0xd50b_7d20
                | 0xd50b_7e20 => i.reads = rt, // DC
                _ => return false,
            }
        }
    }
    true
}
