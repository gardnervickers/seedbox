// SPDX-License-Identifier: GPL-2.0
//! Freestanding ARM64 kernel entry points. Compiled directly by rustc.
//! Arguments and results use the integer C ABI. The only borrows are
//! private task state, a pinned read-only page and the kernel register frame.
//! The ordinary library uses the same policy module without these exports.
#![no_std]
pub mod policy;
use policy::arena::{self, Control, Page, Registers, Restored};
use policy::{Build, Entry, Layout, Patch, Step, Task, EMITTED};

#[repr(C)]
pub struct Rows(pub [Step; EMITTED]);

// SAFETY: these names are private to the boundary kernel. The C declarations
// in dynamic.c match each repr(C) layout.
#[unsafe(no_mangle)]
pub extern "C" fn sb_pack(b: Build, rows: Rows) -> Layout {
    policy::pack(b, &rows.0).unwrap_or_default()
}

// SAFETY: unique kernel symbol with value parameters as declared in dynamic.c.
#[unsafe(no_mangle)]
pub extern "C" fn sb_branch(source: u32, site: u8, kind: u8, dest: u32, target: Layout) -> Patch {
    policy::branch(source, site, kind, dest, target).unwrap_or_default()
}

// SAFETY: Linux checks and pins the page, or passes NULL for a dispatcher
// PC. The task is stopped. Its kernel-owned integer frame is exclusively
// borrowed until return. The writable control page is copied by value.
#[unsafe(no_mangle)]
pub extern "C" fn sb_restore(
    page: Option<&Page>,
    off: u32,
    saved: Control,
    regs: &mut Registers,
) -> Restored {
    arena::restore(page, off, &saved, regs)
}

// SAFETY: unique kernel symbol. Linux supplies its initialized task state
// for the duration of this call, with no concurrent access or user alias.
#[unsafe(no_mangle)]
pub extern "C" fn sb_resume(
    task: &mut Task,
    pc: u64,
    reservation: u64,
    epoch: u64,
    switches: u64,
    generation: u64,
    text_changed: bool,
) -> Entry {
    task.resume(pc, reservation, epoch, switches, generation, text_changed)
}

// SAFETY: the same task-private borrow as sb_resume.
#[unsafe(no_mangle)]
pub extern "C" fn sb_transfer(task: &mut Task) {
    task.transfer();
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
