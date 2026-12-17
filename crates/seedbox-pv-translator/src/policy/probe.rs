// SPDX-License-Identifier: GPL-2.0
//! The fixed-address probe has a single page of variable-length spans.
//! A restart enters a canonical span. A restore row is recovery-only.

pub const PAGE: u32 = 4096;
pub const CAP: usize = 64;
pub const LINEAR: u8 = 0;
pub const EXPAND: u8 = 1;
pub const RESTORE: u8 = 2;
const DISPATCH: u64 = 2 * PAGE as u64;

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
pub struct Map {
    pub count: u32,
    pub rows: [Row; CAP],
}

#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Recovered {
    pub pc: u64,
    pub spill: u32,
}

const _: () = {
    assert!(core::mem::size_of::<Row>() == 8);
    assert!(core::mem::size_of::<Map>() == 4 + 8 * CAP);
    assert!(core::mem::size_of::<Recovered>() == 16);
};

impl Map {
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

    pub fn recover(&self, base: u64, physical: u64, logical: u64, next: u64) -> Recovered {
        let off = physical.wrapping_sub(base);
        let mut result = Recovered { pc: 0, spill: 31 };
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
            result.pc = next.wrapping_sub(4);
        }
        result
    }
}

#[cfg(test)]
mod tests;
