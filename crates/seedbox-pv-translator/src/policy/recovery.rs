// SPDX-License-Identifier: GPL-2.0
//! Recovery consumes one immutable row and the interrupted scalar values.
//! The arena reader applies the resulting mask to the application frame.
use super::*;

pub const SAVED: u8 = 128;
pub const LOADED: u8 = 129;
pub const CHECK_STORE: u8 = 130;
pub const STORED: u8 = 131;
pub const SAVED_LOAD: u8 = 138;
pub const LOADED_SINGLE: u8 = 139;

const X16: u32 = 1 << ANCHOR;
const X17: u32 = 1 << TARGET;
const X18: u32 = 1 << CREDIT;
const PAIR: u32 = (1 << 14) | (1 << 15);

#[repr(u8)]
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub enum Results {
    #[default]
    None = 0,
    Store = 1,
    Load = 2,
    ZeroStatus = 3,
    LoadSingle = 4,
}

#[repr(C)]
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub struct Recovery {
    pub pc: u64,
    pub restore: u32,
    pub remaining: u8,
    /// Restore one or two completed exclusive results, or a zero store status.
    pub results: Results,
    pub clear_epoch: u8,
    pub literal_pc: u8,
}

const _: () = assert!(core::mem::size_of::<Recovery>() == 16);

impl Recovery {
    fn fast(pc: u64, saved: bool, paid: bool) -> Self {
        Self {
            pc,
            restore: X16 | X17 | X18 | if saved { PAIR } else { 0 },
            remaining: if paid { WORDS as u8 } else { 0 },
            ..Self::default()
        }
    }
}

#[inline]
pub fn valid_step(step: Step, count: u8, literals: u8) -> bool {
    let n = step.word & !LIVE_CREDIT;
    (n <= count)
        & (step.restore <= LOADED_SINGLE)
        & ((step.word < LIVE_CREDIT) | (step.restore < TRANSFER))
        & ((step.restore != CHECK_STORE) | (n < count))
        & ((step.restore != DIRECT_CALL) | (literals != 0))
}

/// The kernel has already located the unique block on the pinned page.
pub fn recover(
    b: Layout,
    local: u32,
    step: Step,
    pc: u64,
    target: u64,
    credit: u32,
    status: u64,
) -> Recovery {
    let emitted = u32::from(b.emitted);
    if local >= emitted {
        // Inline guards start with the pair save and SUB. A zero W18
        // still owes payment. Both comparison exits retain the debit.
        return Recovery::fast(
            pc,
            local != emitted,
            b.guard != SHARED_GUARD && local >= emitted + 2 && credit != 0,
        );
    }
    let n = step.word & !LIVE_CREDIT;
    let mut r = Recovery {
        pc: pc.wrapping_add(4 * u64::from(n)),
        remaining: b.allowance.saturating_sub(n),
        restore: X16 | X18,
        ..Recovery::default()
    };
    if step.word & LIVE_CREDIT != 0 {
        r.restore &= !X18;
    }
    if b.flags & PUBLISHED != 0 && n == b.count {
        r.remaining = 0;
    }
    if b.leaf_start().is_some_and(|start| local >= start) {
        r.restore |= 1 << 30;
    }
    match step.restore {
        INDIRECT_PROBE => return Recovery::fast(target, true, false),
        DIRECT_CALL => {
            r.literal_pc = 1;
            r.remaining = 0;
        }
        LEAF_RETURN => {
            r.pc = pc.wrapping_add(4 * u64::from(b.count));
            r.restore |= 1 << 30;
            r.remaining = 0;
        }
        BEFORE_RESTORE | BEFORE_DEBIT | CHECK_DEBIT => {
            // W18 == 0 after SUB means payment is still owed.
            r.pc = pc;
            r.remaining = if step.restore == CHECK_DEBIT && credit != 0 {
                WORDS as u8
            } else {
                0
            };
            if step.restore == BEFORE_RESTORE {
                r.restore |= X17;
            }
        }
        SAVED_LOAD | LOADED_SINGLE => {
            r.restore |= 0x0f;
            if step.restore == LOADED_SINGLE {
                r.results = Results::LoadSingle;
            }
        }
        SAVED | LOADED | CHECK_STORE | STORED => {
            r.restore |= 0xff;
            if step.restore == LOADED {
                r.results = Results::Load;
            } else if step.restore == CHECK_STORE && status == 0 {
                // The physical STXR has committed, but its status is not
                // yet in the control page. Reissuing the store is forbidden.
                r.clear_epoch = 1;
                r.results = Results::ZeroStatus;
                r.pc = r.pc.wrapping_add(4);
                r.remaining = r.remaining.saturating_sub(1);
            } else if step.restore == STORED {
                r.clear_epoch = 1;
                r.results = Results::Store;
            }
        }
        spill => {
            if spill & TRANSFER != 0 {
                r.pc = target;
                r.remaining = 0;
            }
            if spill & LIVE_X16 != 0 {
                r.restore &= !X16;
            }
            if let Some(reg) = (spill & 31).checked_sub(1) {
                r.restore |= 1 << reg;
            }
        }
    }
    r
}

/// Dispatcher offsets are relative to the start of the runtime image.
pub fn dispatch(ip: u64, target: u64, saved_pc: u64, remaining: u32) -> Recovery {
    if (RETRY..SLOW).contains(&ip) {
        return Recovery::fast(target, false, true);
    }
    if ip >= ENTER || ip == SYSCALL + 4 {
        return Recovery::fast(target, ip > ENTER, ip >= VERIFIED_PAID);
    }
    let mut r = Recovery::fast(target, false, false);
    if ip == SYSCALL {
        r.pc = target.wrapping_sub(4);
        r.remaining = 1;
        return r;
    }
    // Each lookup saves X9..X14 and the original PC in four words.
    let start = if ip < RESUME { 0 } else { RESUME };
    if ip >= start + 16 {
        r.pc = saved_pc;
        r.restore |= 0x3f << 9;
    }
    r.remaining = if ip == PAY_GATE || ip < PAID {
        0
    } else if ip < RESUME {
        WORDS as u8
    } else {
        remaining.clamp(1, WORDS as u32) as u8
    };
    r
}
