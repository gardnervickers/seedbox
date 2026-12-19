//! Compile one page-bounded A64 fragment. The caller supplies the fetched
//! words, a destination address and a scratch block. Only the kernel can
//! make the finished block visible to the dispatcher.
use crate::aarch64::{classify, Indirect, Instruction, Op, Relative};

mod exclusive;
mod guard;

pub use crate::policy::{Block, Step, WORDS};
use crate::policy::{
    Exit, Link, ANCHOR, BEFORE_DEBIT, BEFORE_RESTORE, CHECK_DEBIT, CREDIT, DIRECT_CALL, EMITTED,
    ENTER, INDIRECT_PROBE, LEAF_RETURN, LITERALS, LIVE_CREDIT, LIVE_X16, RESUME, RETURN_PROBE,
    RETURN_TRAP, SAVE_PAIR, SIDE_EXITS, SLOW, SYSCALL, TARGET, TRANSFER,
};

const REMAINING: u32 = core::mem::offset_of!(crate::policy::arena::Control, remaining) as u32;

impl Block {
    /// Build a compiler window for a host caller. The guest supplies this
    /// same scratch layout in its control page, with the mapping proof.
    pub fn from_words(pc: u64, words: &[u32]) -> Result<Self, Error> {
        if words.is_empty() || words.len() > WORDS {
            return Err(Error::InvalidWindow);
        }
        let mut block = Self {
            pc,
            count: words.len() as u32,
            allowance: WORDS as u32,
            ..Self::default()
        };
        block.source[..words.len()].copy_from_slice(words);
        Ok(block)
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Error {
    InvalidWindow,
    Unsupported,
    OutOfRange,
}

struct Emitter<'a> {
    block: &'a mut Block,
    address: u64,
    runtime: u64,
    pool: usize,
    live_credit: bool,
    literal_uses: [u8; LITERALS],
}

fn mov(dst: u8, src: u8) -> u32 {
    0xaa00_03e0 | (u32::from(src) << 16) | u32::from(dst)
}

fn slot(load: bool, reg: u8, base: u8, index: u8) -> u32 {
    0xf900_0000
        | (u32::from(load) << 22)
        | (u32::from(index) << 10)
        | (u32::from(base) << 5)
        | u32::from(reg)
}

fn save(r: u8) -> u32 {
    slot(false, r, ANCHOR, r)
}

fn restore(r: u8) -> u32 {
    slot(true, r, ANCHOR, r)
}

impl Emitter<'_> {
    fn emit(&mut self, word: u32, restore: u8) {
        let i = self.block.emitted as usize;
        if let (Some(code), Some(step)) = (self.block.code.get_mut(i), self.block.steps.get_mut(i))
        {
            *code = word;
            *step = Step {
                word: self.block.count as u8 | if self.live_credit { LIVE_CREDIT } else { 0 },
                restore,
            };
            self.block.emitted += 1;
        }
    }

    fn literal_slot(&mut self, addr: u64) -> u8 {
        self.block.literals += 1;
        self.pool = self.pool.saturating_sub(2);
        if let Some([lo, hi]) = self
            .block
            .code
            .get_mut(self.pool..)
            .and_then(<[u32]>::first_chunk_mut::<2>)
        {
            *lo = addr as u32;
            *hi = (addr >> 32) as u32;
        }
        self.block.literals
    }

    fn load_slot(&mut self, reg: u8, literal: u8, spill: u8) {
        if let Some(slot) = literal
            .checked_sub(1)
            .and_then(|i| self.literal_uses.get_mut(usize::from(i)))
        {
            *slot = self.block.emitted as u8;
        }
        let displacement = 128 - 2 * u32::from(literal) - self.block.emitted;
        self.emit(0x5800_0000 | displacement << 5 | u32::from(reg), spill);
    }

    fn constant(&mut self, reg: u8, addr: u64, spill: u8) {
        let slot = self.literal_slot(addr);
        self.load_slot(reg, slot, spill);
    }

    // In scratch the literal pool grows downwards. Published entries
    // omit the unused gap between the last instruction and the pool.
    fn finish(&mut self, leaf: bool) -> Result<(), Error> {
        if self.block.fixed != 0 {
            self.payment_trap(5);
        }
        self.side_exits()?;
        if self.block.fixed == 0 {
            self.guard();
        } else if leaf && self.block.emitted + self.block.count + 3 <= EMITTED as u32 {
            self.leaf();
        }
        let start = (self.block.emitted + u32::from(self.block.guard)).next_multiple_of(2);
        let gap = (self.pool as u32).saturating_sub(start);
        if let Some(uses) = self.literal_uses.get(..usize::from(self.block.literals)) {
            for &site in uses {
                if let Some(word) = self.block.code.get_mut(usize::from(site)) {
                    *word = word.wrapping_sub(gap << 5);
                }
            }
        }
        Ok(())
    }

