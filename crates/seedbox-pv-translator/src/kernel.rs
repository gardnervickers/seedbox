// SPDX-License-Identifier: GPL-2.0
//! Freestanding ARM64 kernel entry points. Compiled directly by rustc.
//! Arguments and results use the integer C ABI. All inputs are values.
//! The ordinary library uses the same policy module without these exports.
#![no_std]
pub mod policy;
use policy::{Build, Layout, Patch, Recovery, Step, EMITTED};

#[repr(C)]
pub struct Rows(pub [Step; EMITTED]);

// SAFETY: these names are private to the boundary kernel. The C declarations
// in dynamic.c match each repr(C) layout. None of the exports takes a pointer.
#[unsafe(no_mangle)]
pub extern "C" fn sb_pack(b: Build, rows: Rows) -> Layout {
    policy::pack(b, &rows.0).unwrap_or_default()
}

// SAFETY: unique kernel symbol with value parameters as declared in dynamic.c.
#[unsafe(no_mangle)]
pub extern "C" fn sb_branch(source: u32, site: u8, kind: u8, dest: u32, target: Layout) -> Patch {
    policy::branch(source, site, kind, dest, target).unwrap_or_default()
}

// SAFETY: unique kernel symbol with value parameters as declared in dynamic.c.
#[unsafe(no_mangle)]
pub extern "C" fn sb_recover_code(
    b: Layout,
    local: u32,
    step: Step,
    pc: u64,
    target: u64,
    credit: u32,
    status: u64,
) -> Recovery {
    policy::recover(b, local, step, pc, target, credit, status)
}

// SAFETY: unique kernel symbol with value parameters as declared in dynamic.c.
#[unsafe(no_mangle)]
pub extern "C" fn sb_recover_dispatch(ip: u64, target: u64, pc: u64, remaining: u32) -> Recovery {
    policy::dispatch(ip, target, pc, remaining)
}
