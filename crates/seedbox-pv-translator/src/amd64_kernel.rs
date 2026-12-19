// SPDX-License-Identifier: GPL-2.0
//! Freestanding adapter for the x86-64 Linux PV kernel.
//!
//! SAFETY: amd64.c is the sole caller of these symbols. It provides zero-
//! initialized, aligned ThreadState and Shared objects, the stopped task's
//! pt_regs and a pinned control page. These ranges and the Linux descriptor
//! are disjoint. No user pointer is dereferenced in Rust. The descriptor owns
//! all slot loans.
#![no_std]
pub mod amd64;
pub mod text;

use amd64::emit::Slot;
use amd64::runtime::{Entry, Frame, Guest, Outcome, Shared, Stamp, Stats, ThreadState};
use amd64::Control;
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

#[unsafe(no_mangle)]
pub extern "C" fn sb_dispatch(
    thread: &mut ThreadState,
    shared: &mut Shared,
    io: &mut Linux,
    ctl: &mut Control,
    frame: &mut Frame,
) -> Outcome {
    thread.dispatch(shared, io, ctl, frame)
}

#[unsafe(no_mangle)]
pub extern "C" fn sb_recover(
    thread: &mut ThreadState,
    shared: &Shared,
    io: &Linux,
    ctl: &Control,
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
