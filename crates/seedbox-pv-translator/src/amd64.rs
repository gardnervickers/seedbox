// SPDX-License-Identifier: GPL-2.0
//! AMD64 translation for the single-CPU PV guest. The same decoder, emitter,
//! recovery and cache policy run in the freestanding kernel and host tests.
pub mod decode;

/// A logical block ends on a transfer or after this many original instructions.
pub const INSTRUCTIONS: u8 = 64;

pub mod emit;

/// The generated instructions use these RIP-relative words in the one
/// writable, nonexecutable page. They never borrow application TLS or RSP.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct Control {
    pub saved: u64,
    pub target: u64,
    pub credits: u32,
    /// The words an IRETQ popped: RIP, CS, RFLAGS, RSP and SS.
    pub popped: [u64; 5],
}

pub mod runtime;
