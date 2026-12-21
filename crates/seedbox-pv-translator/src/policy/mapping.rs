// SPDX-License-Identifier: GPL-2.0
//! Virtual memory plan for one address space, shared by its threads. Linux
//! reserves the whole span with PROT_NONE, then places just these regions.
//! The gaps stay inaccessible.
use super::{
    arena::{PAGE, SLOT},
    cache::ARENA,
};
use crate::launch::{Launch, INDEX, RUNTIME};

const PAGE_BYTES: u32 = PAGE as u32;
const STACK: u32 = 2 * PAGE_BYTES;
const MAX_BLOCKS: u32 = 262144;
const CACHE_BYTES: u32 = 64 << 20;

#[repr(C)]
#[derive(Default, Clone, Copy, Debug, PartialEq, Eq)]
pub struct Config {
    pub capacity: u32,
    pub length: u32,
    pub period: u32,
    pub image_span: u32,
    pub pages: u32,
}

pub fn configure(period: u64, image_size: u64, capacity: u64) -> Option<Config> {
    let launch = Launch::new(period, image_size)?;
    let capacity = match capacity {
        0 => MAX_BLOCKS,
        n if n <= u64::from(MAX_BLOCKS) => n as u32,
        _ => return None,
    };
    let bytes = (capacity * SLOT as u32)
        .min(CACHE_BYTES)
        .next_multiple_of(PAGE_BYTES);
    Some(Config {
        capacity,
        length: ARENA + bytes,
        pages: (ARENA + bytes - INDEX) / PAGE_BYTES,
        period: launch.period(),
        image_span: launch.image_size().next_multiple_of(PAGE_BYTES),
    })
}

// Linux protection bits. The ABI is checked beside vm_mmap in dynamic.c.
const READ: u32 = 1;
const WRITE: u32 = 2;
const EXEC: u32 = 4;

#[repr(C)]
#[derive(Default, Clone, Copy, Debug, PartialEq, Eq)]
pub struct Region {
    pub offset: u32,
    pub length: u32,
    pub protection: u32,
    pub image: u32,
}

impl Config {
    pub fn region(self, index: u32) -> Option<Region> {
        let (offset, length, protection, image) = match index {
            0 => (0, PAGE_BYTES, READ | WRITE, 0),
            1 => (STACK, RUNTIME - STACK, READ | WRITE, 0),
            2 => (RUNTIME, self.image_span, READ | EXEC, 1),
            3 => (INDEX, ARENA - INDEX, READ, 0),
            4 => (ARENA, self.length.checked_sub(ARENA)?, READ | EXEC, 0),
            _ => return None,
        };
        Some(Region {
            offset,
            length,
            protection,
            image,
        })
    }
}

const _: () = {
    assert!(core::mem::size_of::<Config>() == 20);
    assert!(core::mem::size_of::<Region>() == 16);
};

#[cfg(test)]
mod tests;
