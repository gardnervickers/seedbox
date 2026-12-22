// SPDX-License-Identifier: GPL-2.0
//! The kernel resolves a cold edge with the task stopped. Hot direct edges
//! jump straight to a metered immutable entry. Both paths use the same
//! remaining-instruction allowance. Every thread of one `mm_struct` shares
//! the translation cache and the control page; the credit counter in that
//! page is saved and restored at each kernel entry, so it stays per thread.
use core::cell::Cell;

use super::decode::{decode, Error};
use super::emit::{self, Row, Slot};
use super::{Control, INSTRUCTIONS};
use crate::text::{Mapping, VmaCache};

pub const PAGE: usize = 4096;
pub const SLOTS: u16 = 8192;
pub const LENGTH: usize = PAGE + SLOTS as usize * emit::SIZE;
const BUCKETS: usize = 4096;
const PIECE: u64 = 256;
const ZF: u64 = 1 << 6;
const NT: u64 = 1 << 14;
/// The flags IRETQ loads at CPL3: CF, PF, AF, ZF, SF, TF, DF, OF, NT, RF, AC
/// and ID. IF and IOPL need a privilege Linux never grants, and VM, VIF and
/// VIP need CPL0. IRETQ ignores those without faulting.
const RETURNED: u64 = 0x25_4dd5;
/// Linux's 32-bit user code segment, which exists in every x86-64 kernel.
const COMPATIBILITY: u16 = 0x23;

#[repr(C)]
#[derive(Default, Clone, Copy, Debug, PartialEq, Eq)]
pub struct Stamp {
    pub switches: u64,
    pub text: u64,
    pub generation: u64,
}

/// Access to Linux while the current task alone owns its translation arena.
/// Recovery needs only pinned slots, never a user read or an allocation.
pub trait Guest {
    fn slot(&self, id: u16) -> Option<&Slot>;
    fn writable(&mut self, id: u16) -> Option<&mut Slot>;
    fn observe(&self) -> Stamp;
    fn mapping(&self, pc: u64) -> Mapping;
    fn mapping_range(&self, pc: u64) -> (Mapping, u64, u64) {
        (self.mapping(pc), 0, 0)
    }
    fn read(&mut self, pc: u64, out: &mut [u8]) -> bool;
    fn charge(&mut self);
    fn clock(&self) -> u64;
}

/// Layout of Linux x86-64 pt_regs on the dedicated PV kernel.
#[repr(C)]
#[derive(Default, Clone, Copy, Debug, PartialEq, Eq)]
pub struct Frame {
    pub r15: u64,
    pub r14: u64,
    pub r13: u64,
    pub r12: u64,
    pub bp: u64,
    pub bx: u64,
    pub r11: u64,
    pub r10: u64,
    pub r9: u64,
    pub r8: u64,
    pub ax: u64,
    pub cx: u64,
    pub dx: u64,
    pub si: u64,
    pub di: u64,
    pub orig_ax: u64,
    pub ip: u64,
    pub cs: u64,
    pub flags: u64,
    pub sp: u64,
    pub ss: u64,
}

impl Frame {
    fn register(&mut self, n: u8) -> Option<&mut u64> {
        Some(match n {
            0 => &mut self.ax,
            1 => &mut self.cx,
            2 => &mut self.dx,
            3 => &mut self.bx,
            4 => &mut self.sp,
            5 => &mut self.bp,
            6 => &mut self.si,
            7 => &mut self.di,
            8 => &mut self.r8,
            9 => &mut self.r9,
            10 => &mut self.r10,
            11 => &mut self.r11,
            12 => &mut self.r12,
            13 => &mut self.r13,
            14 => &mut self.r14,
            15 => &mut self.r15,
            _ => return None,
        })
    }
}

#[repr(u32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reason {
    Ready,
    Retry,
    Unmapped,
    Inaccessible,
    Denied,
    Truncated,
    TooLong,
    Unsupported,
    Invalid,
    Allocation,
    /// #GP at `address` with `bytes` as its error code.
    Protection,
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct Outcome {
    pub address: u64,
    pub reason: Reason,
    pub bytes: u32,
}