    fn debit(&mut self) {
        self.emit(0x5100_0652, BEFORE_DEBIT); // sub w18,w18,#1
        self.emit(0x3400_0012, CHECK_DEBIT); // cbz w18,pay
    }

    fn payment_trap(&mut self, site: u32) {
        if let Some(word) = self.block.code.get_mut(site as usize) {
            *word |= (self.block.emitted - site) << 5;
        }
        self.emit(0xd420_0000 | (0x524 << 5), CHECK_DEBIT);
        if let Some(&step) = self.block.steps.get(site as usize) {
            if let Some(dst) = self
                .block
                .emitted
                .checked_sub(1)
                .and_then(|i| self.block.steps.get_mut(i as usize))
            {
                *dst = step;
            }
        }
    }

    // Entered only by a patched BL. No instruction before RET can see or
    // change the private link. The ordinary entry still takes logical LR.
    fn leaf(&mut self) {
        self.block.leaf = 1;
        let cbz = self.block.emitted + 1;
        let count = self.block.count;
        self.block.count = 0;
        self.debit();
        for i in 0..count {
            if let Some(&w) = self.block.source.get(i as usize) {
                self.emit(w, 0);
            }
            self.block.count += 1;
        }
        self.payment_trap(cbz);
    }

    fn entry(&mut self) {
        // A kernel return or a slow lookup has already consumed a credit.
        self.emit(restore(TARGET), TARGET + 1);
        if self.block.fixed != 0 {
            self.emit(0x1400_0005, 0); // b body

            // The hash lookup saved X14, X15 and X17. Linked edges can
            // enter later if fewer registers need to be restored.
            self.emit(0xa947_3e0e, INDIRECT_PROBE); // ldp x14,x15,[x16,#112]
            self.emit(restore(TARGET), BEFORE_RESTORE);
            self.debit();
        }
    }

    fn link(&mut self, kind: Link, literal: u8) {
        if let Some(slot) = self.block.links.get_mut(usize::from(self.block.link_count)) {
            *slot = Exit {
                site: self.block.emitted as u8,
                literal,
                kind: kind as u8,
                condition: 0,
            };
            self.block.link_count += 1;
        }
    }

    // A taken branch has a three-word exit. The untaken arm stays in
    // the paid block and consumes just its original instruction.
    fn fits(&self, words: usize) -> bool {
        self.block.emitted as usize + words + 3 * usize::from(self.block.link_count) <= EMITTED
    }

    fn conditional(&mut self, kind: Relative, w: u32, dest: u64) {
        let rn = (w & 31) as u8;
        let borrowed = kind != Relative::Condition && matches!(rn, ANCHOR | CREDIT);
        let test = kind == Relative::TestBit;
        let mask = if test { 0x7ffe0 } else { 0xffffe0 };
        let link = if borrowed {
            self.emit(save(TARGET), 0);
            self.emit(slot(true, TARGET, ANCHOR, rn), TARGET + 1);
            Link::Saved
        } else if test {
            Link::Test14
        } else {
            Link::Cond19
        };
        let literal = self.literal_slot(dest);
        if let Some(slot) = self.block.links.get_mut(usize::from(self.block.link_count)) {
            *slot = Exit {
                condition: self.block.emitted as u8,
                site: 0,
                literal,
                kind: link as u8,
            };
            self.block.link_count += 1;
        }
        if borrowed {
            self.emit((w & !(mask | 31)) | u32::from(TARGET), TARGET + 1);
        } else {
            self.emit(w & !mask, 0);
        }
        self.block.count += 1;
        if borrowed {
            self.emit(restore(TARGET), TARGET + 1);
        }
    }

    fn side_exits(&mut self) -> Result<(), Error> {
        let count = self.block.count;
        for slot in 0..usize::from(self.block.link_count) {
            let Some(&exit) = self.block.links.get(slot) else {
                break;
            };
            if exit.site != 0 {
                break;
            }
            let i = exit.condition as usize;
            if let Some(word) = self.block.code.get_mut(i) {
                *word |= (self.block.emitted - i as u32) << 5;
            }
            if let Some(step) = self.block.steps.get(i) {
                self.block.count = u32::from(step.word);
            }
            if exit.kind != Link::Saved as u8 {
                self.emit(save(TARGET), 0);
            }
            self.load_slot(TARGET, exit.literal, TARGET + 1);
            if let Some(entry) = self.block.links.get_mut(slot) {
                entry.site = self.block.emitted as u8;
            }
            self.gate(ENTER, TARGET + 1)?;
        }
        self.block.count = count;
        Ok(())
    }

