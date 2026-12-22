// SPDX-License-Identifier: GPL-2.0
//! Integer-only scratch image shared by the page fetcher, compiler and publisher.
use super::{Build, Exit, Step, EMITTED, LITERALS, WORDS};

#[repr(C)]
#[derive(Clone)]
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
    // Conditional exits in source order, then up to two terminal edges.
    pub links: [Exit; LITERALS],
    pub link_count: u8,
    /// Linux guarantees this text cannot change during this arena lifetime.
    pub fixed: u8,
    pub leaf: u8,
    pub code: [u32; 128],
    /// Words emitted as the undefined encoding and the index of the first.
    /// Reported for statistics and one warning, never for a decision.
    pub undefined: u32,
    pub undefined_at: u32,
}

const _: () = {
    assert!(core::mem::size_of::<Block>() == 1072);
    assert!(core::mem::offset_of!(Block, source) == 32);
    assert!(core::mem::offset_of!(Block, steps) == 288);
    assert!(core::mem::offset_of!(Block, code) == 552);
};

impl Default for Block {
    fn default() -> Self {
        Self {
            pc: 0,
            generation: 0,
            count: 0,
            allowance: 0,
            emitted: 0,
            error: 0,
            source: [0; WORDS],
            steps: [Step::default(); EMITTED],
            results: [0; 2],
            literals: 0,
            published: 0,
            guard: 0,
            links: [Exit::default(); LITERALS],
            link_count: 0,
            fixed: 0,
            leaf: 0,
            code: [0; 128],
            undefined: 0,
            undefined_at: 0,
        }
    }
}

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
        }
    }
}
