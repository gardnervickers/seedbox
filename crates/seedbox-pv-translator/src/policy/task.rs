// SPDX-License-Identifier: GPL-2.0
//! Decisions at the last point before returning from Linux to EL0.
//! A task owns this state. The kernel supplies observations of its mm,
//! scheduler and reservation epoch after finishing pending return work.
use super::{CODE, ENTER, RESUME};

pub use crate::launch::COMPILER;
use crate::launch::RUNTIME;
const DISPATCH: u32 = RUNTIME + ENTER as u32;
const PAID: u32 = RUNTIME + RESUME as u32;

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Task {
    pub switches: u64,
    pub fetched_generation: u64,
    pub restart: u64,
    pub ready: u32,
    pub remaining: u32,
    pub available: u8,
    pub readable: u8,
    pub compile: u8,
    pub private_return: u8,
    pub fixed: u8,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Entry {
    pub epoch: u64,
    pub offset: u32,
    pub reset: u32,
}

const _: () = {
    assert!(core::mem::size_of::<Task>() == 40);
    assert!(core::mem::size_of::<Entry>() == 16);
};

impl Task {
    // An explicit signal transfer can target the same numerical PC as
    // the interrupted instruction. It always starts a new logical block.
    pub fn transfer(&mut self) {
        self.remaining = 0;
        self.restart = 0;
        self.compile = 0;
        self.ready = 0;
        self.private_return = 0;
        self.fixed = 0;
    }

    #[allow(clippy::too_many_arguments)]
    pub fn resume(
        &mut self,
        pc: u64,
        reservation: u64,
        epoch: u64,
        switches: u64,
        generation: u64,
        text_changed: bool,
        has_fixed: &mut u8,
    ) -> Entry {
        if self.restart != 0 && self.restart == pc {
            self.remaining = 1;
        }
        self.restart = 0;
        let switched = switches != self.switches;
        let revoke = text_changed && (*has_fixed != 0 || self.fixed != 0);
        let reset = revoke && *has_fixed != 0;
        if revoke {
            self.fixed = 0;
            *has_fixed = 0;
        }

        // The regular Linux exit advances the epoch once. Carry exactly
        // that increment over our own private trap, with no guest switch.
        let carry =
            self.private_return != 0 && !switched && reservation != 0 && reservation == epoch;
        self.private_return = 0;
        self.switches = switches;

        // A fetch or publication is useful only for this return. A change
        // during the intervening kernel work must force another lookup.
        let valid = !switched && !revoke && self.fetched_generation == generation;
        let offset = if valid && self.compile != 0 {
            COMPILER
        } else if valid && self.ready != 0 {
            self.ready.wrapping_add(CODE)
        } else if self.remaining != 0 {
            PAID
        } else {
            DISPATCH
        };
        self.compile = 0;
        self.ready = 0;
        Entry {
            offset,
            epoch: if carry { epoch.wrapping_add(1) } else { 0 },
            reset: u32::from(reset),
        }
    }
}
