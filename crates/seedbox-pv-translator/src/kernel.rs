// SPDX-License-Identifier: GPL-2.0
//! Freestanding ARM64 kernel entry points. Compiled directly by rustc.
//! The ordinary library tests the same policy without these symbols.
//!
//! SAFETY: each exported name has exactly one definition in the guest.
//! The declarations and layout checks are in dynamic.c and boundary.c.
//! Linux lends the stopped task's kernel-private state, not a user pointer.
//! Mutable control data and compiler output are copied before use.
#![no_std]
pub mod launch;
pub mod policy;
use policy::{
    arena::{Control, Page},
    cache::{Invalidation, Location, Mapping, Pages, Stats},
    mapping::{self, Config, Region},
    probe::{Gate, Map, Probe},
    runtime::{Frame, Guest, Observation, Outcome, Return, Runtime},
    Block, WORDS,
};

/// Linux owns all page lifetimes. A lookup may pin a new shmem page,
/// recovery can only borrow an existing one. A page borrow is bounded
/// by the borrow of this table, including across calls into Linux.
#[repr(C)]
pub struct LinuxGuest {
    length: u32,
    slots: u32,
    acquire: extern "C" fn(&mut Self, Location) -> &mut Page,
    pinned: extern "C" fn(&Self, Location) -> Option<&Page>,
    clear_index: extern "C" fn(&mut Self, u32),
    sync: extern "C" fn(&mut Self, Location, u32),
    release: extern "C" fn(&mut Self, Location, u32),
    control: extern "C" fn(&Self) -> Control,
    clear_epoch: extern "C" fn(&mut Self),
    mapping: extern "C" fn(u64) -> Mapping,
    read: extern "C" fn(u64, &mut [u32; WORDS], u32) -> i32,
    observe: extern "C" fn() -> Observation,
    stage: extern "C" fn(&mut Self, &Block),
    compiled: extern "C" fn(&Self) -> Block,
    charge: extern "C" fn(&mut Frame),
}

const _: () = assert!(core::mem::size_of::<LinuxGuest>() == 14 * 8);

impl Pages for LinuxGuest {
    fn length(&self) -> u32 {
        self.length
    }
    fn page(&mut self, at: Location) -> &mut Page {
        (self.acquire)(self, at)
    }
    fn pinned(&self, at: Location) -> Option<&Page> {
        (self.pinned)(self, at)
    }
    fn clear_index(&mut self, count: u32) {
        (self.clear_index)(self, count)
    }
    fn sync(&mut self, at: Location, len: u32) {
        (self.sync)(self, at, len)
    }
    fn release(&mut self, at: Location, value: u32) {
        (self.release)(self, at, value)
    }
}

impl Guest for LinuxGuest {
    fn control(&self) -> Control {
        (self.control)(self)
    }
    fn clear_epoch(&mut self) {
        (self.clear_epoch)(self)
    }
    fn mapping(&self, pc: u64) -> Mapping {
        (self.mapping)(pc)
    }
    fn read(&mut self, pc: u64, source: &mut [u32; WORDS], count: u32) -> i32 {
        (self.read)(pc, source, count)
    }
    fn observe(&self) -> Observation {
        (self.observe)()
    }
    fn stage(&mut self, block: &Block) {
        (self.stage)(self, block)
    }
    fn compiled(&self) -> Block {
        (self.compiled)(self)
    }
    fn charge(&mut self, frame: &mut Frame) {
        (self.charge)(frame)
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
pub extern "C" fn sb_runtime_size() -> usize {
    core::mem::size_of::<Runtime>()
}

#[unsafe(no_mangle)]
pub extern "C" fn sb_init(
    state: &mut Runtime,
    base: u64,
    config: Config,
    ctr: u64,
    control: &mut Control,
) {
    state.init(base, config, ctr, control)
}

#[unsafe(no_mangle)]
pub extern "C" fn sb_snapshot(state: &mut Runtime, pages: u32, resumes: u64) -> &Stats {
    state.snapshot(pages, resumes)
}

#[unsafe(no_mangle)]
pub extern "C" fn sb_interrupt(state: &mut Runtime, guest: &mut LinuxGuest, frame: &mut Frame) {
    state.interrupt(guest, frame)
}

#[unsafe(no_mangle)]
pub extern "C" fn sb_resume(
    state: &mut Runtime,
    guest: &mut LinuxGuest,
    frame: &mut Frame,
    control: &mut Control,
    epoch: u64,
    revoked: bool,
) {
    let now = guest.observe();
    state.resume(
        guest,
        frame,
        control,
        Return {
            switches: now.switches,
            generation: now.generation,
            epoch,
            revoked,
        },
    )
}

#[unsafe(no_mangle)]
pub extern "C" fn sb_syscall(state: &mut Runtime, frame: &mut Frame, saved: Control) -> bool {
    state.syscall(frame, &saved)
}

#[unsafe(no_mangle)]
pub extern "C" fn sb_transfer(state: &mut Runtime, guest: &mut LinuxGuest) {
    state.transfer(guest);
}

#[unsafe(no_mangle)]
pub extern "C" fn sb_break(
    state: &mut Runtime,
    guest: &mut LinuxGuest,
    frame: &mut Frame,
    immediate: u32,
) -> Outcome {
    state.breakpoint(guest, frame, immediate)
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
pub extern "C" fn sb_probe_enter(p: &mut Probe, frame: &mut Frame) {
    p.enter(frame);
}

#[unsafe(no_mangle)]
pub extern "C" fn sb_probe_recover(p: &mut Probe, frame: &mut Frame) {
    p.recover(frame);
}

#[unsafe(no_mangle)]
pub extern "C" fn sb_probe_syscall(p: &mut Probe, frame: &mut Frame) -> bool {
    p.syscall(frame)
}

#[unsafe(no_mangle)]
pub extern "C" fn sb_probe_break(p: &mut Probe, frame: &mut Frame, immediate: u32) -> Gate {
    p.breakpoint(frame, immediate)
}
