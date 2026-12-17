// SPDX-License-Identifier: GPL-2.0
//! State transitions at the ARM64 Linux boundary. No Linux structure,
//! address of a kernel object or user-space reference survives a call.
use super::{
    arena::{self, Control, Registers, Restored, PAGE, SLOT},
    cache::{Cache, Pages, ARENA, INDEX},
    Block, Task, COMPILER, SYSCALL, WORDS,
};

const RUNTIME: u64 = 0x6000;
const OUTPUT: u64 = 1024;
const MAX_BLOCKS: u32 = 65536;
const CACHE_BYTES: u32 = 8 << 20;

#[repr(C)]
#[derive(Default, Clone, Copy, Debug, PartialEq, Eq)]
pub struct Config {
    pub capacity: u32,
    pub length: u32,
}

pub fn configure(period: u64, image_size: u64, capacity: u64) -> Option<Config> {
    if period == 0
        || period > u64::from(u32::MAX)
        || capacity > u64::from(MAX_BLOCKS)
        || !(u64::from(COMPILER) + 4 - RUNTIME..=u64::from(INDEX) - RUNTIME).contains(&image_size)
    {
        return None;
    }
    let capacity = if capacity == 0 {
        MAX_BLOCKS
    } else {
        capacity as u32
    };
    let bytes = (capacity * SLOT as u32)
        .min(CACHE_BYTES)
        .next_multiple_of(PAGE as u32);
    Some(Config {
        capacity,
        length: ARENA + bytes,
    })
}

/// Mirrors user_pt_regs, the application-only prefix of Linux pt_regs.
#[repr(C)]
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub struct Frame {
    pub regs: Registers,
    pub sp: u64,
    pub pc: u64,
    pub pstate: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct Return {
    pub switches: u64,
    pub generation: u64,
    pub epoch: u64,
    pub reservation: u64,
    pub credits: u32,
    pub revoked: u32,
}

#[repr(C)]
#[derive(Default, Debug, PartialEq, Eq)]
pub struct Activation {
    pub epoch: u64,
    pub remaining: u32,
    pub dispatch: u32,
}

#[repr(C)]
#[derive(Default, Debug, PartialEq, Eq)]
pub struct Failure {
    pub pc: u64,
    pub word: u32,
    pub reason: u32,
}

#[repr(u32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Trap {
    Application,
    Miss,
    Publish,
    Pay,
    Linked,
}

// Always valid in zeroed kernel storage. The state has no pointers and
// the stopped task is its only writer.
#[repr(C)]
#[derive(Default)]
pub struct Runtime {
    pub task: Task,
    pub cache: Cache,
    saved: Frame,
    mode: u32,
    period: u32,
}

const LOGICAL: u32 = 0;
const DISPATCH: u32 = 1;
const COMPILING: u32 = 2;
const _: () = {
    assert!(core::mem::align_of::<Runtime>() <= 8);
    assert!(core::mem::size_of::<Frame>() == 272);
    assert!(core::mem::offset_of!(Frame, pc) == 256);
    assert!(core::mem::size_of::<Return>() == 40);
    assert!(core::mem::size_of::<Activation>() == 16);
    assert!(core::mem::size_of::<Failure>() == 16);
};

impl Runtime {
    pub fn init(&mut self, base: u64, config: Config, period: u32) {
        self.cache.init(base, config.length, config.capacity);
        self.period = period;
    }

    pub fn resume(
        &mut self,
        pages: &mut impl Pages,
        frame: &mut Frame,
        info: Return,
    ) -> Activation {
        let entry = self.task.resume(
            frame.pc,
            info.reservation,
            info.epoch,
            info.switches,
            info.generation,
            info.revoked != 0,
        );
        if entry.reset != 0 {
            self.cache.reset(pages);
        }
        let base = self.cache.base;
        let output = Activation {
            epoch: entry.epoch,
            remaining: self.task.remaining,
            dispatch: u32::from(entry.offset != COMPILER),
        };
        if entry.offset == COMPILER {
            self.saved = *frame;
            self.mode = COMPILING;
            frame.regs[0] = base + OUTPUT;
            frame.regs[1] = base + u64::from(self.cache.destination() + super::CODE);
            frame.regs[2] = base + RUNTIME;
            frame.sp = base + RUNTIME;
        } else {
            frame.regs[16] = base;
            frame.regs[17] = frame.pc;
            frame.regs[18] = info.credits.into();
            self.mode = DISPATCH;
        }
        frame.pc = base + u64::from(entry.offset);
        output
    }

