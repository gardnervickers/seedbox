// SPDX-License-Identifier: GPL-2.0
//! Freestanding ARM64 kernel entry points. Compiled directly by rustc.
//! The ordinary library tests the same policy without these symbols.
//!
//! SAFETY: each exported name has exactly one definition in the guest.
//! The declarations and layout checks are in boundary.h, dynamic.c and boundary.c.
//! Linux lends the stopped task's kernel-private state, not a user pointer.
//! Compiler output and control reads use private copies.
//!
//! The thread state, the frame and the Linux descriptor belong to one task,
//! but the cache, the control page and the pinned pages behind the descriptor
//! belong to the whole `mm_struct`. A sibling thread of the same address space
//! runs whenever this one sleeps, so the shared cache is lent out only for
//! spans with no call that can sleep: `sb_break` takes a pointer and borrows
//! per span, while the entries that run with IRQs masked, or before the cache
//! is published, hold a borrow for their whole call.
#![no_std]
pub mod aarch64;
pub mod block;
pub mod launch;
pub mod policy;
pub mod text;
use core::sync::atomic::{AtomicU32, Ordering};
use policy::{
    arena::{Control, Page},
    cache::{Invalidation, Location, Mapping, Pages, Pinned, Stats},
    mapping::{self, Config, Region},
    probe::{Gate, Map, Probe},
    runtime::{Frame, Guest, Mm, Outcome, Return, Shared, Stopped, ThreadState, OUTPUT},
    Block, WORDS,
};

/// Only Linux constructs this descriptor. The context is opaque. The
/// control pointer is the kernel mapping of the task's pinned first page.
#[repr(C)]
pub struct LinuxGuest {
    context: *mut core::ffi::c_void,
    length: u32,
    slots: u32,
    control: *mut Control,
}

const _: () = {
    assert!(core::mem::size_of::<LinuxGuest>() == 24);
    assert!(core::mem::offset_of!(LinuxGuest, control) == 16);
};

// SAFETY: dynamic.c provides these exact signatures for a stopped task.
// The descriptor and Runtime are disjoint. Linux never accesses Runtime
// through the context. Page loans are tied to the descriptor borrow and
// cannot alias a writable EL0 mapping. The separate control page is
// borrowed only during the masked return below.
// The address-based flush has an additional call-site invariant.
unsafe extern "C" {
    safe fn sb_linux_pinned(io: &LinuxGuest, at: Location) -> Option<&Page>;
    safe fn sb_linux_page(io: &mut LinuxGuest, at: Location, allocate: bool) -> Option<&mut Page>;
    safe fn sb_linux_clear_index(io: &mut LinuxGuest, count: u32);
    fn sb_linux_sync(start: *const u8, len: usize);
    safe fn sb_linux_mapping_info(
        pc: u64,
        start: &mut u64,
        end: &mut u64,
        file_base: &mut u64,
        module_hash: &mut u64,
    ) -> Mapping;
    safe fn sb_linux_observe_block(module_hash: u64, file_offset: u64, flags: u32, count: u32);
    safe fn sb_linux_read(pc: u64, source: &mut [u32; WORDS], count: u32) -> i32;
    safe fn sb_linux_observe() -> Return;
    safe fn sb_boundary_charge();
}

impl Pinned for LinuxGuest {
    fn length(&self) -> u32 {
        self.length
    }
    fn pinned(&self, at: Location) -> Option<&Page> {
        sb_linux_pinned(self, at)
    }
    fn clear_index(&mut self, count: u32) {
        sb_linux_clear_index(self, count)
    }
}

impl Pages for LinuxGuest {
    fn pin(&mut self, at: Location) -> Option<&mut Page> {
        sb_linux_page(self, at, true)
    }
    fn writable(&mut self, at: Location) -> Option<&mut Page> {
        sb_linux_page(self, at, false)
    }
    fn sync(&mut self, at: Location, len: u32) -> Option<()> {
        let page = self.pinned(at)?;
        let bytes = page.get(at.within as usize..)?.get(..len as usize)?;
        // SAFETY: the checked span stays pinned for the synchronous flush.
        unsafe { sb_linux_sync(bytes.as_ptr(), bytes.len()) };
        Some(())
    }
    fn release(&mut self, at: Location, value: u32) -> Option<()> {
        let page = sb_linux_page(self, at, false)?;
        let head = page.get_mut(at.within as usize..)?.first_chunk_mut::<4>()?;
        if !head.as_ptr().cast::<AtomicU32>().is_aligned() {
            return None;
        }
        // SAFETY: the four aligned bytes are exclusively borrowed from a
        // pinned index page. EL0 reads this word with LDAR after return.
        let word = unsafe { AtomicU32::from_ptr(head.as_mut_ptr().cast()) };
        word.store(value, Ordering::Release);
        Some(())
    }
}