    fn gate(&mut self, offset: u64, spill: u8) -> Result<(), Error> {
        let pc = self.address + 4 * u64::from(self.block.emitted);
        let delta = (self.runtime + offset).wrapping_sub(pc) as i64;
        if !(-(1 << 27)..(1 << 27)).contains(&delta) {
            return Err(Error::OutOfRange);
        }
        self.emit(0x1400_0000 | ((delta as u32 >> 2) & 0x03ff_ffff), spill);
        Ok(())
    }

    fn copy(&mut self, w: u32, reads: u32, writes: u32) {
        let regs = reads | writes;
        if regs & (1 << CREDIT) != 0 {
            self.emit(slot(false, CREDIT, ANCHOR, 31), 0);
            self.emit(restore(CREDIT), 0);
            self.live_credit = true;
        }

        if regs & (1 << ANCHOR) == 0 {
            self.emit(w, 0);
            self.block.count += 1;
        } else {
            // Borrow a register unused by the original instruction. A pure
            // output can fault before it replaces X16, so the old value in
            // the control page remains authoritative until the word commits.
            let tmp = (!regs & 0xffff).trailing_zeros() as u8;
            let spill = tmp + 1;
            self.emit(save(tmp), 0);
            self.emit(mov(tmp, ANCHOR), spill);
            if reads & (1 << ANCHOR) != 0 {
                self.emit(slot(true, ANCHOR, tmp, ANCHOR), spill);
                self.emit(w, spill | LIVE_X16);
            } else {
                self.emit(w, spill);
            }
            self.block.count += 1;
            if writes & (1 << ANCHOR) != 0 {
                self.emit(slot(false, ANCHOR, tmp, ANCHOR), spill | LIVE_X16);
            }
            self.emit(mov(ANCHOR, tmp), spill);
            self.emit(restore(tmp), spill);
        }

        if self.live_credit {
            self.emit(save(CREDIT), 0);
            self.emit(slot(true, CREDIT, ANCHOR, 31), 0);
            self.live_credit = false;
        }
    }

    fn address(&mut self, rd: u8, dest: u64, limit: u32) {
        if !matches!(rd, ANCHOR | CREDIT) {
            self.constant(rd, dest, 0);
            self.block.count += 1;
        } else {
            // An unsigned-offset LDR can consume the address in its
            // own destination. Until the load succeeds the saved register
            // is still authoritative, even after the ADR has committed.
            let load = self
                .block
                .source
                .get(..limit as usize)
                .and_then(|s| s.get(self.block.count as usize + 1))
                .copied()
                .filter(|w| {
                    w & 0xffc0_03e0 == 0xf940_0000 | (u32::from(rd) << 5)
                        && !matches!((w & 31) as u8, ANCHOR | CREDIT | 31)
                });
            let tmp = load.map_or(TARGET, |w| (w & 31) as u8);
            self.emit(save(tmp), 0);
            self.constant(tmp, dest, tmp + 1);
            self.emit(slot(false, tmp, ANCHOR, rd), tmp + 1);
            self.block.count += 1;
            if let Some(w) = load {
                self.emit((w & !0x3e0) | (u32::from(tmp) << 5), tmp + 1);
                self.block.count += 1;
            } else {
                self.emit(restore(tmp), tmp + 1);
            }
        }
    }

    fn literal(&mut self, w: u32, dest: u64) {
        let rd = (w & 31) as u8;
        let simd = w & 0x0400_0000 != 0;
        let tmp = if rd == TARGET { 15 } else { TARGET };
        self.emit(save(tmp), 0);
        self.constant(tmp, dest, tmp + 1);
        let opcode = match (simd, w >> 30) {
            (true, 0) => 0xbd40_0000,  // LDR S
            (true, 1) => 0xfd40_0000,  // LDR D
            (true, _) => 0x3dc0_0000,  // LDR Q
            (false, 0) => 0xb940_0000, // LDR W
            (false, 1) => 0xf940_0000, // LDR X
            _ => 0xb980_0000,          // LDRSW
        };
        let reserved = !simd && matches!(rd, ANCHOR | CREDIT);
        let rt = if reserved { tmp } else { rd };
        self.emit(opcode | (u32::from(tmp) << 5) | u32::from(rt), tmp + 1);
        if reserved {
            self.emit(slot(false, tmp, ANCHOR, rd), tmp + 1);
        }
        self.block.count += 1;
        self.emit(restore(tmp), tmp + 1);
    }

