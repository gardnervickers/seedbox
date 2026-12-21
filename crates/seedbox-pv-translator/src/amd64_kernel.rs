// SPDX-License-Identifier: GPL-2.0
//! Freestanding adapter for the x86-64 Linux PV kernel.
//!
//! SAFETY: amd64.c is the sole caller of these symbols. It provides zero-
//! initialized, aligned ThreadState and Shared objects, the stopped task's
//! pt_regs and a pinned control page. These ranges and the Linux descriptor
//! are disjoint. No user pointer is dereferenced in Rust. The descriptor owns
//! all slot loans.
//!
//! The thread state, the frame and the descriptor belong to one task, but
//! the cache, the control page and the pinned pages belong to the whole
//! `mm_struct`. A sibling thread of the same address space runs whenever
//! this one sleeps in page allocation, a source read, a mapping lookup or a
//! progress charge, so the cache arrives as a pointer and is borrowed per
//! span of policy, and the control page as a cell no thread borrows at all.
#![no_std]
pub mod amd64;
pub mod text;

use amd64::emit::Slot;
use amd64::runtime::{Entry, Frame, Guest, Mm, Outcome, Shared, Stamp, Stats, ThreadState};
use amd64::Control;
use core::cell::Cell;
use text::{Invalidation, Mapping};

#[repr(C)]
pub struct Linux {
    context: *mut core::ffi::c_void,
}

// SAFETY: these definitions in the kernel use the same C layouts. For
// the sole running task, a resident slot remains pinned through teardown.
// There is no writable user alias. Each writable borrow is exclusive and
// restricted to the lifetime of the descriptor borrow.
unsafe extern "C" {
    safe fn sb_pinned(io: &Linux, id: u16) -> Option<&Slot>;
    safe fn sb_allocate(io: &mut Linux, id: u16) -> Option<&mut Slot>;
    safe fn sb_observe() -> Stamp;
    safe fn sb_linux_mapping_range(pc: u64, start: &mut u64, end: &mut u64) -> Mapping;
    fn sb_read_code(pc: u64, out: *mut u8, n: usize) -> bool;
    safe fn sb_boundary_charge();
    safe fn seedbox_read() -> u64;
}

impl Guest for Linux {
    fn slot(&self, id: u16) -> Option<&Slot> {
        sb_pinned(self, id)
    }
    fn writable(&mut self, id: u16) -> Option<&mut Slot> {
        sb_allocate(self, id)
    }
    fn observe(&self) -> Stamp {
        sb_observe()
    }
    fn mapping(&self, pc: u64) -> Mapping {
        self.mapping_range(pc).0
    }
    fn mapping_range(&self, pc: u64) -> (Mapping, u64, u64) {
        let (mut start, mut end) = (0, 0);
        let m = sb_linux_mapping_range(pc, &mut start, &mut end);
        (m, start, end)
    }
    fn read(&mut self, pc: u64, out: &mut [u8]) -> bool {
        // SAFETY: Linux copies at most the supplied slice length and does
        // not retain this exclusive borrow of the kernel scratch buffer.
        unsafe { sb_read_code(pc, out.as_mut_ptr(), out.len()) }
    }
    fn charge(&mut self) {
        sb_boundary_charge();
    }
    fn clock(&self) -> u64 {
        seedbox_read()
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn sb_invalidate(
    mapping: Mapping,
    start: u64,
    end: u64,
    change: bool,
) -> Invalidation {
    mapping.invalidate(start..end, change)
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
pub extern "C" fn sb_shared_init(shared: &mut Shared, base: u64, capacity: u16) {
    shared.init(base, capacity);
}

#[unsafe(no_mangle)]
pub extern "C" fn sb_thread_init(thread: &mut ThreadState, period: u32, seed: u64) {
    thread.init(period, seed);
}

#[unsafe(no_mangle)]
pub extern "C" fn sb_snapshot(thread: &mut ThreadState, shared: &Shared) -> *const Stats {
    thread.stats(shared)
}

#[unsafe(no_mangle)]
pub extern "C" fn sb_transfer(thread: &mut ThreadState) {
    thread.transfer();
}

/// The process-wide cache behind this pointer, reached through one borrow
/// per span of policy. Linux can run a sibling thread of the same `mm_struct`
/// between those spans, and it takes its own borrow of the same cache then.
#[repr(transparent)]
struct SharedCache(*mut Shared);

impl Mm for SharedCache {
    fn with<R>(&mut self, act: impl FnOnce(&mut Shared) -> R) -> R {
        // SAFETY: amd64.c passes the live, aligned, initialized cache of this
        // task's mm_struct, which outlives the call, and `act` performs no
        // Linux call that can sleep, so no sibling thread runs and no other
        // borrow of the same cache exists for this span.
        act(unsafe { &mut *self.0 })
    }
}

/// Resolve the next userspace operation. Page allocation, reading source
/// bytes and charging guest progress all sleep here.
#[unsafe(no_mangle)]
pub extern "C" fn sb_dispatch(
    thread: &mut ThreadState,
    shared: *mut Shared,
    io: &mut Linux,
    ctl: &Cell<Control>,
    frame: &mut Frame,
) -> Outcome {
    thread.dispatch(&mut SharedCache(shared), io, ctl, frame)
}

#[unsafe(no_mangle)]
pub extern "C" fn sb_recover(
    thread: &mut ThreadState,
    shared: &Shared,
    io: &Linux,
    ctl: &Cell<Control>,
    frame: &mut Frame,
    kind: u32,
) -> i32 {
    let entry = match kind {
        0 => Entry::Interrupt,
        1 => Entry::Break,
        2 => Entry::Syscall,
        _ => return -1,
    };
    thread.recover(shared, io, ctl, frame, entry).map_or(-1, i32::from)
}