    // Don't copy control data at ordinary syscall exits or after the
    // compiler. A compiler interruption restores its entire input frame.
    pub fn interrupted(&mut self, frame: &mut Frame) -> bool {
        if self.mode == COMPILING {
            *frame = self.saved;
            self.mode = LOGICAL;
        }
        self.mode == DISPATCH
    }

    pub fn recover(&mut self, pages: &impl Pages, frame: &mut Frame, c: &Control) -> Restored {
        let off = frame.pc.wrapping_sub(self.cache.base);
        let r = if self.cache.contains(off) {
            let local = off as u32 % PAGE as u32;
            pages
                .pinned(off as u32)
                .map(|p| arena::restore(Some(p), local, c, &mut frame.regs))
        } else if (RUNTIME..u64::from(COMPILER)).contains(&off) {
            Some(arena::restore(
                None,
                (off - RUNTIME) as u32,
                c,
                &mut frame.regs,
            ))
        } else {
            None
        }
        .unwrap_or_default();
        frame.pc = r.pc;
        self.task.remaining = u32::from(r.remaining);
        self.mode = LOGICAL;
        r
    }

    pub fn syscall(&mut self, frame: &mut Frame, x16: u64, x17: u64, x18: u64) -> Option<u32> {
        if self.mode != DISPATCH || frame.pc != self.cache.base + RUNTIME + SYSCALL + 4 {
            return None;
        }
        let credit = frame.regs[18] as u32;
        frame.pc = frame.regs[17];
        frame.regs[16] = x16;
        frame.regs[17] = x17;
        frame.regs[18] = x18;
        self.mode = LOGICAL;
        self.task.remaining = 0;
        self.task.restart = frame.pc.wrapping_sub(4);
        Some(credit)
    }

    pub fn trap(&mut self, pages: &mut impl Pages, frame: &Frame, immediate: u32) -> Trap {
        let off = frame.pc.wrapping_sub(self.cache.base);
        let ip = off.wrapping_sub(RUNTIME);
        let trap = match (self.mode, ip, immediate) {
            (COMPILING, 0x150, 0x522) => Trap::Publish,
            (DISPATCH, 0x144, 0x521) => Trap::Miss,
            (DISPATCH, 0x140, 0x520) => Trap::Pay,
            (DISPATCH, _, 0x524) if frame.regs[18] == 0 && self.cache.contains(off) => Trap::Pay,
            (DISPATCH, _, super::RETURN_TRAP)
                if self.cache.contains(off)
                    && self
                        .cache
                        .learn(pages, off as u32, frame.regs[17])
                        .is_some() =>
            {
                Trap::Linked
            }
            _ => return Trap::Application,
        };
        self.task.private_return = 1;
        trap
    }

    pub fn paid(&mut self) -> u32 {
        self.task.remaining = WORDS as u32;
        self.cache.stats.charges += 1;
        self.period
    }

    pub fn publish(
        &mut self,
        pages: &mut impl Pages,
        pc: u64,
        error: u32,
        b: &Block,
        generation: u64,
        switches: u64,
    ) -> Failure {
        if self.task.switches != switches || self.task.fetched_generation != generation {
            self.cache.stats.abandoned += 1;
        } else if error != 0 {
            return Failure {
                pc: pc.wrapping_add(4 * u64::from(b.count.min(WORDS as u32))),
                word: b.error,
                reason: 1,
            };
        } else if self.cache.publish(pages, &mut self.task, pc, b).is_none() {
            return Failure {
                pc,
                word: b.count,
                reason: 2,
            };
        }
        Failure::default()
    }
}