    fn cache_type(&mut self, rd: u8) {
        // The kernel provides its user-visible CTR_EL0 with DIC cleared.
        const CTR: u8 = 36;
        if matches!(rd, ANCHOR | CREDIT) {
            self.emit(save(TARGET), 0);
            self.emit(slot(true, TARGET, ANCHOR, CTR), TARGET + 1);
            self.emit(slot(false, TARGET, ANCHOR, rd), TARGET + 1);
            self.block.count += 1;
            self.emit(restore(TARGET), TARGET + 1);
        } else {
            self.emit(slot(true, rd, ANCHOR, CTR), 0);
            self.block.count += 1;
        }
    }

    fn edge(&mut self, op: Op, next: u64) -> Result<(), Error> {
        let spill = TARGET + 1;
        match op {
            Op::Relative(Relative::Call, dest) => {
                // After writing LR the call is committed, even if the
                // branch bypasses X17 setup. The last literal names the
                // new PC until the destination itself becomes live.
                self.constant(30, next, 0);
                let link = if self.block.fixed != 0 {
                    // Before linking, skip the continuation and dispatch the
                    // call. See policy::branch for the two patch positions.
                    self.emit(save(30), DIRECT_CALL);
                    self.emit(0x1400_0005, DIRECT_CALL); // b cold
                    self.emit(restore(30), LEAF_RETURN);
                    self.emit(save(TARGET), LEAF_RETURN);
                    self.emit(mov(TARGET, 30), LEAF_RETURN);
                    self.link(Link::Plain, self.block.literals);
                    self.gate(ENTER, spill | TRANSFER)?;
                    Link::Call
                } else {
                    Link::Plain
                };
                self.emit(save(TARGET), DIRECT_CALL);
                self.constant(TARGET, dest, DIRECT_CALL);
                self.link(link, self.block.literals);
                self.gate(ENTER, spill | TRANSFER)
            }
            Op::Relative(Relative::Jump, dest) => {
                self.emit(save(TARGET), 0);
                self.constant(TARGET, dest, spill);
                self.link(Link::Plain, self.block.literals);
                self.gate(ENTER, spill)
            }
            Op::Indirect(kind, rn) => {
                self.emit(save(TARGET), 0);
                let train = self.block.fixed != 0 && kind == Indirect::Return && rn == 30;
                if train {
                    for word in RETURN_PROBE {
                        self.emit(word, spill);
                    }
                } else if matches!(rn, ANCHOR | CREDIT) {
                    self.emit(slot(true, TARGET, ANCHOR, rn), spill);
                } else if rn != TARGET {
                    // BLR X30 must capture its target before installing the link.
                    self.emit(mov(TARGET, rn), spill);
                }
                let recovery = if kind == Indirect::Call {
                    self.constant(30, next, spill);
                    spill | TRANSFER
                } else {
                    spill
                };
                self.indirect(recovery, train)
            }
            Op::Svc(_) => {
                self.emit(save(TARGET), 0);
                self.constant(TARGET, next, spill);
                self.gate(SYSCALL, spill)
            }
            _ => Err(Error::Unsupported),
        }
    }

    // Keep the branch predictor's history local to this application site.
    // This is the same lookup as SB_FAST in dispatch.S. The cold branch
    // restores the pair there before the full lookup and permission check.
    fn indirect(&mut self, recovery: u8, train: bool) -> Result<(), Error> {
        if train {
            self.emit(0xd420_0000 | (RETURN_TRAP << 5), recovery | TRANSFER);
            // The first trap is patched to SAVE_PAIR. A different return
            // address can then reuse the dispatcher's lookup after its save.
            return self.gate(ENTER + 4, INDIRECT_PROBE);
        }
        const ADD_TARGETS: u32 = 0x9140_020f | ((crate::policy::cache::TARGETS >> 12) << 10);
        self.emit(SAVE_PAIR, recovery);
        for insn in [
            0x927e_362e, // and x14,x17,#0xfffc
            ADD_TARGETS, // add x15,x16,#SB_TARGETS
            0x8b0e_09ee, // add x14,x15,x14,lsl #2
            0xa940_39cf, // ldp x15,x14,[x14]
            0xca11_01ef, // eor x15,x15,x17
            0xb500_006f, // cbnz x15,cold
            0xb400_004e, // cbz x14,cold
            0xd61f_01c0, // br x14
        ] {
            self.emit(insn, INDIRECT_PROBE);
        }
        self.gate(SLOW, INDIRECT_PROBE)
    }

