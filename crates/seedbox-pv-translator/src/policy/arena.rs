// SPDX-License-Identifier: GPL-2.0
//! Recovery from one pinned, immutable arena page. All offsets are byte
//! offsets within that page. No load can follow a pointer in the image.
use super::{dispatch, recover, Layout, Recovery, Results, Step, CODE, CREDIT, TARGET};
use crate::launch::{COMPILER, RUNTIME};

pub const PAGE: usize = 4096;
pub const SLOT: usize = 1024;
pub type Page = [u8; PAGE];
pub type Registers = [u64; 31];

/// Integer prefix of the control page. Every bit pattern is valid.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Control {
    pub regs: Registers,
    pub saved_credit: u64,
    pub pc: u64,
    pub generation: u64,
    pub remaining: u32,
    // Cover the alignment gap explicitly so snapshots have no padding.
    pub reserved: u32,
    pub resumes: u64,
    pub ctr: u64,
    pub address: u64,
    pub shape: u64,
    pub epoch: u64,
    pub value: [u64; 2],
}

#[repr(C)]
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Restored {
    pub pc: u64,
    pub credits: u32,
    pub remaining: u8,
    pub clear_epoch: u8,
}

const _: () = {
    assert!(core::mem::size_of::<Control>() == 336);
    assert!(core::mem::offset_of!(Control, remaining) == 272);
    assert!(core::mem::offset_of!(Control, pc) == 256);
    assert!(core::mem::offset_of!(Control, generation) == 264);
    assert!(core::mem::offset_of!(Control, resumes) == 280);
    assert!(core::mem::offset_of!(Control, ctr) == 288);
    assert!(core::mem::offset_of!(Control, epoch) == 312);
    assert!(core::mem::offset_of!(Control, value) == 320);
    assert!(core::mem::size_of::<Restored>() == 16);
};

impl Layout {
    // Headers are packed at variable offsets. Decode just the matching
    // one, without casting a byte slice to a native struct.
    pub(super) fn read(bytes: &[u8]) -> Option<Self> {
        let &[a, b, c, d, count, allowance, emitted, x, y, flags, guard, entry] =
            bytes.first_chunk()?;
        Some(Self {
            size: u16::from_le_bytes([a, b]),
            source: u16::from_le_bytes([c, d]),
            count,
            allowance,
            emitted,
            results: [x, y],
            flags,
            guard,
            entry,
        })
    }
}

fn lookup(page: &Page, mut off: usize, regs: &Registers) -> Option<(Recovery, [u8; 2])> {
    if off & 3 != 0 {
        return None;
    }
    let mut tail = page.as_slice();
    loop {
        // Linux starts a new page whenever a full scratch slot won't fit.
        if tail.len() < SLOT || off < CODE as usize {
            return None;
        }
        let size = usize::from(u16::from_le_bytes([tail[20], tail[21]]));
        if !(CODE as usize..=SLOT).contains(&size) || size & 7 != 0 {
            return None;
        }
        if off >= size {
            tail = tail.get(size..)?;
            off -= size;
            continue;
        }
        let block = tail.get(..size)?;
        let b = Layout::read(block.get(20..)?)?;
        let local = (off - CODE as usize) / 4;
        let words = usize::from(b.emitted) + usize::from(b.guard);
        if local >= words {
            return None;
        }
        let step = if local < usize::from(b.emitted) {
            let start = usize::from(b.source) + 4 * usize::from(b.count) + 2 * local;
            let &[word, restore] = block.get(start..)?.first_chunk()?;
            Step { word, restore }
        } else {
            Step::default()
        };
        let pc = u64::from_le_bytes(*block.first_chunk()?);
        let mut r = recover(
            b,
            local as u32,
            step,
            pc,
            regs[TARGET as usize],
            regs[CREDIT as usize] as u32,
            regs[6],
        );
        if r.literal_pc != 0 {
            let pool = CODE as usize + 4 * words.next_multiple_of(2);
            r.pc = u64::from_le_bytes(*block.get(pool..usize::from(b.source))?.first_chunk()?);
        }
        return Some((r, b.results));
    }
}

/// Where the processor goes for a branch to `target`. It ignores the top byte
/// of a user address, bit 55 clear, and never holds it in the PC. Generated
/// code leaves it in X17, where a lookup then misses: only that path pays.
fn untagged(target: u64) -> u64 {
    if target & (1 << 55) == 0 {
        target & !(0xff << 56)
    } else {
        target
    }
}

/// A missing page denotes the runtime dispatcher. Linux has already
/// checked that the interrupted PC falls in the indicated mapping.
pub fn restore(page: Option<&Page>, off: u32, c: &Control, regs: &mut Registers) -> Restored {
    let (r, results) = match page {
        Some(bytes) => {
            let Some(found) = lookup(bytes, off as usize, regs) else {
                return Restored::default();
            };
            found
        }
        None => {
            if off & 3 != 0 || off >= COMPILER - RUNTIME {
                return Restored::default();
            }
            (
                dispatch(u64::from(off), regs[TARGET as usize], c.pc, c.remaining),
                [31; 2],
            )
        }
    };

    // Read the physical credit before restoring the application's X18.
    let credits = if r.restore & (1 << CREDIT) == 0 {
        c.saved_credit as u32
    } else {
        (regs[CREDIT as usize] as u32).max(1)
    };
    let mut mask = r.restore;
    while mask != 0 {
        let i = mask.trailing_zeros() as usize;
        if let Some(reg) = regs.get_mut(i) {
            *reg = c.regs[i];
        }
        mask &= mask - 1;
    }
    match r.results {
        Results::None => {}
        Results::Load => {
            if let Some(x) = regs.get_mut(usize::from(results[0])) {
                *x = c.value[0];
            }
            if let Some(y) = regs.get_mut(usize::from(results[1])) {
                *y = c.value[1];
            }
        }
        Results::LoadSingle => {
            if let Some(x) = regs.get_mut(usize::from(results[0])) {
                *x = c.value[0];
            }
        }
        Results::Store => {
            if let Some(x) = regs.get_mut(usize::from(results[1])) {
                *x = c.value[0];
            }
        }
        Results::ZeroStatus => {
            if let Some(x) = regs.get_mut(usize::from(results[1])) {
                *x = 0;
            }
        }
    }
    Restored {
        pc: untagged(r.pc),
        credits,
        remaining: r.remaining,
        clear_epoch: r.clear_epoch,
    }
}
