// SPDX-License-Identifier: GPL-2.0
//! State transitions at the ARM64 Linux boundary. No Linux structure,
//! address of a kernel object or user-space reference survives a call.
use super::{
    arena::{self, Control, Registers, Restored, PAGE},
    cache::{self, Cache, Fetch, Location, Mapping, Pages, Pinned, Stats},
    mapping::Config,
    Block, Task, COMPILER, SYSCALL, WORDS,
};

use crate::text::{VmaCache, VmaMeta};

const RUNTIME: u64 = crate::launch::RUNTIME as u64;
/// Byte offset of the compiler scratch block within the pinned control page.
pub const OUTPUT: usize = 1024;
const _: () = {
    assert!(core::mem::size_of::<Control>() <= OUTPUT);
    assert!(OUTPUT.is_multiple_of(core::mem::align_of::<Block>()));
    assert!(OUTPUT + core::mem::size_of::<Block>() <= PAGE);
};

/// Mirrors user_pt_regs, the application-only prefix of Linux pt_regs.
#[repr(C)]
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub struct Frame {
    pub regs: Registers,
    pub sp: u64,
    pub pc: u64,
    pub pstate: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct Return {
    pub switches: u64,
    pub generation: u64,
    pub epoch: u64,
    pub text_generation: u64,
}

/// Operations available with IRQs masked. Recovery takes a snapshot.
/// No allocation, publication or scheduling.
pub trait Stopped: Pinned {
    fn observe(&self) -> Return;
    fn control(&self) -> &Control;
    fn clear_epoch(&mut self);
}

/// Private traps may allocate, read executable memory and charge time.
pub trait Guest: Stopped + Pages {
    fn mapping(&mut self, pc: u64) -> Mapping;
    fn mapping_range(&mut self, pc: u64) -> (Mapping, u64, u64) {
        (self.mapping(pc), 0, 0)
    }
    fn mapping_info(&mut self, pc: u64) -> (Mapping, u64, u64, VmaMeta) {
        let (m, start, end) = self.mapping_range(pc);
        (m, start, end, VmaMeta::default())
    }
    /// Strictly observational notification of a newly published block.
    /// Must not change guest-visible state, clocks, or scheduling.
    fn observe_block(&mut self, _module_hash: u64, _file_offset: u64, _flags: u32, _count: u32) {}
    fn read(&mut self, pc: u64, source: &mut [u32; WORDS], count: u32) -> i32;
    fn stage(&mut self, block: &Block);
    fn compiled(&self) -> Block;
    /// Optional in-kernel compilation fast path. Returning `Some(error)`
    /// avoids the EL0 compiler round-trip while publishing the exact same block.
    fn compile(&mut self, _block: &mut Block, _address: u64, _runtime: u64) -> Option<u32> {
        None
    }
    fn charge(&mut self, frame: &Frame);
}

/// Linux translates fault dispositions to signals or a terminal diagnostic.
/// Every terminal reason names its own cause: a run that ends in one is
/// diagnosed from the kernel log alone.
#[repr(u32)]
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub enum Reason {
    #[default]
    Handled,
    Application,
    Unaligned,
    Unmapped,
    Denied,
    Truncated,
    InvalidFetch,
    Unsupported,
    InvalidBlock,
    CompilerFault,
    /// Handled, but the published block contains an undefined encoding.
    UndefinedWord,
    InvalidWindow,
    OutOfRange,
    Overflow,
    Unpredictable,
    SystemRegister,
    UnmodelledAtomic,
    UnmodelledMemory,
}

impl Reason {
    /// Name the compiler's refusal. The status arrives in a register the
    /// EL0 compiler owns, so an unexpected code stays a fatal refusal.
    fn compiled(code: u32) -> Self {
        use crate::aarch64::Family::*;
        use crate::block::Error;
        match code {
            c if c == Error::InvalidWindow.code() => Self::InvalidWindow,
            c if c == Error::OutOfRange.code() => Self::OutOfRange,
            c if c == Error::Overflow.code() => Self::Overflow,
            c if c == Error::Unsupported(Unpredictable).code() => Self::Unpredictable,
            c if c == Error::Unsupported(System).code() => Self::SystemRegister,
            c if c == Error::Unsupported(Atomic).code() => Self::UnmodelledAtomic,
            c if c == Error::Unsupported(Memory).code() => Self::UnmodelledMemory,
            _ => Self::Unsupported,
        }
    }
}

#[repr(C)]
#[derive(Default, Debug, PartialEq, Eq)]
pub struct Outcome {
    pub pc: u64,
    pub word: u32,
    pub reason: Reason,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Trap {
    Miss,
    Publish,
    Pay,
    /// A learned return at this arena offset, filling the second probe slot
    /// when set. The patch itself waits until the frame is recovered.
    Linked(u32, bool),
}

/// Process-wide (`mm_struct`) translation cache and text-revocation state,
/// shared by all threads in the same address space on the sole guest vCPU.
#[repr(C)]
#[derive(Default)]
pub struct Shared {
    // File writes can invalidate fixed links across address spaces.
    // Sample both kinds of revocation on the last return to userspace.
    text_generation: u64,
    vma: VmaCache,
    pub cache: Cache,
}

/// Per-thread translator execution state (`task_struct`).
/// Always valid in zeroed kernel storage. No pointers persist across calls.
#[repr(C)]
#[derive(Default)]
pub struct ThreadState {
    pub task: Task,
    // W18 owns the credit during translated execution. Linux and the
    // compiler leave its recovered value in private task storage.
    credits: u32,
    period: u32,
    mode: u32,
    // Linux copies the statistics out of this private storage. That copy can
    // fault and schedule, so the reported numbers never stay in the shared
    // cache where a sibling thread would change them mid-copy.
    stats: Stats,
    saved: Frame,
    scratch: Block,
    obs_start: u64,
    obs_meta: VmaMeta,
    obs_flags: u32,
}

/// Access to the process-wide state. Every thread of the same `mm_struct`
/// reaches the very same object, and Linux runs a sibling thread whenever
/// this one sleeps, so a borrow may never span a call that can sleep:
/// allocation, a user read, a mapping lookup or a progress charge. Each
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

/// Single-thread convenience pairing for host unit tests.
#[derive(Default)]
pub struct Runtime {
    pub thread: ThreadState,
    pub shared: Shared,
}

const LOGICAL: u32 = 0;
const DISPATCH: u32 = 1;
const COMPILING: u32 = 2;
const _: () = {
    assert!(core::mem::align_of::<Shared>() <= 8);
    assert!(core::mem::align_of::<ThreadState>() <= 8);
    assert!(core::mem::size_of::<Frame>() == 272);
    assert!(core::mem::offset_of!(Frame, pc) == 256);
    assert!(core::mem::size_of::<Return>() == 32);
    assert!(core::mem::size_of::<Outcome>() == 16);
};

// Copy the anchor and credit separately from the dispatch target. The
// compiler barrier prevents merging adjacent slots into a SIMD transfer
// while the application's vectors are live. No hardware fence is needed.
fn copy_borrowed(dst: &mut Registers, src: &Registers) {
    dst[16] = src[16];
    dst[18] = src[18];
    core::sync::atomic::compiler_fence(core::sync::atomic::Ordering::SeqCst);
    dst[17] = src[17];
}

impl Shared {
    pub fn init(&mut self, base: u64, config: Config, ctr: u64, control: &mut Control) {
        self.cache.init(base, config.length, config.capacity);
        // Require explicit instruction-cache publication even on a CPU
        // that advertises automatic instruction coherence (CTR_EL0.DIC).
        control.ctr = ctr & !(1 << 29);
    }

    /// Executable mapping facts already proved for this text generation.
    /// Asking Linux for a fresh one takes the mapping lock and can sleep,
    /// so the caller does that between borrows and reports the answer back.
    fn cached_mapping(&self, info: Return, pc: u64) -> Option<(Mapping, u64, VmaMeta)> {
        self.vma
            .lookup_with_meta(pc, info.generation, info.text_generation)
    }

    fn cache_mapping(&mut self, start: u64, end: u64, generation: u64, m: Mapping, meta: VmaMeta) {
        self.vma.insert_with_meta(start, end, generation, m, meta);
    }
}

impl ThreadState {
    pub fn init(&mut self, config: Config) {
        self.period = config.period;
        self.credits = config.period;
    }

    pub fn snapshot(&mut self, shared: &Shared, pages: u32, resumes: u64) -> &Stats {
        self.stats = shared
            .cache
            .snapshot(pages, self.period, self.credits, resumes);
        &self.stats
    }

    /// Final IRQ-masked return. A completed syscall has no pending fetch
    /// or reservation. If Linux did not restart it or revoke the mapping,
    /// its fixed successor can use the normal linked entry with X17 live.
    pub fn resume(
        &mut self,
        shared: &mut Shared,
        pages: &mut impl Pinned,
        frame: &mut Frame,
        control: &mut Control,
        info: Return,
    ) {
        let restart = self.task.restart;
        if restart != 0 && restart != frame.pc && info.text_generation == shared.text_generation {
            if let Some(debit) = shared.cache.continuation(pages, frame.pc) {
                self.task.restart = 0;
                self.task.switches = info.switches;
                control.epoch = 0;
                control.generation = info.generation;
                control.regs[16] = frame.regs[16];
                control.regs[18] = frame.regs[18];
                self.enter(shared, frame, debit);
                return;
            }
        }
        self.recover_and_resume(shared, pages, frame, control, info);
    }

    #[inline(never)]
    fn recover_and_resume(
        &mut self,
        shared: &mut Shared,
        pages: &mut impl Pinned,
        frame: &mut Frame,
        control: &mut Control,
        info: Return,
    ) {
        if self.interrupted(frame) && self.recover(shared, pages, frame, control).clear_epoch != 0 {
            control.epoch = 0;
        }
        self.resume_logical(shared, pages, frame, control, info);
    }

    // The input frame now belongs to the application.
    pub(super) fn resume_logical(
        &mut self,
        shared: &mut Shared,
        pages: &mut impl Pinned,
        frame: &mut Frame,
        control: &mut Control,
        info: Return,
    ) {
        let entry = self.task.resume(
            frame.pc,
            control.epoch,
            info.epoch,
            info.switches,
            info.generation,
            shared.text_generation != info.text_generation,
            &mut shared.cache.has_fixed,
        );
        shared.text_generation = info.text_generation;
        if entry.reset != 0 {
            shared.cache.reset(pages);
        }
        let base = shared.cache.base;
        control.generation = info.generation;
        control.epoch = entry.epoch;
        if entry.offset == COMPILER {
            self.saved = *frame;
            self.mode = COMPILING;
            frame.regs[0] = base + OUTPUT as u64;
            frame.regs[1] = base + u64::from(shared.cache.destination() + super::CODE);
            frame.regs[2] = base + RUNTIME;
            frame.sp = base + RUNTIME;
            frame.pc = base + u64::from(COMPILER);
        } else {
            control.pc = frame.pc;
            control.remaining = self.task.remaining;
            copy_borrowed(&mut control.regs, &frame.regs);
            frame.regs[17] = frame.pc;
            self.enter(shared, frame, entry.offset);
        }
    }

    fn enter(&mut self, shared: &Shared, frame: &mut Frame, offset: u32) {
        let base = shared.cache.base;
        frame.regs[16] = base;
        frame.regs[18] = self.credits.into();
        self.mode = DISPATCH;
        frame.pc = base + u64::from(offset);
    }

    // Don't copy control data at ordinary syscall exits or after the
    // compiler. A compiler interruption restores its entire input frame.
    pub(super) fn interrupted(&mut self, frame: &mut Frame) -> bool {
        if self.mode == COMPILING {
            *frame = self.saved;
            self.mode = LOGICAL;
        }
        self.mode == DISPATCH
    }

    pub fn recover(
        &mut self,
        shared: &Shared,
        pages: &impl Pinned,
        frame: &mut Frame,
        c: &Control,
    ) -> Restored {
        let off = frame.pc.wrapping_sub(shared.cache.base);
        let r = if shared.cache.contains(off) {
            Location::new(off as u32, pages.length())
                .and_then(|at| pages.pinned(at))
                .map(|p| arena::restore(Some(p), off as u32 % PAGE as u32, c, &mut frame.regs))
        } else if (RUNTIME..u64::from(COMPILER)).contains(&off) {
            Some(arena::restore(
                None,
                (off - RUNTIME) as u32,
                c,
                &mut frame.regs,
            ))
        } else {
            None
        }
        .unwrap_or_default();
        frame.pc = r.pc;
        // An absent recovery row or a bad saved W18 must never let the
        // next debit wrap from zero. Require payment at the next entry.
        self.credits = if (1..=self.period).contains(&r.credits) {
            r.credits
        } else {
            1
        };
        self.task.remaining = u32::from(r.remaining);
        self.mode = LOGICAL;
        r
    }

    pub fn syscall(&mut self, shared: &Shared, frame: &mut Frame, control: &Control) -> bool {
        let credits = frame.regs[18] as u32;
        if self.mode != DISPATCH
            || frame.pc != shared.cache.base + RUNTIME + SYSCALL + 4
            || !(1..=self.period).contains(&credits)
        {
            return false;
        }
        self.credits = credits;
        frame.pc = frame.regs[17];
        copy_borrowed(&mut frame.regs, &control.regs);
        self.mode = LOGICAL;
        self.task.remaining = 0;
        self.task.restart = frame.pc.wrapping_sub(4);
        true
    }

    pub fn transfer(&mut self, guest: &mut impl Stopped) {
        guest.clear_epoch();
        self.task.transfer();
    }

    // A first touch of a translator page is private, just like a miss.
    // Use the fault address, not the translated PC. A fault on application
    // data must still break the reservation. Signal delivery clears it too.
    pub fn memory_fault(&mut self, shared: &Shared, address: u64) {
        if self.mode != LOGICAL && shared.cache.private_address(address) {
            self.task.private_return = 1;
        }
    }

    pub fn interrupt(&mut self, shared: &Shared, guest: &mut impl Stopped, frame: &mut Frame) {
        if self.interrupted(frame)
            && self
                .recover(shared, guest, frame, guest.control())
                .clear_epoch
                != 0
        {
            guest.clear_epoch();
        }
    }

    /// Capture the compiler status before restoring its application frame.
    /// A real application BRK stays on Linux's normal exception path.
    pub fn breakpoint(
        &mut self,
        shared: &mut impl Mm,
        guest: &mut impl Guest,
        frame: &mut Frame,
        immediate: u32,
    ) -> Outcome {
        let Some(trap) = shared.with(|s| self.trap(s, guest, frame, immediate)) else {
            if self.mode == COMPILING {
                // A private compiler panic must never turn into SIGTRAP at
                // the application's saved PC.
                shared.with(|s| self.interrupt(s, guest, frame));
                return Outcome {
                    pc: frame.pc,
                    word: immediate,
                    reason: Reason::CompilerFault,
                };
            }
            return Outcome {
                reason: Reason::Application,
                ..Outcome::default()
            };
        };
        let error = frame.regs[0] as u32;
        // X17 holds the dispatcher's return target until recovery restores
        // the application's own value.
        let returning = frame.regs[17];
        shared.with(|s| self.interrupt(s, guest, frame));
        let pc = frame.pc;
        match trap {
            Trap::Miss => return self.miss(shared, guest, pc),
            Trap::Publish => {
                let block = guest.compiled();
                return self.publish(shared, guest, pc, error, &block);
            }
            Trap::Pay => {
                // A charge accounts for guest progress and can yield the CPU
                // to a sibling thread, so nothing is borrowed across it.
                guest.charge(frame);
                shared.with(|s| {
                    self.paid(s);
                    let _ = s.cache.refresh_target(guest, pc);
                });
            }
            // Patch the inline probe only now that this thread no longer
            // depends on the shared control page.
            Trap::Linked(off, second) => {
                shared.with(|s| {
                    let _ = s.cache.learn(guest, off, returning, second);
                });
            }
        }
        Outcome::default()
    }

    fn miss(&mut self, shared: &mut impl Mm, guest: &mut impl Guest, pc: u64) -> Outcome {
        let before = guest.observe();
        let (mapping, vma_start, vma_meta) = match shared.with(|s| s.cached_mapping(before, pc)) {
            Some(hit) => hit,
            None => {
                // Linux walks its own structures under the mapping lock.
                let (m, start, end, meta) = guest.mapping_info(pc);
                let stable = guest.observe().text_generation == before.text_generation;
                shared.with(|s| {
                    if stable {
                        s.cache_mapping(start, end, before.text_generation, m, meta);
                    }
                });
                (m, start, meta)
            }
        };
        let obs_flags = u32::from(mapping.exec_file)
            | (u32::from(mapping.vdso) << 1)
            | (u32::from(mapping.boot_file) << 2);
        self.obs_start = vma_start;
        self.obs_meta = vma_meta;
        self.obs_flags = obs_flags;
        let mut fetch = shared.with(|s| {
            s.cache
                .fetch(&mut self.task, &mut self.scratch, pc, mapping)
        });
        if fetch == Fetch::Read {
            // Reading application text can fault and schedule.
            let copied = guest.read(pc, &mut self.scratch.source, self.scratch.count);
            let now = guest.observe();
            fetch = shared.with(|s| {
                s.cache.fetched(
                    guest,
                    &mut self.task,
                    &self.scratch,
                    copied,
                    now.generation,
                    now.switches,
                )
            });
        }
        let reason = match fetch {
            Fetch::Compile => {
                let (base, destination) = shared.with(|s| (s.cache.base, s.cache.destination()));
                if let Some(error) = guest.compile(
                    &mut self.scratch,
                    base + u64::from(destination + super::CODE),
                    base + RUNTIME,
                ) {
                    self.task.compile = 0;
                    return Self::publish_block(
                        shared,
                        &mut self.task,
                        guest,
                        pc,
                        error,
                        &self.scratch,
                        vma_start,
                        vma_meta,
                        obs_flags,
                    );
                }
                guest.stage(&self.scratch);
                return Outcome::default();
            }
            Fetch::Hit | Fetch::Retry => return Outcome::default(),
            Fetch::Unaligned => Reason::Unaligned,
            Fetch::Unmapped => Reason::Unmapped,
            Fetch::Denied => Reason::Denied,
            Fetch::Truncated => Reason::Truncated,
            Fetch::Read | Fetch::Invalid => Reason::InvalidFetch,
        };
        Outcome {
            pc,
            word: fetch as u32,
            reason,
        }
    }

    /// Classify a private trap. This runs with the thread still in dispatch
    /// mode, its live registers in the shared control page, so it only reads
    /// resident storage and mutates nothing.
    pub(super) fn trap(
        &mut self,
        shared: &Shared,
        pages: &impl Pinned,
        frame: &Frame,
        immediate: u32,
    ) -> Option<Trap> {
        let off = frame.pc.wrapping_sub(shared.cache.base);
        let ip = off.wrapping_sub(RUNTIME);
        let second = immediate == super::RETURN_TRAP2;
        let trap = match (self.mode, ip, immediate) {
            (COMPILING, super::PUBLISH_GATE, super::PUBLISH_IMM) => Trap::Publish,
            (DISPATCH, super::MISS_GATE, super::MISS_IMM) => Trap::Miss,
            (DISPATCH, super::PAY_GATE, super::PAY_IMM) => Trap::Pay,
            (DISPATCH, _, super::UNPAID_IMM)
                if frame.regs[18] == 0 && shared.cache.contains(off) =>
            {
                Trap::Pay
            }
            (DISPATCH, _, super::RETURN_TRAP | super::RETURN_TRAP2)
                if shared.cache.contains(off)
                    && Cache::probe_site(pages, off as u32, second).is_some() =>
            {
                Trap::Linked(off as u32, second)
            }
            _ => return None,
        };
        self.task.private_return = 1;
        Some(trap)
    }

    pub(super) fn paid(&mut self, shared: &mut Shared) {
        self.task.remaining = WORDS as u32;
        shared.cache.stats.charges += 1;
        self.credits = self.period;
    }

    #[allow(clippy::too_many_arguments)]
    fn publish_block(
        shared: &mut impl Mm,
        task: &mut Task,
        guest: &mut impl Guest,
        pc: u64,
        error: u32,
        b: &Block,
        obs_start: u64,
        obs_meta: VmaMeta,
        obs_flags: u32,
    ) -> Outcome {
        let now = guest.observe();
        let stale = |task: &Task, info: Return| {
            task.switches != info.switches || task.fetched_generation != info.generation
        };
        if stale(task, now) {
            shared.with(|s| s.cache.stats.abandoned += 1);
            return Outcome::default();
        }
        if error != 0 {
            return Outcome {
                pc: pc.wrapping_add(4 * u64::from(b.count.min(WORDS as u32))),
                word: b.error,
                reason: Reason::compiled(error),
            };
        }
        let invalid = Outcome {
            pc,
            word: b.count,
            reason: Reason::InvalidBlock,
        };
        // Pin the arena and index pages before mutating any shared cache
        // field; shmem allocation may sleep and schedule a sibling thread.
        let pages = shared.with(|s| s.cache.publication_pages(pc));
        if cache::pin_pages(guest, &pages).is_none() {
            return invalid;
        }
        let after = guest.observe();
        if stale(task, after) {
            shared.with(|s| s.cache.stats.abandoned += 1);
            return Outcome::default();
        }
        // Nothing below allocates, so the publication cannot be interrupted.
        if shared
            .with(|s| s.cache.publish(guest, task, pc, b))
            .is_none()
        {
            return invalid;
        }
        let file_offset = pc.wrapping_sub(obs_start).wrapping_add(obs_meta.file_base);
        guest.observe_block(obs_meta.module_hash, file_offset, obs_flags, b.count);
        // A decoder that classified a live instruction as undefined would
        // look like an application bug, so count every undefined word and
        // report the first one in this block for a rate-limited warning.
        if b.undefined != 0 {
            let words = u64::from(b.undefined.min(WORDS as u32));
            shared.with(|s| s.cache.stats.undefined += words);
            let at = (b.undefined_at as usize).min(WORDS - 1);
            return Outcome {
                pc: pc.wrapping_add(4 * at as u64),
                word: b.source.get(at).copied().unwrap_or_default(),
                reason: Reason::UndefinedWord,
            };
        }
        Outcome::default()
    }

    pub(super) fn publish(
        &mut self,
        shared: &mut impl Mm,
        guest: &mut impl Guest,
        pc: u64,
        error: u32,
        b: &Block,
    ) -> Outcome {
        Self::publish_block(
            shared,
            &mut self.task,
            guest,
            pc,
            error,
            b,
            self.obs_start,
            self.obs_meta,
            self.obs_flags,
        )
    }
}

impl Runtime {
    pub fn init(&mut self, base: u64, config: Config, ctr: u64, control: &mut Control) {
        self.shared.init(base, config, ctr, control);
        self.thread.init(config);
    }

    pub fn snapshot(&mut self, pages: u32, resumes: u64) -> &Stats {
        self.thread.snapshot(&self.shared, pages, resumes)
    }

    pub fn resume(
        &mut self,
        pages: &mut impl Pinned,
        frame: &mut Frame,
        control: &mut Control,
        info: Return,
    ) {
        self.thread
            .resume(&mut self.shared, pages, frame, control, info);
    }

    #[cfg(test)]
    pub(super) fn resume_logical(
        &mut self,
        pages: &mut impl Pinned,
        frame: &mut Frame,
        control: &mut Control,
        info: Return,
    ) {
        self.thread
            .resume_logical(&mut self.shared, pages, frame, control, info);
    }

    #[cfg(test)]
    pub(super) fn interrupted(&mut self, frame: &mut Frame) -> bool {
        self.thread.interrupted(frame)
    }

    pub fn recover(&mut self, pages: &impl Pinned, frame: &mut Frame, c: &Control) -> Restored {
        self.thread.recover(&self.shared, pages, frame, c)
    }

    pub fn syscall(&mut self, frame: &mut Frame, control: &Control) -> bool {
        self.thread.syscall(&self.shared, frame, control)
    }

    pub fn transfer(&mut self, guest: &mut impl Stopped) {
        self.thread.transfer(guest);
    }

    pub fn memory_fault(&mut self, address: u64) {
        self.thread.memory_fault(&self.shared, address);
    }

    pub fn interrupt(&mut self, guest: &mut impl Stopped, frame: &mut Frame) {
        self.thread.interrupt(&self.shared, guest, frame);
    }

    pub fn breakpoint(
        &mut self,
        guest: &mut impl Guest,
        frame: &mut Frame,
        immediate: u32,
    ) -> Outcome {
        self.thread
            .breakpoint(&mut self.shared, guest, frame, immediate)
    }

    #[cfg(test)]
    pub(super) fn trap(
        &mut self,
        pages: &impl Pinned,
        frame: &Frame,
        immediate: u32,
    ) -> Option<Trap> {
        self.thread.trap(&self.shared, pages, frame, immediate)
    }

    #[cfg(test)]
    pub(super) fn paid(&mut self) {
        self.thread.paid(&mut self.shared);
    }

    #[cfg(test)]
    pub(super) fn publish(
        &mut self,
        guest: &mut impl Guest,
        pc: u64,
        error: u32,
        b: &Block,
    ) -> Outcome {
        self.thread.publish(&mut self.shared, guest, pc, error, b)
    }
}