    fn split(&mut self) -> Result<(), Error> {
        let left = if self.block.published != 0 {
            0
        } else {
            self.block.allowance - self.block.count
        };
        let next = self.block.pc + 4 * u64::from(self.block.count);
        self.emit(save(TARGET), 0);
        if left != 0 {
            self.emit(0x5280_0011 | left << 5, TARGET + 1); // MOV W17, left
            self.emit(0xb900_0211 | (REMAINING / 4) << 10, TARGET + 1);
        }
        self.constant(TARGET, next, TARGET + 1);
        if left == 0 {
            self.link(Link::Plain, self.block.literals);
        }
        self.gate(if left == 0 { ENTER } else { RESUME }, TARGET + 1)
    }
}

/// A taken transfer, publication or 64th word ends the logical block.
/// Page and storage limits only split its physical representation.
/// Errors leave only the caller's unpublished scratch block modified.
pub fn translate(block: &mut Block, address: u64, runtime: u64) -> Result<(), Error> {
    let limit = block.count;
    if !(1..=WORDS as u32).contains(&block.allowance)
        || !(1..=block.allowance).contains(&limit)
        || block.fixed > 1
        || (block.fixed != 0 && (block.generation == 0 || block.allowance != WORDS as u32))
        || (block.pc | address | runtime) & 3 != 0
        || (block.pc & 4095) + u64::from(limit) * 4 > 4096
        || block.pc.checked_add(4 * u64::from(limit)).is_none()
        || address.checked_add(512).is_none()
        || runtime.checked_add(4096).is_none()
    {
        return Err(Error::InvalidWindow);
    }
    block.count = 0;
    block.emitted = 0;
    block.literals = 0;
    block.published = 0;
    block.guard = 0;
    block.leaf = 0;
    block.link_count = 0;
    block.results = [31; 2];
    let mut e = Emitter {
        block,
        address,
        runtime,
        pool: 128,
        live_credit: false,
        literal_uses: [0; LITERALS],
    };
    e.entry();
    let mut leaf = e.block.fixed != 0;
    while e.block.count < limit {
        // Reserve for simultaneous X16/X18 spills and the longest split,
        // or an inline indirect lookup and the fixed entry payment trap.
        if !e.fits(17) || e.pool < EMITTED + 4 {
            break;
        }
        let pc = e.block.pc + u64::from(e.block.count) * 4;
        let Some(&w) = e.block.source.get(e.block.count as usize) else {
            break;
        };
        let mut i = Instruction::new(w);
        if classify(pc, &mut i).is_err() {
            if e.block.count > 0 {
                break; // An earlier instruction can still fault or redirect.
            }
            e.block.error = w;
            return Err(Error::Unsupported);
        }
        match i.op {
            Op::Copy | Op::Brk(_) => e.copy(w, i.reads, i.writes),
            Op::Skip => e.copy(0xd503_201f, 0, 0),
            Op::Undefined => e.copy(0, 0, 0),
            Op::ThreadReadOnly => e.copy(mov((w & 31) as u8, 31), 0, i.writes),
            Op::CacheType => e.cache_type((w & 31) as u8),
            Op::Publish => {
                e.copy(w, i.reads, 0);
                // Even an interruption during spill restoration must enter
                // the next instruction with a fresh mapping check and debit.
                e.block.published = 1;
                break;
            }
            Op::ClearExclusive => e.copy(slot(false, 31, ANCHOR, exclusive::EPOCH), 0, 0),
            Op::LoadExclusive | Op::StoreExclusive => {
                // One pair of recovery destinations per fragment. A split
                // continues the same logical block and the same debit.
                if e.fits(exclusive::MAX_WORDS + 6) {
                    e.exclusive(w, matches!(i.op, Op::LoadExclusive));
                }
                break;
            }
            Op::Relative(Relative::Adr | Relative::Adrp, dest) => {
                e.address((w & 31) as u8, dest, limit)
            }
            Op::Relative(Relative::Literal, dest) => e.literal(w, dest),
            Op::Relative(
                kind @ (Relative::Condition | Relative::Compare | Relative::TestBit),
                dest,
            ) => {
                if usize::from(e.block.link_count) == SIDE_EXITS {
                    break;
                }
                e.conditional(kind, w, dest);
            }
            op => {
                e.edge(op, pc + 4)?;
                e.block.count += 1;
                return e.finish(leaf && matches!(op, Op::Indirect(Indirect::Return, 30)));
            }
        }
        leaf &= matches!(i.op, Op::Copy)
            && (i.reads | i.writes) & ((1 << ANCHOR) | (1 << CREDIT) | (1 << 30)) == 0;
    }
    e.split()?;
    e.finish(false)
}

#[cfg(test)]
mod tests;
