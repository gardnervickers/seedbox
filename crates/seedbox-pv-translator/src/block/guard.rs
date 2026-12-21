//! Optional fast entry for readable source blocks. A direct edge
//! can branch here for the lifetime of this arena. Long blocks can use
//! the dispatcher's comparison loop without repeating its hash lookup.
//! No instruction changes NZCV. Linux needs just the entry and commit offsets.
use super::{slot, Emitter, ANCHOR, TARGET, WORDS};
use crate::policy::{RETRY, SAVE_PAIR, SHARED_GUARD, VERIFY};

const CODE: i32 = 32;
const GENERATION: u8 = 33;
const A: u8 = 14;
const B: u8 = 15;
const LOAD_PAIR: u32 = SAVE_PAIR | (1 << 22);

impl Emitter<'_> {
    pub(super) fn guard(&mut self) {
        let b = &mut self.block;
        let size = 12 + 4 * b.count.div_ceil(2);
        let end = b.emitted + size;
        if b.generation == 0 || b.allowance != WORDS as u32 {
            return;
        }
        let start = b.emitted as i32;
        if end > self.pool as u32 {
            // Direct links save the pair. Table hits have already saved it.
            // Pass the packed header in X14 for the ordinary exact check.
            let i = b.emitted as usize;
            let gate = self.runtime.wrapping_add(VERIFY);
            let delta = gate.wrapping_sub(self.address + 4 * (i as u64 + 2)) as i64;
            if i + usize::from(SHARED_GUARD) <= self.pool
                && (-(1 << 27)..(1 << 27)).contains(&delta)
            {
                if let Some([a, c, d]) = b.code.get_mut(i..).and_then(<[u32]>::first_chunk_mut::<3>)
                {
                    *a = SAVE_PAIR;
                    *c = 0x1000_000e | imm19(-CODE / 4 - start - 1); // adr x14, header
                    *d = branch((delta >> 2) as i32);
                    b.guard = SHARED_GUARD;
                }
            }
            return;
        }
        let original = (end.next_multiple_of(2) + 2 * u32::from(b.literals)) as i32;
        let fail = end as i32 - 2;
        let fallback = self
            .runtime
            .wrapping_add(RETRY)
            .wrapping_sub(self.address + 4 * u64::from(end - 1)) as i64;
        if !(-(1 << 27)..(1 << 27)).contains(&fallback) {
            return;
        }
        let mut pos = start;
        let mut put = |word| {
            if let Some(dst) = b.code.get_mut(pos as usize) {
                *dst = word;
            }
            pos += 1;
        };
        // Hashed entries have saved X14/X15 already.
        put(SAVE_PAIR);
        // Debit before any source load can fault. A mismatch retries the
        // lookup with this credit, including when the generation changed.
        put(0x5100_0652); // sub w18,w18,#1
        put(0x3500_0052); // cbnz w18, check
        put(0xd420_0000 | (0x524 << 5)); // same payment trap as fixed text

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
            let pc = start + 4 + pair as i32 * 4;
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
        put(LOAD_PAIR);
        put(branch(1 - fail)); // body starts at word zero
        put(LOAD_PAIR);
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
