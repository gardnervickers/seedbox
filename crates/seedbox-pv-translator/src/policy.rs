// SPDX-License-Identifier: GPL-2.0
//! Pure decisions shared by the block compiler, host tests and guest kernel.
//! The page provider controls storage, pinning and instruction visibility.

pub mod arena;
pub mod cache;
pub mod mapping;
pub mod probe;
mod recovery;
pub mod runtime;
mod scratch;
mod task;
pub use recovery::*;
pub use scratch::Block;
pub use task::{Entry, Task, COMPILER};

pub const WORDS: usize = 64;
pub const EMITTED: usize = 96;
pub(crate) const PAID: u64 = 0x1c;
pub const RESUME: u64 = 0x40;
pub(crate) const PAY_GATE: u64 = 0x140;
pub(crate) const MISS_GATE: u64 = 0x144;
pub const SYSCALL: u64 = 0x148;
pub(crate) const PUBLISH_GATE: u64 = 0x150;
pub const ENTER: u64 = 0x160;
pub(crate) const RETRY: u64 = 0x184;
pub const SLOW: u64 = 0x1a0;
pub const VERIFY: u64 = 0x1dc;
pub(crate) const VERIFIED_PAID: u64 = 0x1f8;
pub(crate) const SHARED_GUARD: u8 = 3;

pub const ANCHOR: u8 = 16;
pub const TARGET: u8 = 17;
pub const CREDIT: u8 = 18;
pub const LIVE_CREDIT: u8 = 0x80;
pub const LIVE_X16: u8 = 32;
pub const TRANSFER: u8 = 64;
pub const INDIRECT_PROBE: u8 = 132;
pub const BEFORE_RESTORE: u8 = 133;
pub const BEFORE_DEBIT: u8 = 134;
pub const CHECK_DEBIT: u8 = 135;
pub const DIRECT_CALL: u8 = 136;
pub const LEAF_RETURN: u8 = 137;

pub const SAVE_PAIR: u32 = 0xa907_3e0e;
/// Private breakpoint immediates. The dispatcher assembles the first three
/// at its gates; the two return traps sit inline in published blocks.
pub(crate) const PAY_IMM: u32 = 0x520;
pub(crate) const MISS_IMM: u32 = 0x521;
pub(crate) const PUBLISH_IMM: u32 = 0x522;
pub(crate) const UNPAID_IMM: u32 = 0x524;
pub const RETURN_TRAP: u32 = 0x525;
pub const RETURN_TRAP2: u32 = 0x526;
pub const RETURN_PROBE: [u32; 7] = [
    0x1400_0003, // b slot2, replaced by ldr x17, target1.pc
    0xca1e_0231, // eor x17,x17,x30
    0xd503_201f, // nop, replaced by cbz x17, target1.restore
    0x1400_0003, // slot2: b fallback, replaced by ldr x17, target2.pc
    0xca1e_0231, // eor x17,x17,x30
    0xd503_201f, // nop, replaced by cbz x17, target2.restore
    0xaa1e_03f1, // fallback: mov x17, x30
];

// A link always describes the last B in its exit. If X17 is live,
// Linux can branch before the save. A taken arm can also retarget
// the original condition when the destination fits its immediate.
#[repr(u8)]
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Link {
    Saved,
    Plain,
    Cond19,
    Test14,
    Call,
}

#[repr(C)]
#[derive(Default, Clone, Copy, Debug, PartialEq, Eq)]
pub struct Step {
    // The low seven bits index the original word. The high bit means the
    // application has X18 live, with the credit saved in the control page.
    pub word: u8,
    // Low five bits: borrowed GPR + 1 (zero means none). Bit 5: X16
    // holds application data. Bit 6: the branch has committed to X17.
    // Bit 7 selects a fixed sequence. 128..131 are exclusive operations
    // (see exclusive.rs), 132..135 are fast dispatch and debit points.
    // 136 has committed BL with its destination in the final literal.
    // 137 has returned with the application's LR in the control page.
    pub restore: u8,
}

pub const CODE: u32 = 32;
pub const PUBLISHED: u8 = 1;
pub const FIXED: u8 = 2;
pub const LEAF: u8 = 4;
// Each static exit needs a literal. The last two are reserved for
// a terminal call and its continuation.
pub const LITERALS: usize = 16;
pub const SIDE_EXITS: usize = LITERALS - 2;

#[repr(C)]
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub struct Exit {
    /// Last B of the slow exit, and its one-based target literal.
    pub site: u8,
    pub literal: u8,
    pub kind: u8,
    /// Original conditional instruction, when it can be patched directly.
    pub condition: u8,
}

/// Untrusted compiler output. Check wide fields before narrowing them.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct Build {
    pub count: u32,
    pub allowance: u32,
    pub emitted: u32,
    pub literals: u8,
    pub guard: u8,
    pub fixed: u8,
    pub published: u8,
    pub results: [u8; 2],
    pub leaf: u8,
}

/// Packed tail of the 32-byte arena header. A zero size is never published.
#[repr(C)]
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub struct Layout {
    pub size: u16,
    pub source: u16,
    pub count: u8,
    pub allowance: u8,
    pub emitted: u8,
    pub results: [u8; 2],
    pub flags: u8,
    pub guard: u8,
    pub entry: u8,
}

impl Layout {
    // A separate entry runs a private BL/RET pair. It consists of a debit,
    // the original words through RET and one out-of-line payment trap.
    pub fn leaf_start(self) -> Option<u32> {
        if self.flags & LEAF == 0 {
            return None;
        }
        u32::from(self.emitted).checked_sub(u32::from(self.count) + 3)
    }
}

