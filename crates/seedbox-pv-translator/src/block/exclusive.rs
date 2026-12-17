//! Keep application reservations in the control page. Only the final
//! compare-and-store uses the physical monitor. No access to scratch or
//! guest memory intervenes between that load and store. EOR/CBNZ preserve
//! the application's flags, including carry across an exclusive sequence.
use super::{mov, slot, Emitter, ANCHOR};

pub(super) const MAX_WORDS: usize = 48;
const ADDRESS: u8 = 37; // address and shape
pub(super) const EPOCH: u8 = 39;
const VALUE: u8 = 40;

// Each row tells Linux how to restore X0..X7 and up to two results, without
// decoding the source instruction. Only CHECK_STORE needs a live register.
const SAVED: u8 = 128;
const LOADED: u8 = 129;
const CHECK_STORE: u8 = 130;
const STORED: u8 = 131;

fn pair(load: bool, r1: u8, r2: u8, index: u8) -> u32 {
    0xa900_0200
        | (u32::from(load) << 22)
        | (u32::from(index) << 15)
        | (u32::from(r2) << 10)
        | u32::from(r1)
}

fn input(to: u8, reg: u8) -> u32 {
    if reg < 8 || reg == ANCHOR {
        slot(true, to, ANCHOR, reg)
    } else {
        mov(to, reg)
    }
}

fn result(from: u8, reg: u8) -> u32 {
    if reg < 8 || reg == ANCHOR {
        slot(false, from, ANCHOR, reg)
    } else {
        mov(reg, from)
    }
}

impl Emitter<'_> {
    pub(super) fn exclusive(&mut self, w: u32, load: bool) {
        let start = self.block.emitted;
        let rn = (w >> 5 & 31) as u8;
        let rt = (w & 31) as u8;
        let second = (w >> 10 & 31) as u8;
        let paired = w & (1 << 21) != 0;
        let shape = (w >> 30) | (u32::from(paired) << 2);
        // Preserve size, single/pair and acquire/release. Use X0 as base,
        // X1/X2 as data, and W6 as the physical store's status.
        let access = (w & 0xc8e0_8000) | if paired { 2 << 10 } else { 31 << 10 } | 1;
        for r in [0, 2, 4, 6] {
            self.emit(pair(false, r, r + 1, r), 0);
        }
        self.emit(if rn == 31 { 0x9100_03e0 } else { input(0, rn) }, SAVED);
        self.emit(0x5280_0007 | shape << 5, SAVED); // mov w7, shape
        if load {
            self.block.results = [rt, second];
            self.emit(0xd53b_d063, SAVED); // mrs x3, tpidrro_el0
            self.emit(access | (31 << 16), SAVED);
            self.emit(pair(false, 0, 7, ADDRESS), SAVED);
            self.emit(pair(false, 1, 2, VALUE), SAVED);
            self.emit(slot(false, 3, ANCHOR, EPOCH), SAVED);
            self.block.count += 1;
            self.emit(result(1, rt), LOADED);
            if paired {
                self.emit(result(2, second), LOADED);
            }
        } else {
            let status = (w >> 16 & 31) as u8;
            self.block.results = [status, 31];
            self.emit(input(1, rt), SAVED);
            if paired {
                self.emit(input(2, second), SAVED);
            }
            self.store_exclusive(access | (6 << 16), paired);
            self.block.count += 1;
            self.emit(slot(false, 31, ANCHOR, EPOCH), STORED);
            self.emit(result(6, status), STORED);
        }
        for r in [0, 2, 4, 6] {
            self.emit(pair(true, r, r + 1, r), if load { LOADED } else { STORED });
        }
        debug_assert!(self.block.emitted - start <= MAX_WORDS as u32);
    }

    fn mismatch(&mut self, lhs: u32, rhs: u32) -> usize {
        self.emit(0xca00_0006 | (rhs << 16) | (lhs << 5), SAVED); // eor x6,...
        let offset = self.block.emitted as usize;
        self.emit(0xb500_0006, SAVED); // cbnz x6, fail
        offset
    }

    fn store_exclusive(&mut self, store: u32, paired: bool) {
        self.emit(pair(true, 3, 4, ADDRESS), SAVED);
        let address = self.mismatch(3, 0);
        let shape = self.mismatch(4, 7);
        self.emit(slot(true, 5, ANCHOR, EPOCH), SAVED);
        self.emit(0xd53b_d066, SAVED); // mrs x6, tpidrro_el0
        let stale = self.mismatch(6, 5);
        self.emit(pair(true, 3, 4, VALUE), SAVED);
        let retry = self.block.emitted;
        // LDXR[BH]/LDXP into X6[/X7], same width and base as the store.
        let load = (store & 0xc820_0000) | 0x005f_0006 | if paired { 7 << 10 } else { 31 << 10 };
        self.emit(load, SAVED);
        let low = self.mismatch(6, 3);
        let high = paired.then(|| self.mismatch(7, 4));
        self.emit(0xd53b_d066, SAVED);
        let changed = self.mismatch(6, 5);
        self.emit(store, SAVED);
        let delta = retry.wrapping_sub(self.block.emitted) & 0x7ffff;
        self.emit(0x3500_0006 | delta << 5, CHECK_STORE); // cbnz w6, retry
        self.emit(0x1400_0002, CHECK_STORE); // b complete
        for index in [address, shape, stale, low, changed]
            .into_iter()
            .chain(high)
        {
            self.block.code[index] |= (self.block.emitted - index as u32) << 5;
        }
        self.emit(0x5280_0026, SAVED); // fail: mov w6, #1
                                       // Complete: once this word retires, recovery can use the saved
                                       // status even when the application's X6 has been put back.
        self.emit(slot(false, 6, ANCHOR, VALUE), CHECK_STORE);
    }
}
