//! Compile one page-bounded A64 fragment. The caller supplies the fetched
//! words, a destination address and a scratch block. Only the kernel can
//! make the finished block visible to the dispatcher.
use crate::aarch64::{classify, Indirect, Instruction, Op, Relative};

mod exclusive;
mod guard;

use crate::policy::{
    Build, Exit, Link, ANCHOR, BEFORE_DEBIT, BEFORE_RESTORE, CHECK_DEBIT, CREDIT, DIRECT_CALL,
    EMITTED, ENTER, INDIRECT_PROBE, LEAF_RETURN, LIVE_CREDIT, LIVE_X16, RESUME, SIDE_EXITS, SLOW,
    SYSCALL, TARGET, TRANSFER,
};
pub use crate::policy::{Step, WORDS};

const REMAINING: u32 = 276;

#[repr(C)]
pub struct Block {
    pub pc: u64,
    pub generation: u64,
    /// Available words on input, consumed words on success.
    pub count: u32,
    pub allowance: u32,
    pub emitted: u32,
    pub error: u32,
    pub source: [u32; WORDS],
    pub steps: [Step; EMITTED],
    pub results: [u8; 2],
    pub literals: u8,
    pub published: u8,
    pub guard: u8,
    // At most two terminal edges plus the earlier conditional exits.
    pub links: [Exit; 2 + SIDE_EXITS],
    /// Linux guarantees this text cannot change during this arena lifetime.
    pub fixed: u8,
    pub leaf: u8,
    pub sides: u8,
    pub code: [u32; 128],
}

const _: () = {
    assert!(core::mem::size_of::<Block>() == 1024);
    assert!(core::mem::offset_of!(Block, source) == 32);
    assert!(core::mem::offset_of!(Block, steps) == 288);
    assert!(core::mem::offset_of!(Block, code) == 512);
};

impl Block {
    /// Build a compiler window for a host caller. The guest supplies this
    /// same scratch layout in its control page, with the mapping proof.
    pub fn from_words(pc: u64, words: &[u32]) -> Result<Self, Error> {
        if words.is_empty() || words.len() > WORDS {
            return Err(Error::InvalidWindow);
        }
        let mut source = [0; WORDS];
        source[..words.len()].copy_from_slice(words);
        Ok(Self {
            pc,
            generation: 0,
            count: words.len() as u32,
            allowance: WORDS as u32,
            emitted: 0,
            error: 0,
            source,
            steps: [Step::default(); EMITTED],
            results: [0; 2],
            literals: 0,
            published: 0,
            guard: 0,
            links: [Exit::default(); 2 + SIDE_EXITS],
            fixed: 0,
            leaf: 0,
            sides: 0,
            code: [0; 128],
        })
    }
}

impl From<&Block> for Build {
    fn from(b: &Block) -> Self {
        Self {
            count: b.count,
            allowance: b.allowance,
            emitted: b.emitted,
            literals: b.literals,
            guard: b.guard,
            fixed: b.fixed,
            published: b.published,
            results: b.results,
            leaf: b.leaf,
            sides: b.sides,
        }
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
    literal_uses: [u8; 16],
    start: u32,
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
        self.block.code[i] = word;
        self.block.steps[i] = Step {
            word: self.block.count as u8 | if self.live_credit { LIVE_CREDIT } else { 0 },
            restore,
        };
        self.block.emitted += 1;
    }

    fn literal_slot(&mut self, addr: u64) -> u8 {
        self.block.literals += 1;
        self.pool -= 2;
        self.block.code[self.pool] = addr as u32;
        self.block.code[self.pool + 1] = (addr >> 32) as u32;
        self.block.literals
    }

