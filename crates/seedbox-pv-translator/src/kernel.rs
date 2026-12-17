// SPDX-License-Identifier: GPL-2.0
//! Freestanding ARM64 kernel entry points. Compiled directly by rustc.
//! The ordinary library tests the same policy without these symbols.
//!
//! SAFETY: each exported name has exactly one definition in the guest.
//! The declarations and layout checks are in dynamic.c and boundary.c.
//! Linux lends the stopped task's kernel-private state, not a user pointer.
//! Mutable control data and compiler output are copied before use.
#![no_std]
pub mod policy;
use policy::{
    arena::{Control, Page, Restored},
    cache::{Fetch, Mapping, Pages, Stats},
    runtime::{self, Activation, Config, Failure, Frame, Return, Runtime, Trap},
    Block,
};

/// Linux owns all page lifetimes. A lookup may pin a new shmem page,
/// recovery can only borrow an existing one. A page borrow is bounded
/// by the borrow of this table, including across calls into Linux.
#[repr(C)]
pub struct LinuxPages {
    acquire: extern "C" fn(&mut Self, u32) -> &mut Page,
    pinned: extern "C" fn(&Self, u32) -> Option<&Page>,
    clear_index: extern "C" fn(&mut Self),
    sync: extern "C" fn(&mut Self, u32, u32),
    release: extern "C" fn(&mut Self, u32, u32),
}

impl Pages for LinuxPages {
    fn page(&mut self, off: u32) -> &mut Page {
        (self.acquire)(self, off)
    }
    fn pinned(&self, off: u32) -> Option<&Page> {
        (self.pinned)(self, off)
    }
    fn clear_index(&mut self) {
        (self.clear_index)(self)
    }
    fn sync(&mut self, off: u32, len: u32) {
        (self.sync)(self, off, len)
    }
    fn release(&mut self, off: u32, value: u32) {
        (self.release)(self, off, value)
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn sb_configure(period: u64, size: u64, capacity: u64) -> Config {
    runtime::configure(period, size, capacity).unwrap_or_default()
}

#[unsafe(no_mangle)]
pub extern "C" fn sb_runtime_size() -> usize {
    core::mem::size_of::<Runtime>()
}

#[unsafe(no_mangle)]
pub extern "C" fn sb_init(state: &mut Runtime, base: u64, config: Config, period: u32) {
    state.init(base, config, period);
}

#[unsafe(no_mangle)]
pub extern "C" fn sb_snapshot(
    state: &mut Runtime,
    pages: u32,
    period: u32,
    credits: u32,
    resumes: u64,
) -> &Stats {
    state.cache.snapshot(pages, period, credits, resumes)
}

#[unsafe(no_mangle)]
pub extern "C" fn sb_fetch(
    state: &mut Runtime,
    block: &mut Block,
    pc: u64,
    mapping: Mapping,
) -> Fetch {
    state.cache.fetch(&mut state.task, block, pc, mapping)
}

#[unsafe(no_mangle)]
pub extern "C" fn sb_fetched(
    state: &mut Runtime,
    pages: &mut LinuxPages,
    block: &Block,
    copied: i32,
    generation: u64,
    switches: u64,
) -> Fetch {
    state
        .cache
        .fetched(pages, &mut state.task, block, copied, generation, switches)
}

#[unsafe(no_mangle)]
pub extern "C" fn sb_publish(
    state: &mut Runtime,
    pages: &mut LinuxPages,
    pc: u64,
    error: u32,
    block: &Block,
    generation: u64,
    switches: u64,
) -> Failure {
    state.publish(pages, pc, error, block, generation, switches)
}

#[unsafe(no_mangle)]
pub extern "C" fn sb_interrupted(state: &mut Runtime, frame: &mut Frame) -> bool {
    state.interrupted(frame)
}

#[unsafe(no_mangle)]
pub extern "C" fn sb_restore(
    state: &mut Runtime,
    pages: &LinuxPages,
    frame: &mut Frame,
    saved: Control,
) -> Restored {
    state.recover(pages, frame, &saved)
}

#[unsafe(no_mangle)]
pub extern "C" fn sb_resume(
    state: &mut Runtime,
    pages: &mut LinuxPages,
    frame: &mut Frame,
    info: Return,
) -> Activation {
    state.resume(pages, frame, info)
}

#[unsafe(no_mangle)]
pub extern "C" fn sb_syscall(
    state: &mut Runtime,
    frame: &mut Frame,
    x16: u64,
    x17: u64,
    x18: u64,
) -> u32 {
    state.syscall(frame, x16, x17, x18).unwrap_or_default()
}

#[unsafe(no_mangle)]
pub extern "C" fn sb_transfer(state: &mut Runtime) {
    state.task.transfer();
}

#[unsafe(no_mangle)]
pub extern "C" fn sb_trap(state: &mut Runtime, frame: &Frame, immediate: u32) -> Trap {
    state.trap(frame, immediate)
}

#[unsafe(no_mangle)]
pub extern "C" fn sb_paid(state: &mut Runtime) -> u32 {
    state.paid()
}

// SAFETY: unique kernel symbol. Linux copies the probe map into private
// initialized storage before borrowing it. Every bit pattern is valid.
#[unsafe(no_mangle)]
pub extern "C" fn sb_valid_map(map: &policy::probe::Map) -> bool {
    map.valid()
}

// SAFETY: same kernel-private map as sb_valid_map, immutable after arming.
#[unsafe(no_mangle)]
pub extern "C" fn sb_dispatch_offset(map: &policy::probe::Map, pc: u64) -> i32 {
    map.dispatch(pc).map_or(-1, |offset| offset as i32)
}

// SAFETY: same immutable task map. The remaining arguments are scalar.
#[unsafe(no_mangle)]
pub extern "C" fn sb_probe_recover(
    map: &policy::probe::Map,
    base: u64,
    pc: u64,
    logical: u64,
    next: u64,
) -> policy::probe::Recovered {
    map.recover(base, pc, logical, next)
}
