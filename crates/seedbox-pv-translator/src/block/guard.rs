//! Optional fast entry for short, readable source blocks. A direct edge
//! can branch here for the lifetime of this arena. Any stale mapping, byte
//! mismatch or exhausted credit returns to ordinary dispatch before debit.
//! No instruction changes NZCV. Linux needs just the entry and commit offsets.
use super::{slot, Emitter, ANCHOR, TARGET, WORDS};

const CODE: i32 = 32;
const GENERATION: u8 = 33;
const CREDITS: u32 = 34;
const A: u8 = 14;
const B: u8 = 15;
const SAVE_PAIR: u32 = 0xa900_0000 | (15 << 10) | (16 << 5) | 14;
const LOAD_PAIR: u32 = SAVE_PAIR | 1 << 22;

impl Emitter<'_> {
    pub(super) fn guard(&mut self) {
        let b = &mut self.block;
        let size = 14 + 4 * b.count.div_ceil(2);
        let end = b.emitted + size;
        if b.generation == 0
            || b.allowance != WORDS as u32
            || b.count > 16
            || end > self.pool as u32
        {
            return;
        }
        let start = b.emitted as i32;
        let original = (end.next_multiple_of(2) + 2 * u32::from(b.literals)) as i32;
        let fail = end as i32 - 2;
        let fallback = self
            .runtime
            .wrapping_sub(self.address + 4 * u64::from(end - 1)) as i64;
        if !(-(1 << 27)..(1 << 27)).contains(&fallback) {
            return;
        }
        let mut pos = start;
        let mut put = |word| {
            b.code[pos as usize] = word;
            pos += 1;
        };
        put(SAVE_PAIR | (14 << 15)); // hashed entries have saved X14/X15 already
                                     // Check the mapping generation, then the exact source in pairs and
                                     // a final single word if necessary. LDR literal uses the packed copy.
        for pair in 0..=b.count.div_ceil(2) {
            let first = pair == 0;
            let single = !first && 2 * pair > b.count;
            let offset = pair.saturating_sub(1) * 2;
            let expected = if first {
                (8 - CODE) / 4
            } else {
                original + offset as i32
            };
            let pc = start + 1 + pair as i32 * 4;
            if first {
                put(slot(true, A, ANCHOR, GENERATION));
            } else if single {
                put(0xb940_022e | offset << 10); // ldr w14, [x17, #offset*4]
            } else {
                put(slot(true, A, TARGET, (offset / 2) as u8));
            }
            let literal = if single { 0x1800_0000 } else { 0x5800_0000 };
            put(literal | imm19(expected - pc - 1) | u32::from(B));
            put(0xca0f_01ce); // eor x14,x14,x15
            put(0xb500_000e | imm19(fail - pc - 3)); // cbnz x14, fail
        }
        put(LOAD_PAIR | CREDITS << 15);
        put(0x5100_05ce); // sub w14,w14,#1
        put(0x3400_00ae); // cbz w14, fail
        put(0x9100_05ef); // add x15,x15,#1 (hit)
        put(SAVE_PAIR | CREDITS << 15); // commit credit and hit together
        put(LOAD_PAIR | 14 << 15);
        put(branch(1 - fail)); // body starts at word zero
        put(LOAD_PAIR | 14 << 15);
        put(branch((fallback >> 2) as i32));
        debug_assert_eq!(pos, end as i32);
        b.guard = size as u8;
    }
}

fn imm19(words: i32) -> u32 {
    ((words as u32) & 0x7ffff) << 5
}

fn branch(words: i32) -> u32 {
    0x1400_0000 | (words as u32 & 0x03ff_ffff)
}