pub fn layout(b: Build) -> Option<Layout> {
    let full = b.allowance == WORDS as u32;
    if !(1..=WORDS as u32).contains(&b.allowance)
        || !(1..=b.allowance).contains(&b.count)
        || !(1..=EMITTED as u32).contains(&b.emitted)
        || b.fixed > 1
        || b.published > 1
        || b.leaf > 1
        || (b.leaf != 0 && (b.fixed == 0 || b.literals != 0 || b.emitted < b.count + 11))
        || (b.fixed != 0 && (!full || b.guard != 0 || b.emitted < 8))
        || (b.guard != 0 && (!full || b.guard < SHARED_GUARD))
        || b.results[0] > 31
        || b.results[1] > 31
        || usize::from(b.literals) > LITERALS
    {
        return None;
    }
    let words = (b.emitted + u32::from(b.guard)).next_multiple_of(2) + 2 * u32::from(b.literals);
    if words > 128 {
        return None;
    }
    let source = CODE + 4 * words;
    let size = (source + 4 * b.count + 2 * b.emitted).next_multiple_of(8);
    let entry = if b.fixed != 0 {
        CODE / 4 + 2
    } else if b.guard != 0 {
        CODE / 4 + b.emitted + 1
    } else {
        0
    };
    Some(Layout {
        size: size as u16,
        source: source as u16,
        count: b.count as u8,
        allowance: b.allowance as u8,
        emitted: b.emitted as u8,
        results: b.results,
        flags: (b.fixed * FIXED) | (b.published * PUBLISHED) | (b.leaf * LEAF),
        guard: b.guard,
        entry: entry as u8,
    })
}

pub fn pack(b: Build, rows: &[Step; EMITTED]) -> Option<Layout> {
    let valid = layout(b)?;
    let count = valid.count;
    let has_literals = b.literals != 0;
    let mut ok = true;
    for &step in rows.get(..usize::from(valid.emitted))? {
        let n = step.word & !LIVE_CREDIT;
        ok &= (n <= count)
            & (step.restore <= LOADED_SINGLE)
            & ((step.word < LIVE_CREDIT) | (step.restore < TRANSFER))
            & ((step.restore != CHECK_STORE) | (n < count))
            & ((step.restore != DIRECT_CALL) | has_literals);
    }
    ok.then_some(valid)
}

#[repr(C)]
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub struct Patch {
    pub offset: u32,
    pub keep: u32,
    pub bits: u32,
}

impl Link {
    fn decode(kind: u8) -> Option<Self> {
        match kind {
            0 => Some(Self::Saved),
            1 => Some(Self::Plain),
            2 => Some(Self::Cond19),
            3 => Some(Self::Test14),
            4 => Some(Self::Call),
            _ => None,
        }
    }
}

/// Return a single aligned change within the source block. A checked
/// target needs X17 and both scratch registers. Fixed text can skip them.
pub fn branch(source: u32, exit: Exit, dest: u32, target: Layout) -> Option<Patch> {
    let Exit {
        site,
        kind,
        condition,
        ..
    } = exit;
    if (source | dest) & 3 != 0 || target.entry == 0 || site == 0 || site as usize >= EMITTED {
        return None;
    }
    let link = Link::decode(kind)?;
    let mut at = site;
    let mut opcode = 0x1400_0000;
    let mut to = dest.checked_add(4 * u32::from(target.entry))?;
    let code = source.checked_add(CODE)?;
    if target.guard != 0 {
        to = to.checked_sub(4)?;
    } else if link == Link::Saved {
        to = to.checked_add(4)?;
    } else if link == Link::Call {
        // A regular callee needs only the application's LR. A leaf also
        // saves it in the control page before BL changes the physical LR.
        if let Some(start) = target.leaf_start() {
            at = site.checked_sub(7)?;
            to = dest.checked_add(CODE + 4 * start)?;
            opcode = 0x9400_0000;
        } else {
            at = site.checked_sub(8)?;
            to = to.checked_add(8)?;
        }
    } else {
        to = to.checked_add(8)?;
        if matches!(link, Link::Cond19 | Link::Test14) {
            if condition == 0 || condition >= site.checked_sub(2)? {
                return None;
            }
            let offset = code.checked_add(4 * u32::from(condition))?;
            let delta = (i64::from(to) - i64::from(offset)) / 4;
            let limit = if link == Link::Test14 {
                1 << 13
            } else {
                1 << 18
            };
            if (-limit..limit).contains(&delta) {
                let mask = ((2 * limit - 1) as u32) << 5;
                return Some(Patch {
                    offset,
                    keep: !mask,
                    bits: (delta as u32) << 5 & mask,
                });
            }
        }
        at = site.checked_sub(2)?;
    }
    let offset = code.checked_add(4 * u32::from(at))?;
    let delta = (i64::from(to) - i64::from(offset)) / 4;
    if !(-(1 << 25)..(1 << 25)).contains(&delta) {
        return None;
    }
    Some(Patch {
        offset,
        keep: 0,
        bits: opcode | (delta as u32 & 0x03ff_ffff),
    })
}

const _: () = {
    assert!(core::mem::size_of::<Exit>() == 4);
    assert!(core::mem::size_of::<Build>() == 20);
    assert!(core::mem::size_of::<Layout>() == 12);
    assert!(core::mem::size_of::<Patch>() == 12);
    assert!(core::mem::size_of::<Step>() == 2);
};

#[cfg(test)]
mod tests;
