// SPDX-License-Identifier: GPL-2.0
//! The fixed-address probe has a single page of variable-length spans.
//! A restart enters a canonical span. A restore row is recovery-only.
use super::runtime::Frame;

pub const PAGE: u32 = 4096;
pub const CAP: usize = 64;
pub const LINEAR: u8 = 0;
pub const EXPAND: u8 = 1;
pub const RESTORE: u8 = 2;
const DISPATCH: u64 = 2 * PAGE as u64;
const PROGRESS: u64 = DISPATCH + 12;
const FETCH: u64 = DISPATCH + 16;
const BAD_PC: u64 = DISPATCH + 20;

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Row {
    pub start: u16,
    pub end: u16,
    pub pc: u16,
    pub kind: u8,
    pub reg: u8,
}

impl Row {
    pub fn bytes(self) -> [u8; 8] {
        let [a, b] = self.start.to_le_bytes();
        let [c, d] = self.end.to_le_bytes();
        let [e, f] = self.pc.to_le_bytes();
        [a, b, c, d, e, f, self.kind, self.reg]
    }

    fn logical_end(self) -> u32 {
        let len = if self.kind == LINEAR {
            self.end.saturating_sub(self.start)
        } else {
            4
        };
        u32::from(self.pc) + u32::from(len)
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct Map {
    pub count: u32,
    pub rows: [Row; CAP],
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Recovered {
    pc: u64,
    spill: u32,
}

#[repr(C)]
pub struct Probe {
    base: u64,
    x16: u64,
    logical_pc: u64,
    charges: u64,
    redirects: u64,
    in_cache: u32,
    map: Map,
}

#[repr(u32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Gate {
    Application,
    Invalid,
    Payment,
    Read,
    ReadFault,
}

const _: () = {
    assert!(core::mem::size_of::<Row>() == 8);
    assert!(core::mem::size_of::<Map>() == 4 + 8 * CAP);
    assert!(core::mem::offset_of!(Probe, map) == 44);
    assert!(core::mem::size_of::<Probe>() == 560);
};

impl Map {
    /// Bound the user copy before narrowing the prctl arguments.
    pub fn row_count(count: u64, reserved: u64) -> Option<u32> {
        (reserved == 0 && (1..=CAP as u64).contains(&count)).then_some(count as u32)
    }

    fn spans(&self) -> &[Row] {
        self.rows.get(..self.count as usize).unwrap_or_default()
    }

    // Rows cover the physical page exactly once. Logical intervals may
    // have gaps, but every spill must name a real continuation.
    pub fn valid(&self) -> bool {
        let (mut next, mut logical) = (0, 0);
        for &r in self.spans() {
            if r.start != next
                || r.start >= r.end
                || u32::from(r.end) > PAGE
                || (r.end | r.pc) & 3 != 0
                || u32::from(r.pc) >= PAGE
            {
                return false;
            }
            next = r.end;
            match r.kind {
                RESTORE if matches!(r.reg, 0..=15 | 18..=30) => {}
                LINEAR | EXPAND if r.reg == 0 && u32::from(r.pc) >= logical => {
                    logical = r.logical_end();
                    if logical > PAGE {
                        return false;
                    }
                }
                _ => return false,
            }
        }
        u32::from(next) == PAGE
            && self.dispatch(0).is_some()
            && self
                .spans()
                .iter()
                .all(|r| r.kind != RESTORE || self.dispatch(u64::from(r.pc)).is_some())
    }

    pub fn dispatch(&self, pc: u64) -> Option<u32> {
        if pc & 3 != 0 || pc >= u64::from(PAGE) {
            return None;
        }
        let pc = pc as u32;
        let row = self
            .spans()
            .iter()
            .find(|r| r.kind != RESTORE && (u32::from(r.pc)..r.logical_end()).contains(&pc))?;
        Some(u32::from(row.start) + pc - u32::from(row.pc))
    }

    fn recover(&self, base: u64, physical: u64, logical: u64, next: u64) -> Recovered {
        let off = physical.wrapping_sub(base);
        let mut result = Recovered { pc: 0, spill: 31 };
        if off & 3 != 0 {
            return result;
        }
        if off == DISPATCH || off == DISPATCH + 4 {
            // X16 can be on either side of the dispatcher ADD.
            result.pc = logical;
        } else if (u64::from(PAGE)..DISPATCH).contains(&off) {
            let local = (off - u64::from(PAGE)) as u16;
            if let Some(row) = self
                .spans()
                .iter()
                .find(|r| (r.start..r.end).contains(&local))
            {
                result.pc = base.wrapping_add(u64::from(row.pc));
                if row.kind == LINEAR {
                    result.pc = result.pc.wrapping_add(u64::from(local - row.start));
                } else if row.kind == RESTORE {
                    result.spill = u32::from(row.reg);
                }
            }
        } else if matches!(off.wrapping_sub(DISPATCH), 8 | 12 | 16) {
            // The syscall, payment and fetch gates haven't committed yet.
            let rel = next.wrapping_sub(base);
            if rel >= 4 && self.dispatch(rel - 4).is_some() {
                result.pc = next.wrapping_sub(4);
            }
        }
        result
    }
}

impl Probe {
    /// The last instruction is the terminal SVC at BAD_PC. Linux must
    /// verify that this whole span lies in one executable mapping.
    pub fn image_span(entry: u64) -> Option<u32> {
        let length = BAD_PC + 4;
        if entry == 0 || entry & 3 != 0 {
            return None;
        }
        entry.checked_add(length).map(|_| length as u32)
    }

    pub fn install(&mut self, map: &Map) -> bool {
        if !map.valid() {
            return false;
        }
        self.map = *map;
        true
    }

    // Both exec and fork retain the private map and start fresh counters.
    pub fn start(&mut self, base: u64) {
        self.base = base;
        self.in_cache = 0;
        self.charges = 0;
        self.redirects = 0;
    }

    pub fn enter(&mut self, frame: &mut Frame) {
        if self.base == 0 {
            return;
        }
        let Some(offset) = self.map.dispatch(frame.pc.wrapping_sub(self.base)) else {
            // The fixture's terminal stub never returns to untranslated text.
            frame.pc = self.base + BAD_PC;
            return;
        };
        self.x16 = frame.regs[16];
        self.logical_pc = frame.pc;
        self.in_cache = 1;
        self.redirects = self.redirects.wrapping_add(1);
        frame.regs[16] = self.base + u64::from(offset);
        frame.pc = self.base + DISPATCH;
    }

    pub fn recover(&mut self, frame: &mut Frame) {
        if self.in_cache == 0 {
            return;
        }
        let r = self
            .map
            .recover(self.base, frame.pc, self.logical_pc, frame.regs[17]);
        let spill = frame.regs[16];
        if let Some(dst) = frame.regs.get_mut(r.spill as usize) {
            *dst = spill;
        }
        self.leave(frame, r.pc);
    }

    fn leave(&mut self, frame: &mut Frame, pc: u64) {
        frame.pc = pc;
        frame.regs[16] = self.x16;
        self.in_cache = 0;
    }

    // Linux may rewind a syscall by four bytes. Both the logical successor
    // and the rewound instruction must name valid application entries.
    fn complete(&mut self, frame: &mut Frame) -> bool {
        let next = frame.regs[17];
        let rel = next.wrapping_sub(self.base);
        if rel < 4 || self.map.dispatch(rel).is_none() || self.map.dispatch(rel - 4).is_none() {
            return false;
        }
        self.leave(frame, next);
        true
    }

    pub fn syscall(&mut self, frame: &mut Frame) -> bool {
        // SVC advances the PC to the next instruction, the progress gate.
        self.base == 0
            || (self.in_cache != 0
                && frame.pc.wrapping_sub(self.base) == PROGRESS
                && self.complete(frame))
    }

    pub fn breakpoint(&mut self, frame: &mut Frame, immediate: u32) -> Gate {
        let gate = match (self.in_cache, frame.pc.wrapping_sub(self.base), immediate) {
            (1, PROGRESS, 0x510) => Gate::Payment,
            (1, FETCH, 0x511) if frame.regs[0] & 3 != 0 => Gate::ReadFault,
            (1, FETCH, 0x511) => Gate::Read,
            _ => return Gate::Application,
        };
        if !self.complete(frame) {
            return Gate::Invalid;
        }
        if gate == Gate::Payment {
            self.charges = self.charges.wrapping_add(1);
        }
        gate
    }
}

#[cfg(test)]
mod tests;