    fn load_slot(&mut self, reg: u8, literal: u8, spill: u8) {
        self.literal_uses[literal as usize - 1] = self.block.emitted as u8;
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
            self.side_exits()?;
            if leaf && self.block.emitted + self.block.count + 3 <= EMITTED as u32 {
                self.leaf();
            }
        } else {
            self.guard();
        }
        let start = (self.block.emitted + u32::from(self.block.guard)).next_multiple_of(2);
        let gap = (self.pool as u32) - start;
        for &site in &self.literal_uses[..self.block.literals as usize] {
            self.block.code[site as usize] -= gap << 5;
        }
        Ok(())
    }

    fn debit(&mut self) {
        self.emit(0x5100_0652, BEFORE_DEBIT); // sub w18,w18,#1
        self.emit(0x3400_0012, CHECK_DEBIT); // cbz w18,pay
    }

    fn payment_trap(&mut self, site: u32) {
        self.block.code[site as usize] |= (self.block.emitted - site) << 5;
        self.emit(0xd420_0000 | (0x524 << 5), CHECK_DEBIT);
        self.block.steps[self.block.emitted as usize - 1] = self.block.steps[site as usize];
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
            self.emit(self.block.source[i as usize], 0);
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
        let index = usize::from(self.block.links[0].site != 0);
        let site = self.block.emitted as u8;
        let condition = if matches!(kind, Link::Cond19 | Link::Test14) {
            site - 6
        } else {
            0
        };
        self.block.links[index] = Exit {
            site,
            literal,
            kind: kind as u8,
            condition,
        };
    }

    // Reserve a three-word cold exit and a payment trap per fallthrough.
    fn fits(&self, words: usize) -> bool {
        self.block.emitted as usize + words + 4 * self.block.sides as usize <= EMITTED
    }

    fn fallthrough(&mut self, kind: Relative, w: u32, dest: u64) {
        let condition = self.block.emitted as u8;
        let test = kind == Relative::TestBit;
        let mask = if test { 0x7ffe0 } else { 0xffffe0 };
        let slot = 2 + self.block.sides as usize;
        self.block.links[slot] = Exit {
            condition,
            site: 0,
            literal: self.literal_slot(dest),
            kind: if test { Link::Test14 } else { Link::Cond19 } as u8,
        };
        self.block.sides += 1;
        self.emit(w & !mask, 0);
        self.block.count += 1;
        self.start = self.block.count;
        self.debit();
    }

    fn side_exits(&mut self) -> Result<(), Error> {
        let count = self.block.count;
        for slot in 2..2 + self.block.sides as usize {
            let exit = self.block.links[slot];
            let i = exit.condition as usize;
            self.block.code[i] |= (self.block.emitted - i as u32) << 5;
            self.block.count = u32::from(self.block.steps[i].word);
            self.emit(save(TARGET), 0);
            self.load_slot(TARGET, exit.literal, TARGET + 1);
            self.block.links[slot].site = self.block.emitted as u8;
            self.gate(ENTER, TARGET + 1)?;
            self.payment_trap(i as u32 + 2);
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

    fn copy(&mut self, w: u32, regs: u32) {
        if regs & (1 << CREDIT) == 0 {
            return self.copy_with_anchor(w, regs);
        }
        // Keep the original instruction, even for pair accesses and
        // writeback involving both reserved registers.
        self.emit(slot(false, CREDIT, ANCHOR, 31), 0);
        self.emit(restore(CREDIT), 0);
        self.live_credit = true;
        self.copy_with_anchor(w, regs);
        self.emit(save(CREDIT), 0);
        self.emit(slot(true, CREDIT, ANCHOR, 31), 0);
        self.live_credit = false;
    }

    fn copy_with_anchor(&mut self, w: u32, regs: u32) {
        if regs & (1 << ANCHOR) == 0 {
            self.emit(w, 0);
            self.block.count += 1;
            return;
        }
        // Temporarily move the anchor to a register unused by this instruction.
        // Run the original word unchanged, including any address writeback.
        let tmp = (!regs & 0xffff).trailing_zeros() as u8;
        let spill = tmp + 1;
        self.emit(save(tmp), 0);
        self.emit(mov(tmp, ANCHOR), spill);
        self.emit(slot(true, ANCHOR, tmp, ANCHOR), spill);
        self.emit(w, spill | LIVE_X16);
        self.block.count += 1;
        self.emit(slot(false, ANCHOR, tmp, ANCHOR), spill | LIVE_X16);
        self.emit(mov(ANCHOR, tmp), spill);
        self.emit(restore(tmp), spill);
    }

    fn address(&mut self, rd: u8, dest: u64) {
        if !matches!(rd, ANCHOR | CREDIT) {
            self.constant(rd, dest, 0);
            self.block.count += 1;
        } else {
            self.emit(save(TARGET), 0);
            self.constant(TARGET, dest, TARGET + 1);
            self.emit(slot(false, TARGET, ANCHOR, rd), TARGET + 1);
            self.block.count += 1;
            self.emit(restore(TARGET), TARGET + 1);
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

    fn conditional(&mut self, kind: Relative, w: u32, next: u64) -> Result<Link, Error> {
        let test = kind == Relative::TestBit;
        let mask = if test { 0x7ffe0 } else { 0xffffe0 };
        let rn = (w & 31) as u8;
        let borrowed = kind != Relative::Condition && matches!(rn, ANCHOR | CREDIT);
        let spill = TARGET + 1;
        if borrowed {
            self.emit(save(TARGET), 0);
            self.emit(slot(true, TARGET, ANCHOR, rn), spill);
            self.emit((w & !(mask | 31)) | (3 << 5) | u32::from(TARGET), spill);
        } else {
            self.emit((w & !mask) | (4 << 5), 0);
            self.emit(save(TARGET), 0);
        }
        self.constant(TARGET, next, spill);
        self.link(
            if borrowed { Link::Saved } else { Link::Plain },
            self.block.literals,
        );
        self.gate(ENTER, spill)?;
        if borrowed {
            return Ok(Link::Saved);
        }
        self.emit(save(TARGET), 0);
        Ok(if test { Link::Test14 } else { Link::Cond19 })
    }

    fn edge(&mut self, op: Op, w: u32, next: u64) -> Result<(), Error> {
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
            Op::Relative(kind, dest) => {
                let link = match kind {
                    Relative::Condition | Relative::Compare | Relative::TestBit => {
                        self.conditional(kind, w, next)?
                    }
                    Relative::Jump => {
                        self.emit(save(TARGET), 0);
                        Link::Plain
                    }
                    _ => return Err(Error::Unsupported),
                };
                self.constant(TARGET, dest, spill);
                self.link(link, self.block.literals);
                self.gate(ENTER, spill)
            }
            Op::Indirect(kind, rn) => {
                self.emit(save(TARGET), 0);
                // BLR X30 must capture its target before installing the link.
                if matches!(rn, ANCHOR | CREDIT) {
                    self.emit(slot(true, TARGET, ANCHOR, rn), spill);
                } else if rn != TARGET {
                    self.emit(mov(TARGET, rn), spill);
                }
                let recovery = if kind == Indirect::Call {
                    self.constant(30, next, spill);
                    spill | TRANSFER
                } else {
                    spill
                };
                if self.fits(13) {
                    self.indirect(recovery)
                } else {
                    self.gate(ENTER, recovery)
                }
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
    fn indirect(&mut self, recovery: u8) -> Result<(), Error> {
        self.emit(0xa907_3e0e, recovery); // stp x14,x15,[x16,#112]
        for insn in [
            0x927e_362e, // and x14,x17,#0xfffc
            0x9140_820f, // add x15,x16,#SB_TARGETS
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
            self.block.allowance - (self.block.count - self.start)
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

/// Compile until a control transfer, credit boundary, page end or slot limit.
/// Errors leave only the caller's unpublished scratch block modified.
pub fn translate(block: &mut Block, address: u64, runtime: u64) -> Result<(), Error> {
    let limit = block.count;
    if !(1..=WORDS as u32).contains(&block.allowance)
        || !(1..=block.allowance).contains(&limit)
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
    block.sides = 0;
    block.links.fill(Exit::default());
    block.results = [31; 2];
    let mut e = Emitter {
        block,
        address,
        runtime,
        pool: 128,
        live_credit: false,
        literal_uses: [0; 16],
        start: 0,
    };
    e.entry();
    let mut leaf = e.block.fixed != 0;
    while e.block.count < limit {
        // Allow simultaneous X16/X18 spills plus the longest split.
        if !e.fits(17) || e.pool < EMITTED + 4 {
            break;
        }
        let pc = e.block.pc + u64::from(e.block.count) * 4;
        let w = e.block.source[e.block.count as usize];
        let mut i = Instruction::new(w);
        if classify(pc, &mut i).is_err() {
            if e.block.count > 0 {
                break; // An earlier instruction can still fault or redirect.
            }
            e.block.error = w;
            return Err(Error::Unsupported);
        }
        match i.op {
            Op::Copy | Op::Brk(_) => e.copy(w, i.reads | i.writes),
            Op::Skip => e.copy(0xd503_201f, 0),
            Op::Undefined => e.copy(0, 0),
            Op::ThreadReadOnly => e.copy(mov((w & 31) as u8, 31), i.writes),
            Op::CacheType => e.cache_type((w & 31) as u8),
            Op::Publish => {
                e.copy(w, i.reads);
                // Even an interruption during spill restoration must enter
                // the next instruction with a fresh mapping check and debit.
                e.block.published = 1;
                break;
            }
            Op::ClearExclusive => e.copy(slot(false, 31, ANCHOR, exclusive::EPOCH), 0),
            Op::LoadExclusive | Op::StoreExclusive => {
                // One pair of recovery destinations per fragment. A split
                // continues the same logical block and the same debit.
                if e.fits(exclusive::MAX_WORDS + 6) {
                    e.exclusive(w, matches!(i.op, Op::LoadExclusive));
                }
                break;
            }
            Op::Relative(Relative::Adr | Relative::Adrp, dest) => e.address((w & 31) as u8, dest),
            Op::Relative(Relative::Literal, dest) => e.literal(w, dest),
            Op::Relative(
                kind @ (Relative::Condition | Relative::Compare | Relative::TestBit),
                dest,
            ) if e.block.fixed != 0
                && (e.block.sides as usize) < SIDE_EXITS
                && e.block.count + 1 < limit
                && (kind == Relative::Condition || !matches!((w & 31) as u8, ANCHOR | CREDIT)) =>
            {
                e.fallthrough(kind, w, dest);
            }
            op => {
                e.edge(op, w, pc + 4)?;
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