impl Stopped for LinuxGuest {
    fn control(&self) -> &Control {
        // SAFETY: setup pins a page-aligned, initialized page until teardown.
        // The owner is stopped in EL1 on the sole guest vCPU for the entire
        // call, and no callback mutates the control page while borrowed.
        unsafe { &*self.control }
    }
    fn clear_epoch(&mut self) {
        // SAFETY: the same pinned mapping is writable. Change only the
        // reservation word, without borrowing the rest of the page.
        unsafe { (*self.control).epoch = 0 }
    }
    fn observe(&self) -> Return {
        sb_linux_observe()
    }
}

impl LinuxGuest {
    fn scratch(&self) -> *mut Block {
        self.control.wrapping_byte_add(OUTPUT).cast()
    }
}

impl Guest for LinuxGuest {
    fn mapping(&mut self, pc: u64) -> Mapping {
        self.mapping_info(pc).0
    }
    fn mapping_range(&mut self, pc: u64) -> (Mapping, u64, u64) {
        let (m, start, end, _) = self.mapping_info(pc);
        (m, start, end)
    }
    fn mapping_info(&mut self, pc: u64) -> (Mapping, u64, u64, text::VmaMeta) {
        let (mut start, mut end, mut file_base, mut module_hash) = (0, 0, 0, 0);
        let m = sb_linux_mapping_info(pc, &mut start, &mut end, &mut file_base, &mut module_hash);
        (
            m,
            start,
            end,
            text::VmaMeta {
                file_base,
                module_hash,
            },
        )
    }
    fn observe_block(&mut self, module_hash: u64, file_offset: u64, flags: u32, count: u32) {
        sb_linux_observe_block(module_hash, file_offset, flags, count);
    }
    fn read(&mut self, pc: u64, source: &mut [u32; WORDS], count: u32) -> i32 {
        sb_linux_read(pc, source, count)
    }
    fn stage(&mut self, block: &Block) {
        let dst = self.scratch();
        let count = (block.count as usize).min(WORDS);
        // SAFETY: OUTPUT is aligned and fits inside the pinned control page.
        // The stopped owner cannot run its compiler during this write, and
        // translate() reads only these input fields and source[..count].
        unsafe {
            core::ptr::addr_of_mut!((*dst).pc).write(block.pc);
            core::ptr::addr_of_mut!((*dst).generation).write(block.generation);
            core::ptr::addr_of_mut!((*dst).count).write(block.count);
            core::ptr::addr_of_mut!((*dst).allowance).write(block.allowance);
            core::ptr::addr_of_mut!((*dst).emitted).write(0);
            core::ptr::addr_of_mut!((*dst).error).write(0);
            core::ptr::addr_of_mut!((*dst).fixed).write(block.fixed);
            core::ptr::copy_nonoverlapping(
                block.source.as_ptr(),
                core::ptr::addr_of_mut!((*dst).source).cast::<u32>(),
                count,
            );
        }
    }
    fn compiled(&self) -> Block {
        // SAFETY: same pinned storage. All bit patterns are valid. Take
        // a private snapshot before checking any untrusted field.
        unsafe { self.scratch().read() }
    }
    fn compile(&mut self, block: &mut Block, address: u64, runtime: u64) -> Option<u32> {
        Some(
            block::translate(block, address, runtime)
                .err()
                .map_or(0, block::Error::code),
        )
    }
    fn charge(&mut self, _: &Frame) {
        sb_boundary_charge()
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn sb_configure(period: u64, size: u64, capacity: u64) -> Config {
    mapping::configure(period, size, capacity).unwrap_or_default()
}

#[unsafe(no_mangle)]
pub extern "C" fn sb_region(config: Config, index: u32) -> Region {
    config.region(index).unwrap_or_default()
}

#[unsafe(no_mangle)]
pub extern "C" fn sb_invalidate(
    mapping: Mapping,
    start: u64,
    end: u64,
    mapping_change: bool,
) -> Invalidation {
    mapping.invalidate(start..end, mapping_change)
}

#[unsafe(no_mangle)]
pub extern "C" fn sb_shared_size() -> usize {
    core::mem::size_of::<Shared>()
}

#[unsafe(no_mangle)]
pub extern "C" fn sb_thread_size() -> usize {
    core::mem::size_of::<ThreadState>()
}

#[unsafe(no_mangle)]
pub extern "C" fn sb_shared_init(
    shared: &mut Shared,
    base: u64,
    config: Config,
    ctr: u64,
    guest: &mut LinuxGuest,
) {
    // SAFETY: setup has pinned the fresh control page before first use and
    // the owner is stopped with exclusive access to the control page.
    let control = unsafe { &mut *guest.control };
    shared.init(base, config, ctr, control);
}

#[unsafe(no_mangle)]
pub extern "C" fn sb_thread_init(thread: &mut ThreadState, config: Config) {
    thread.init(config);
}

/// The returned pointer is private to this thread, so Linux can copy it to
/// userspace across a fault without a sibling thread changing it.
#[unsafe(no_mangle)]
pub extern "C" fn sb_snapshot<'a>(
    thread: &'a mut ThreadState,
    shared: &Shared,
    guest: &LinuxGuest,
    pages: u32,
) -> &'a Stats {
    thread.snapshot(shared, pages, guest.control().resumes)
}

