// SPDX-License-Identifier: GPL-2.0
//! Integer-only scratch image shared by the page fetcher, compiler and publisher.
use super::{Build, Exit, Step, EMITTED, SIDE_EXITS, WORDS};

#[repr(C)]
pub struct Block {
    pub pc: u64,
    pub generation: u64,
    /// Available words on input, consumed words on success.
    pub count: u32,
    pub allowance: u32,
    pub emitted: u32,
    pub error: u32,
    pub source: [u32; WORDS],
    pub steps: [Step; EMITTED],
    pub results: [u8; 2],
    pub literals: u8,
    pub published: u8,
    pub guard: u8,
    // At most two terminal edges plus the earlier conditional exits.
    pub links: [Exit; 2 + SIDE_EXITS],
    /// Linux guarantees this text cannot change during this arena lifetime.
    pub fixed: u8,
    pub leaf: u8,
    pub sides: u8,
    pub code: [u32; 128],
}

const _: () = {
    assert!(core::mem::size_of::<Block>() == 1024);
    assert!(core::mem::offset_of!(Block, source) == 32);
    assert!(core::mem::offset_of!(Block, steps) == 288);
    assert!(core::mem::offset_of!(Block, code) == 512);
};

impl From<&Block> for Build {
    fn from(b: &Block) -> Self {
        Self {
            count: b.count,
            allowance: b.allowance,
            emitted: b.emitted,
            literals: b.literals,
            guard: b.guard,
            fixed: b.fixed,
            published: b.published,
            results: b.results,
            leaf: b.leaf,
            sides: b.sides,
        }
    }
}