impl Outcome {
    fn new(reason: Reason, address: u64) -> Self {
        Self {
            reason,
            address,
            bytes: 0,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Entry {
    Interrupt,
    Syscall,
    Break,
}

#[repr(C)]
#[derive(Debug, Default)]
pub struct Stats {
    pub charges: u64,
    pub compilations: u64,
    pub hits: u64,
    pub links: u64,
    pub resets: u64,
    pub draws: u64,
    pub pieces: u64,
    pub debits: u64,
}

// Linux allocates the zero-filled states outside its small kernel stack.
// The index uses one-based slot numbers. A whole-cache reset discards all
// links at once; sibling threads track the reset counter so stale pending
// edges never patch recycled slots.
#[repr(C)]
pub struct Shared {
    pub compilations: u64,
    pub hits: u64,
    pub links: u64,
    pub resets: u64,
    base: u64,
    text: u64,
    pub capacity: u16,
    used: u16,
    vma: VmaCache,
    buckets: [u16; BUCKETS],
}

#[repr(C)]
pub struct ThreadState {
    snapshot: Stats,
    charges: u64,
    pub draws: u64,
    pieces: u64,
    seed: u64,
    restart: u64,
    original_count: u64,
    tail: u64,
    piece: u64,
    pending_reset: u64,
    period: u32,
    credits: u32,
    pending: u16,
    at: u8,
    pub remaining: u8,
    restart_left: u8,
    extra: u8,
    /// Set when the IRETQ at the current PC cannot complete.
    refused: Refused,
}

/// Linux allocates this zeroed, so `No` must be zero.
#[repr(u32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Refused {
    No,
    Protection(u16),
    Segment,
}

/// Access to the process-wide cache. Every thread of the same `mm_struct`
/// reaches the very same object, and Linux runs a sibling thread whenever
/// this one sleeps, so a borrow may never span a call that can sleep: page
/// allocation, a source read, a mapping lookup or a progress charge. Each
/// borrow below covers one span of policy with no such call in it.
pub trait Mm {
    fn with<R>(&mut self, act: impl FnOnce(&mut Shared) -> R) -> R;
}

/// A host test and the single-threaded wrapper own their state outright.
impl Mm for Shared {
    fn with<R>(&mut self, act: impl FnOnce(&mut Shared) -> R) -> R {
        act(self)
    }
}

pub struct State {
    pub thread: ThreadState,
    pub shared: Shared,
}

const _: () = {
    assert!(core::mem::size_of::<Frame>() == 168);
    assert!(core::mem::size_of::<Control>() == 64);
    assert!(core::mem::size_of::<Stats>() == 64);
    assert!(core::mem::size_of::<Outcome>() == 16);
    assert!(core::mem::align_of::<Shared>() <= 8);
    assert!(core::mem::align_of::<ThreadState>() <= 8);
};

impl Shared {
    pub fn init(&mut self, base: u64, capacity: u16) {
        self.base = base;
        self.capacity = capacity;
    }

    pub fn address(&self, id: u16) -> u64 {
        self.base + PAGE as u64 + u64::from(id) * emit::SIZE as u64
    }

    fn reset(&mut self, text: u64) {
        if self.used != 0 {
            self.resets += 1;
            self.buckets.fill(0);
            self.used = 0;
        }
        self.text = text;
    }

    /// Linux walks its own mapping structures under a lock it can sleep on,
    /// so the lookup runs between borrows and its answer is cached after.
    fn mapping(mm: &mut impl Mm, guest: &impl Guest, pc: u64) -> Mapping {
        let before = guest.observe();
        if let Some(m) = mm.with(|s| s.vma.lookup(pc, before.generation, before.text)) {
            return m;
        }
        let (m, start, end) = guest.mapping_range(pc);
        let stable = guest.observe().text == before.text;
        mm.with(|s| {
            if stable {
                s.vma.insert(start, end, before.text, m);
            }
        });
        m
    }

    fn read(
        mm: &mut impl Mm,
        guest: &mut impl Guest,
        pc: u64,
        bytes: &mut [u8],
    ) -> Result<bool, Outcome> {
        let mapping = Self::mapping(mm, guest, pc);
        if mapping.present == 0 {
            return Err(Outcome::new(Reason::Unmapped, pc));
        }
        if mapping.special != 0 || pc.wrapping_sub(mm.with(|s| s.base)) < LENGTH as u64 {
            return Err(Outcome::new(Reason::Denied, pc));
        }
        if mapping.executable == 0 {
            // Linux x86 access_error() handles a nonpresent instruction
            // fetch like a read. PROT_NONE fails immediately. An accessible
            // VMA faults in the page first, which can itself raise SIGBUS.
            let reason = if mapping.readable == 0 && mapping.writable == 0 {
                Reason::Inaccessible
            } else if guest.read(pc, &mut [0]) {
                Reason::Denied
            } else {
                Reason::Truncated
            };
            return Err(Outcome::new(reason, pc));
        }
        if !guest.read(pc, bytes) {
            return Err(Outcome::new(Reason::Truncated, pc));
        }
        Ok(mapping.stable(pc, bytes.len() as u64))
    }

    fn fetch(
        mm: &mut impl Mm,
        guest: &mut impl Guest,
        pc: u64,
        buf: &mut [u8; emit::SOURCE],
    ) -> Result<(usize, bool), Outcome> {
        let n = emit::SOURCE.min(PAGE - pc as usize % PAGE);
        let (first, rest) = buf.split_at_mut(n);
        let mut stable = Self::read(mm, guest, pc, first)?;
        if n < 15 && decode(first) == Err(Error::Truncated) {
            // Request the second page only for a straddling instruction.
            // Keep that instruction alone so the next block is page-local.
            let tail = rest
                .get_mut(..15 - n)
                .ok_or(Outcome::new(Reason::Invalid, pc))?;
            stable &= Self::read(mm, guest, pc.wrapping_add(n as u64), tail)?;
            let length = decode(buf).map_or(15, |i| i.bytes.len());
            return Ok((length, stable));
        }
        Ok((n, stable))
    }
}

impl ThreadState {
    pub fn init(&mut self, period: u32, seed: u64) {
        self.period = period;
        self.credits = period;
        self.seed = seed;
    }

    pub fn stats(&mut self, shared: &Shared) -> &Stats {
        self.snapshot = Stats {
            charges: self.charges,
            compilations: shared.compilations,
            hits: shared.hits,
            links: shared.links,
            resets: shared.resets,
            draws: self.draws,
            pieces: self.pieces,
            debits: self
                .charges
                .wrapping_mul(u64::from(self.period))
                .wrapping_add(u64::from(self.period.wrapping_sub(self.credits))),
        };
        &self.snapshot
    }

    /// Signal delivery, sigreturn or rseq redirected execution explicitly.
    pub fn transfer(&mut self) {
        self.remaining = 0;
        self.restart_left = 0;
        self.pending = 0;
        self.piece = 0;
        self.tail = 0;
        self.extra = 0;
        self.refused = Refused::No;
    }

    fn pay(&mut self, guest: &mut impl Guest) {
        self.credits = self.period;
        self.charges += 1;
        guest.charge();
    }

    /// Pay before any source access, including a faulting first fetch.
    /// Charging can queue Linux work. Re-enter with the paid allowance so
    /// neither an interrupted charge nor a fetch retry subtracts twice.
    fn debit(&mut self, guest: &mut impl Guest) -> bool {
        if self.credits != 0 && (self.remaining == 0 || self.extra != 0) {
            if self.remaining == 0 {
                self.remaining = INSTRUCTIONS;
            }
            self.extra = 0;
            self.credits -= 1;
        }
        if self.credits == 0 {
            self.pay(guest);
            return true;
        }
        false
    }

    fn lookup(
        &mut self,
        shared: &mut impl Mm,
        pc: u64,
        stamp: Stamp,
        guest: &mut impl Guest,
    ) -> Result<u16, Outcome> {
        let hash = (pc ^ (pc >> 12) ^ (pc >> 24)) as usize & (BUCKETS - 1);
        let invalid = Outcome::new(Reason::Invalid, pc);
        let mut link = shared
            .with(|s| s.buckets.get(hash).copied())
            .ok_or(invalid)?;
        let mut source = [0u8; emit::SOURCE];
        let mut fetched = None;
        for _ in 0..12 {
            let Some(id) = link.checked_sub(1) else { break };
            let slot = guest.slot(id).ok_or(invalid)?;
            link = slot.chain;
            if slot.pc != pc || slot.allowance != self.remaining {
                continue;
            }
            if slot.stable == 0 {
                // Permissions and the exact original bytes are both needed.
                // A writable alias need not cause any syscall before a jump.
                if fetched.is_none() {
                    fetched = Some(Shared::fetch(shared, guest, pc, &mut source)?);
                    if guest.observe() != stamp {
                        return Err(Outcome::new(Reason::Retry, pc));
                    }
                }
                let slot = guest.slot(id).ok_or(invalid)?;
                let n = usize::from(slot.source_len);
                if n > fetched.ok_or(invalid)?.0 || slot.source.get(..n) != source.get(..n) {
                    continue;
                }
            }
            shared.with(|s| s.hits += 1);
            return Ok(id);
        }
        let (n, stable) = match fetched {
            Some(f) => f,
            None => {
                let f = Shared::fetch(shared, guest, pc, &mut source)?;
                if guest.observe() != stamp {
                    return Err(Outcome::new(Reason::Retry, pc));
                }
                f
            }
        };
        // Pin the candidate slot's backing page before mutating shared state.
        // If allocation sleeps, retry cleanly without wiping sibling entries.
        let candidate = shared.with(|s| {
            if s.capacity == 0 {
                None
            } else if s.used == s.capacity {
                Some(0)
            } else {
                Some(s.used)
            }
        });
        let allocation = Outcome::new(Reason::Allocation, pc);
        if guest.writable(candidate.ok_or(allocation)?).is_none() {
            return Err(allocation);
        }
        if guest.observe() != stamp {
            return Err(Outcome::new(Reason::Retry, pc));
        }
        // The slot taken next is exactly the pinned candidate, so writing it
        // allocates nothing and no sibling thread runs while it is written.
        let (id, chain, address, base) = shared.with(|s| {
            if s.used == s.capacity {
                s.reset(s.text);
            }
            (
                s.used,
                s.buckets.get(hash).copied().unwrap_or_default(),
                s.address(s.used),
                s.base,
            )
        });
        if Some(id) != candidate {
            return Err(invalid);
        }
        let slot = guest.writable(id).ok_or(allocation)?;
        let input = source.get(..n).ok_or(invalid)?;
        slot.compile(pc, self.remaining, address, base, input)
            .map_err(|e| Outcome {
                reason: match e {
                    Error::Unsupported => Reason::Unsupported,
                    Error::TooLong => Reason::TooLong,
                    Error::Truncated => Reason::Invalid,
                },
                address: pc,
                bytes: u32::from_le_bytes([source[0], source[1], source[2], source[3]]),
            })?;
        slot.stable = u8::from(stable);
        slot.chain = chain;
        shared.with(|s| {
            if let Some(head) = s.buckets.get_mut(hash) {
                s.used += 1;
                *head = id + 1;
                s.compilations += 1;
            }
        });
        Ok(id)
    }

    fn connect(
        &mut self,
        shared: &mut impl Mm,
        guest: &mut impl Guest,
        entry: u64,
        pc: u64,
    ) -> Option<()> {
        let id = self.pending.checked_sub(1)?;
        if id >= shared.with(|s| s.used) {
            return None;
        }
        let slot = guest.writable(id)?;
        let row = slot.row(self.at)?;
        if slot.destinations[usize::from(row.how == emit::SECOND)] != pc
            || row.left != self.remaining && !(row.left == 0 && self.remaining == INSTRUCTIONS)
        {
            return None;
        }
        let after = shared.with(|s| s.address(id)) + emit::ENTRY as u64 + u64::from(self.at) + 5;
        slot.link(
            self.at,
            i32::try_from(entry.wrapping_sub(after) as i64).ok()?,
        )?;
        shared.with(|s| s.links += 1);
        Some(())
    }

    /// Only the final, IRQ-masked return commits the candidate frame.
    pub fn dispatch(
        &mut self,
        shared: &mut impl Mm,
        guest: &mut impl Guest,
        ctl: &Cell<Control>,
        frame: &mut Frame,
    ) -> Outcome {
        let pc = frame.ip;
        let refused = |reason, bytes| Outcome {
            reason,
            address: pc,
            bytes,
        };
        match core::mem::replace(&mut self.refused, Refused::No) {
            Refused::No => (),
            Refused::Protection(code) => return refused(Reason::Protection, code.into()),
            Refused::Segment => return refused(Reason::Unsupported, 0xcf48),
        }
        if self.restart_left != 0 {
            if pc == self.restart {
                self.remaining = self.restart_left;
            }
            self.restart_left = 0;
        }
        // A charge accounts for guest progress and can yield the CPU to a
        // sibling thread, so nothing is borrowed across it.
        if self.debit(guest) {
            return Outcome::new(Reason::Retry, pc);
        }
        let stamp = guest.observe();
        shared.with(|s| {
            if stamp.text != s.text {
                s.reset(stamp.text);
            }
        });
        let found = self.lookup(shared, pc, stamp, guest);
        let now = guest.observe();
        if now != stamp {
            // A page allocation or source read slept. Recheck both mappings
            // and bytes before exposing a new edge, even on a failed fetch.
            shared.with(|s| {
                if now.text != s.text {
                    s.reset(now.text);
                }
            });
            return Outcome::new(Reason::Retry, pc);
        }
        let id = match found {
            Ok(id) => id,
            Err(err) => return err,
        };
        let Some(slot) = guest.slot(id) else {
            return Outcome::new(Reason::Invalid, pc);
        };
        let address = shared.with(|s| s.address(id)) + emit::ENTRY as u64;
        frame.ip = address + u64::from(slot.body);
        let repeat = slot.repeat;
        let stable = slot.stable;
        if repeat != 0 {
            let count = count(frame.cx, repeat);
            let limit = if self.piece == 0 { PIECE } else { self.piece };
            self.original_count = frame.cx;
            self.piece = count.min(limit);
            self.tail = count - self.piece;
            if self.tail != 0 {
                frame.cx = self.piece;
            }
        } else {
            self.piece = 0;
            if self.pending != 0 && self.pending_reset == shared.with(|s| s.resets) && stable != 0 {
                self.connect(shared, guest, address, pc);
            }
        }
        self.pending = 0;
        ctl.set(Control {
            credits: self.credits,
            ..ctl.get()
        });
        Outcome::new(Reason::Ready, pc)
    }

    fn recover_string(&mut self, frame: &mut Frame, slot: &Slot, row: Row) -> Option<()> {
        let left = count(frame.cx, slot.repeat);
        // Only a split replaced RCX. In particular, a zero-count addr32
        // string can leave the high half intact. Preserve the native result.
        if self.tail != 0 {
            frame.cx = if row.how == emit::STRING && left == self.piece {
                // A fault before the first iteration still sees all 64 bits.
                self.original_count
            } else {
                self.tail.checked_add(left)?
            };
        }
        if row.how == emit::STRING {
            self.piece = left;
        } else {
            self.piece = 0;
            self.pieces += 1;
            let more = slot.repeat & emit::COMPARE == 0
                || (frame.flags & ZF != 0) == (slot.repeat & emit::EQUAL != 0);
            if left == 0 && self.tail != 0 && more {
                self.extra = 1;
            } else {
                self.remaining = row.left.checked_sub(1)?;
                frame.ip = slot.pc.wrapping_add(u64::from(slot.source_len));
            }
        }
        self.tail = 0;
        Some(())
    }

    fn random(&mut self, frame: &mut Frame, slot: &Slot) -> Option<()> {
        // A SplitMix64 counter stream private to this task. Width affects
        // only the destination merge. There is one draw per committed trap.
        let reg = frame.register(slot.register)?;
        let mut value = self.seed.wrapping_add(
            self.draws
                .wrapping_add(1)
                .wrapping_mul(0x9e37_79b9_7f4a_7c15),
        );
        value = (value ^ (value >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        value = (value ^ (value >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        value ^= value >> 31;
        *reg = match slot.width {
            2 => (*reg & !0xffff) | (value & 0xffff),
            4 => u64::from(value as u32),
            8 => value,
            _ => return None,
        };
        frame.flags = (frame.flags & !0x8d5) | 1;
        self.draws = self.draws.wrapping_add(1);
        Some(())
    }

    /// Commit an IRETQ whose five words are all read, or refuse it with the
    /// frame unchanged. The next dispatch reports a refusal.
    fn interrupt_return(&mut self, frame: &mut Frame, popped: [u64; 5]) {
        let [ip, cs, flags, sp, ss] = popped;
        // Only the low 16 bits of a selector's stack word count.
        let (cs, ss) = (cs as u16, ss as u16);
        // The GDT has one other code segment a program can load and no other
        // stack segment, so the processor refuses the rest. The LDT (bit 2
        // of a selector) is whatever modify_ldt put there, never 64-bit code.
        self.refused = if frame.flags & NT != 0 {
            Refused::Protection(0)
        } else if cs == COMPATIBILITY || (cs | ss) & 4 != 0 {
            Refused::Segment
        } else if cs != frame.cs as u16 {
            Refused::Protection(cs & !3)
        } else if ss != frame.ss as u16 {
            Refused::Protection(ss & !3)
        } else if ((ip << 16) as i64 >> 16) as u64 != ip {
            // The guest kernel has no 5-level paging.
            Refused::Protection(0)
        } else {
            frame.ip = ip;
            frame.sp = sp;
            frame.flags = (frame.flags & !RETURNED) | (flags & RETURNED);
            self.remaining = 0;
            Refused::No
        };
    }

    /// Recover before Linux can inspect the PC or select a signal. A private
    /// trap is consumed only on an actual INT3 entry. An interrupt at that
    /// same byte precedes the instruction. Returns false for application INT3.
    pub fn recover(
        &mut self,
        shared: &Shared,
        guest: &impl Guest,
        control: &Cell<Control>,
        frame: &mut Frame,
        entry: Entry,
    ) -> Option<bool> {
        // Ring 3 wrote this page while it ran, and no sibling thread runs
        // during recovery, which makes no call that can sleep.
        let ctl = control.get();
        let back = match entry {
            Entry::Interrupt => 0,
            Entry::Break => 1,
            Entry::Syscall => 2,
        };
        let offset = frame.ip.checked_sub(shared.address(0) + back)?;
        let id = u16::try_from(offset / emit::SIZE as u64).ok()?;
        if id >= shared.used {
            return None;
        }
        let at = u8::try_from((offset as usize % emit::SIZE).checked_sub(emit::ENTRY)?).ok()?;
        let slot = guest.slot(id)?;
        let row = slot.row(at)?;
        self.credits = ctl.credits;
        let end = slot.pc.wrapping_add(u64::from(slot.source_len));
        frame.ip = slot.pc.wrapping_add(u64::from(row.offset));
        self.remaining = row.left;
        self.pending = 0;
        if entry == Entry::Syscall {
            if row.how != emit::SYSCALL || row.at != at {
                return None;
            }
            // Linux backs up two bytes for a restart. The application RCX
            // clobber and seccomp instruction_pointer are the original end.
            self.restart = end.wrapping_sub(2);
            self.restart_left = row.left;
            frame.ip = end;
            frame.cx = end;
            self.remaining = 0;
            return Some(true);
        }
        let trap = entry == Entry::Break;
        match row.how {
            emit::FIRST | emit::SECOND => {
                frame.ip = slot.destinations[usize::from(row.how == emit::SECOND)];
                if trap && slot.stable != 0 {
                    self.pending = id + 1;
                    self.at = row.at;
                    self.pending_reset = shared.resets;
                }
            }
            emit::INDIRECT => frame.ip = ctl.target,
            emit::PAY => frame.cx = ctl.saved,
            emit::STRING | emit::STRING_DONE => self.recover_string(frame, slot, row)?,
            emit::INTERRUPT_RETURN => {
                frame.sp = ctl.saved;
                if trap {
                    self.interrupt_return(frame, ctl.popped);
                }
            }
            emit::BREAKPOINT if trap => {
                self.transfer();
                frame.ip = end;
                return Some(false);
            }
            emit::RANDOM | emit::RDTSC | emit::RDTSCP if trap => {
                if row.how == emit::RANDOM {
                    self.random(frame, slot)?;
                } else {
                    let value = guest.clock();
                    frame.ax = u64::from(value as u32);
                    frame.dx = value >> 32;
                    if row.how == emit::RDTSCP {
                        frame.cx = 0;
                    }
                }
                frame.ip = end;
                self.remaining = row.left.checked_sub(1)?;
            }
            _ if trap => return None,
            1..=16 => *frame.register(row.how - 1)? = ctl.saved,
            emit::ORIGINAL
            | emit::SYSCALL
            | emit::BREAKPOINT
            | emit::RANDOM
            | emit::RDTSC
            | emit::RDTSCP => {}
            _ => return None,
        }
        Some(true)
    }
}

impl State {
    pub fn init(&mut self, ctl: &Cell<Control>, base: u64, period: u32, capacity: u16, seed: u64) {
        self.shared.init(base, capacity);
        self.thread.init(period, seed);
        ctl.set(Control {
            credits: period,
            ..ctl.get()
        });
    }

    pub fn stats(&mut self) -> &Stats {
        self.thread.stats(&self.shared)
    }

    pub fn transfer(&mut self) {
        self.thread.transfer();
    }

    pub fn dispatch(
        &mut self,
        guest: &mut impl Guest,
        ctl: &Cell<Control>,
        frame: &mut Frame,
    ) -> Outcome {
        self.thread.dispatch(&mut self.shared, guest, ctl, frame)
    }

    pub fn recover(
        &mut self,
        guest: &impl Guest,
        ctl: &Cell<Control>,
        frame: &mut Frame,
        entry: Entry,
    ) -> Option<bool> {
        self.thread.recover(&self.shared, guest, ctl, frame, entry)
    }
}

fn count(value: u64, repeat: u8) -> u64 {
    if repeat & emit::ADDRESS32 != 0 {
        u64::from(value as u32)
    } else {
        value
    }
}

#[cfg(test)]
mod tests;