#[unsafe(no_mangle)]
pub extern "C" fn sb_fault(thread: &mut ThreadState, shared: &Shared, address: u64) {
    thread.memory_fault(shared, address);
}

/// Prefix of sb_mm_cache, owned by one mm_struct and shared by all threads
/// in that address space on the sole guest vCPU.
#[repr(C)]
pub struct MmCache<'a> {
    shared: &'a mut Shared,
}

/// Prefix of sb_dynamic, owned exclusively by one task_struct. Linux passes
/// a null pointer until every field is initialized and clears it before
/// teardown. The descriptor is this thread's own copy, so two threads of one
/// address space never lend the same one out.
#[repr(C)]
pub struct Dynamic<'a> {
    thread: &'a mut ThreadState,
    mm: &'a mut MmCache<'a>,
    guest: LinuxGuest,
}

const _: () = {
    assert!(core::mem::size_of::<MmCache>() == 8);
    assert!(core::mem::offset_of!(Dynamic, mm) == 8);
    assert!(core::mem::offset_of!(Dynamic, guest) == 16);
    assert!(core::mem::size_of::<Dynamic>() == 40);
};

#[unsafe(no_mangle)]
pub extern "C" fn sb_boundary_recover(
    dynamic: Option<&mut Dynamic>,
    probe: &mut Probe,
    frame: &mut Frame,
) {
    match dynamic {
        Some(d) => d.thread.interrupt(d.mm.shared, &mut d.guest, frame),
        None => probe.recover(frame),
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn sb_boundary_return(
    dynamic: Option<&mut Dynamic>,
    probe: &mut Probe,
    frame: &mut Frame,
) {
    let Some(d) = dynamic else {
        probe.recover(frame);
        probe.enter(frame);
        return;
    };
    let info = d.guest.observe();
    // SAFETY: IRQs are masked on the sole guest CPU through final return.
    // Every sibling thread in the same mm is in LOGICAL mode while stopped,
    // so no EL0 task can access this pinned, initialized control page during
    // the loan. Recovery and index clearing touch only disjoint cache pages
    // and cannot schedule.
    let control = unsafe { &mut *d.guest.control };
    d.thread
        .resume(d.mm.shared, &mut d.guest, frame, control, info);
}

#[unsafe(no_mangle)]
pub extern "C" fn sb_boundary_syscall(
    dynamic: Option<&mut Dynamic>,
    probe: &mut Probe,
    frame: &mut Frame,
) -> bool {
    match dynamic {
        Some(d) => d.thread.syscall(d.mm.shared, frame, d.guest.control()),
        None => probe.syscall(frame),
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn sb_transfer(thread: &mut ThreadState, guest: &mut LinuxGuest) {
    thread.transfer(guest);
}

/// The process-wide cache behind this pointer, reached through one borrow
/// per span of policy below. Linux can run a sibling thread of the same
/// `mm_struct` between those spans, and it takes its own borrow then.
#[repr(transparent)]
struct SharedCache(*mut Shared);

impl Mm for SharedCache {
    fn with<R>(&mut self, act: impl FnOnce(&mut Shared) -> R) -> R {
        // SAFETY: dynamic.c passes the live, aligned, initialized cache of
        // this task's mm_struct, which outlives the call, and `act` performs
        // no Linux call that can sleep, so no sibling thread runs and no
        // other borrow of the same cache exists for this span.
        act(unsafe { &mut *self.0 })
    }
}

/// A private BRK. Page allocation, reading application text and charging
/// guest progress all sleep here, so the cache arrives as a pointer.
#[unsafe(no_mangle)]
pub extern "C" fn sb_break(
    thread: &mut ThreadState,
    shared: *mut Shared,
    guest: &mut LinuxGuest,
    frame: &mut Frame,
    immediate: u32,
) -> Outcome {
    thread.breakpoint(&mut SharedCache(shared), guest, frame, immediate)
}

// The fixed probe uses the same application-only register prefix and
// a per-task copy of the map. Kernel state, PSTATE and SP are never
// imported from a recovery row.
#[unsafe(no_mangle)]
pub extern "C" fn sb_probe_rows(count: u64, reserved: u64) -> u32 {
    Map::row_count(count, reserved).unwrap_or(0)
}

#[unsafe(no_mangle)]
pub extern "C" fn sb_probe_install(p: &mut Probe, map: &Map) -> bool {
    p.install(map)
}

#[unsafe(no_mangle)]
pub extern "C" fn sb_probe_span(entry: u64) -> u32 {
    Probe::image_span(entry).unwrap_or(0)
}

#[unsafe(no_mangle)]
pub extern "C" fn sb_probe_start(p: &mut Probe, base: u64) {
    p.start(base);
}

#[unsafe(no_mangle)]
pub extern "C" fn sb_probe_break(p: &mut Probe, frame: &mut Frame, immediate: u32) -> Gate {
    p.breakpoint(frame, immediate)
}
