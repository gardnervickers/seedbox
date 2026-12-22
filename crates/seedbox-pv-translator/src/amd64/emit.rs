// SPDX-License-Identifier: GPL-2.0
//! One half-kilobyte object contains the source, executable bytes, both
//! destinations and the recovery recipe for each instruction boundary.
//! No generated instruction uses the application red zone for scratch.
use super::decode::{decode, Error, Instruction, Op};
use super::{Control, INSTRUCTIONS};

pub const SOURCE: usize = 96;
pub const SIZE: usize = 512;
const CODE: usize = 224;
const ROWS: usize = 36;
pub const ENTRY: usize = core::mem::offset_of!(Slot, code);
const LITERAL: usize = core::mem::offset_of!(Slot, literal);
const SAVE: usize = core::mem::offset_of!(Control, saved);
const TARGET: usize = core::mem::offset_of!(Control, target);
const CREDIT: usize = core::mem::offset_of!(Control, credits);
const POPPED: usize = core::mem::offset_of!(Control, popped);

/// Only integers appear on the pinned pages. Every bit pattern is valid.
#[repr(C)]
pub struct Slot {
    pub pc: u64,
    pub destinations: [u64; 2],
    literal: u64,
    pub allowance: u8,
    pub stable: u8,
    pub source_len: u8,
    pub body: u8,
    pub length: u8,
    count: u8,
    pub repeat: u8,
    pub register: u8,
    pub width: u8,
    reserved: u8,
    pub chain: u16,
    padding: [u8; 4],
    pub source: [u8; SOURCE],
    rows: [Row; ROWS],
    pub code: [u8; CODE],
}

const _: () = assert!(core::mem::size_of::<Slot>() == SIZE);

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Row {
    pub at: u8,
    pub offset: u8,
    pub left: u8,
    pub how: u8,
}

/// A nonzero register number plus one names the value in the save slot.
pub const ORIGINAL: u8 = 0;
pub const FIRST: u8 = 17;
pub const SECOND: u8 = 18;
pub const INDIRECT: u8 = 19;
pub const SYSCALL: u8 = 20;
pub const BREAKPOINT: u8 = 21;
pub const RANDOM: u8 = 22;
pub const RDTSC: u8 = 23;
pub const RDTSCP: u8 = 24;
pub const STRING: u8 = 25;
pub const STRING_DONE: u8 = 26;
pub const PAY: u8 = 27;
pub const INTERRUPT_RETURN: u8 = 28;
pub const REP: u8 = 1;
pub const ADDRESS32: u8 = 2;
pub const COMPARE: u8 = 4;
pub const EQUAL: u8 = 8;

impl Slot {
    pub const EMPTY: Self = Self {
        pc: 0,
        destinations: [0; 2],
        literal: 0,
        allowance: 0,
        stable: 0,
        source_len: 0,
        body: 0,
        length: 0,
        count: 0,
        repeat: 0,
        register: 0,
        width: 0,
        reserved: 0,
        chain: 0,
        padding: [0; 4],
        source: [0; SOURCE],
        rows: [Row {
            at: 0,
            offset: 0,
            left: 0,
            how: 0,
        }; ROWS],
        code: [0; CODE],
    };

    pub fn row(&self, at: u8) -> Option<Row> {
        if at >= self.length {
            return None;
        }
        self.rows
            .get(..self.count as usize)?
            .iter()
            .rev()
            .find(|r| r.at <= at)
            .copied()
    }

    /// A link can only replace a private five-byte exit that is still a trap.
    /// A sibling thread of the same address space can link the same exit
    /// first, and counting that edge twice would overstate the statistics.
    /// The caller has already checked the destination's lifetime and the
    /// credit phase.
    pub fn link(&mut self, at: u8, displacement: i32) -> Option<()> {
        if !matches!(self.row(at)?, Row { at: a, how: FIRST | SECOND, .. } if a == at) {
            return None;
        }
        let bytes = self.code.get_mut(at as usize..)?.first_chunk_mut::<5>()?;
        if bytes[0] != 0xcc {
            return None;
        }
        bytes[0] = 0xe9;
        bytes[1..].copy_from_slice(&displacement.to_le_bytes());
        Some(())
    }

    /// Compile at least one instruction, stopping before a speculative fault,
    /// an instruction spanning the source window or an internal size limit.
    /// Only the initial incomplete instruction can request another page.
    pub fn compile(
        &mut self,
        pc: u64,
        allowance: u8,
        address: u64,
        control: u64,
        input: &[u8],
    ) -> Result<(), Error> {
        if !(1..=INSTRUCTIONS).contains(&allowance) {
            return Err(Error::Unsupported);
        }
        *self = Self::EMPTY;
        self.pc = pc;
        self.allowance = allowance;
        let mut e = Writer {
            slot: self,
            address,
            control,
            left: allowance,
        };
        if allowance == INSTRUCTIONS {
            e.meter().ok_or(Error::Unsupported)?;
        }
        e.slot.body = e.slot.length;
        while e.left != 0 {
            let start = usize::from(e.slot.source_len);
            // Allow one maximal rewrite and an exit. A physical boundary
            // resumes with the remaining allowance, without another debit.
            if start >= input.len()
                || start >= SOURCE
                || usize::from(e.slot.count) + 10 > ROWS
                || usize::from(e.slot.length) + 80 > CODE
            {
                break;
            }
            let ins = match decode(input.get(start..).ok_or(Error::Truncated)?) {
                Ok(i) => i,
                Err(err) if start == 0 => return Err(err),
                Err(_) => break,
            };
            if start + ins.bytes.len() > SOURCE || start != 0 && matches!(ins.op, Op::Repeat { .. })
            {
                break;
            }
            let done = e.instruction(ins).ok_or(Error::Unsupported)?;
            e.slot
                .source
                .get_mut(start..start + ins.bytes.len())
                .ok_or(Error::Unsupported)?
                .copy_from_slice(ins.bytes);
            e.slot.source_len += ins.bytes.len() as u8;
            e.left -= 1;
            if done {
                return Ok(());
            }
        }
        if e.slot.source_len == 0 {
            return Err(Error::Truncated);
        }
        e.edge(FIRST, pc.wrapping_add(u64::from(e.slot.source_len)), e.left)
            .ok_or(Error::Unsupported)
    }
}

struct Writer<'a> {
    slot: &'a mut Slot,
    address: u64,
    control: u64,
    left: u8,
}

impl Writer<'_> {
    fn ip(&self) -> u64 {
        self.address + ENTRY as u64 + u64::from(self.slot.length)
    }

    fn bytes(&mut self, data: &[u8]) -> Option<()> {
        let start = usize::from(self.slot.length);
        self.slot
            .code
            .get_mut(start..start + data.len())?
            .copy_from_slice(data);
        self.slot.length += data.len() as u8;
        Some(())
    }

    fn mark(&mut self, how: u8, offset: u8, left: u8) -> Option<()> {
        *self.slot.rows.get_mut(usize::from(self.slot.count))? = Row {
            at: self.slot.length,
            offset,
            left,
            how,
        };
        self.slot.count += 1;
        Some(())
    }

    fn row(&mut self, how: u8) -> Option<()> {
        self.mark(how, self.slot.source_len, self.left)
    }

    fn relative(&mut self, bytes: &[u8], target: u64) -> Option<()> {
        self.bytes(bytes)?;
        let disp = i32::try_from(target.wrapping_sub(self.ip() + 4) as i64).ok()?;
        self.bytes(&disp.to_le_bytes())
    }

    fn spill(&mut self, reg: u8, load: bool, slot: usize) -> Option<()> {
        let rex = 0x48 | ((reg & 8) >> 1);
        let op = if load { 0x8b } else { 0x89 };
        self.relative(&[rex, op, 5 | ((reg & 7) << 3)], self.control + slot as u64)
    }

    fn absolute(&mut self, reg: u8, value: u64) -> Option<()> {
        self.bytes(&[0x48, 0xb8 + reg])?;
        self.bytes(&value.to_le_bytes())
    }

    // LEA and JRCXZ leave every application flag intact. The store commits
    // the debit. Recovery on either side of it knows whether RCX was borrowed
    // and whether zero means an outstanding payment.
    fn meter(&mut self) -> Option<()> {
        self.mark(ORIGINAL, 0, 0)?;
        self.spill(1, false, SAVE)?;
        self.mark(2, 0, 0)?;
        self.relative(&[0x8b, 0x0d], self.control + CREDIT as u64)?;
        self.bytes(&[0x8d, 0x49, 0xff])?;
        self.relative(&[0x89, 0x0d], self.control + CREDIT as u64)?;
        self.row(2)?;
        self.bytes(&[0xe3, 2, 0xeb, 1])?;
        self.row(PAY)?;
        self.bytes(&[0xcc])?;
        self.row(2)?;
        self.spill(1, true, SAVE)
    }

    fn edge(&mut self, how: u8, dest: u64, left: u8) -> Option<()> {
        self.slot.destinations[usize::from(how == SECOND)] = dest;
        self.mark(how, self.slot.source_len, left)?;
        self.bytes(&[0xcc; 5])
    }

    fn push_return(&mut self, next: u64) -> Option<()> {
        self.slot.literal = next;
        self.relative(&[0xff, 0x35], self.address + LITERAL as u64)
    }

    fn instruction(&mut self, ins: Instruction<'_>) -> Option<bool> {
        let next = self
            .slot
            .pc
            .wrapping_add(u64::from(self.slot.source_len) + ins.bytes.len() as u64);
        match ins.op {
            Op::Copy => {
                self.row(ORIGINAL)?;
                if ins.relative() {
                    self.relocate(ins, next)?;
                } else {
                    self.bytes(ins.bytes)?;
                }
                return Some(false);
            }
            Op::Serialize => {
                // End the physical slot only. If the source is mutable,
                // refetch the successor after serialization has retired.
                self.row(ORIGINAL)?;
                self.bytes(ins.bytes)?;
                self.edge(FIRST, next, self.left - 1)?;
            }
            Op::Jump(d) | Op::Call(d) => {
                if matches!(ins.op, Op::Call(_)) {
                    self.row(ORIGINAL)?;
                    self.push_return(next)?;
                }
                self.edge(FIRST, next.wrapping_add_signed(i64::from(d)), 0)?;
            }
            Op::Condition(cc, d) => {
                self.row(ORIGINAL)?;
                self.bytes(&[0x70 | cc, 5])?;
                self.edge(FIRST, next, 0)?;
                self.edge(SECOND, next.wrapping_add_signed(i64::from(d)), 0)?;
            }
            Op::Loop(op, d) => {
                self.row(ORIGINAL)?;
                if ins.address32 {
                    self.bytes(&[0x67])?;
                }
                self.bytes(&[op, 5])?;
                self.edge(FIRST, next, 0)?;
                self.edge(SECOND, next.wrapping_add_signed(i64::from(d)), 0)?;
            }
            Op::Return(pop) => {
                // Capture first, then commit the complete stack adjustment
                // with a single LEA. A stack fault still sees the old RSP.
                self.row(ORIGINAL)?;
                self.spill(0, false, SAVE)?;
                self.row(1)?;
                self.bytes(&[0x48, 0x8b, 0x04, 0x24])?;
                self.spill(0, false, TARGET)?;
                self.spill(0, true, SAVE)?;
                self.row(ORIGINAL)?;
                self.bytes(&[0x48, 0x8d, 0xa4, 0x24])?;
                self.bytes(&(u32::from(pop) + 8).to_le_bytes())?;
                self.mark(INDIRECT, 0, 0)?;
                self.bytes(&[0xcc])?;
            }
            Op::InterruptReturn => {
                // The pops only read the application stack, and a fault in
                // one restores RSP. The trap checks and commits all five.
                self.row(ORIGINAL)?;
                self.spill(4, false, SAVE)?;
                self.row(1 + 4)?;
                for word in 0..5 {
                    self.relative(&[0x8f, 0x05], self.control + (POPPED + word * 8) as u64)?;
                }
                self.row(INTERRUPT_RETURN)?;
                self.bytes(&[0xcc])?;
            }
            Op::Indirect { call } => {
                self.row(ORIGINAL)?;
                self.capture(ins, next)?;
                if call {
                    self.row(ORIGINAL)?;
                    self.push_return(next)?;
                }
                self.mark(INDIRECT, 0, 0)?;
                self.bytes(&[0xcc])?;
            }
            Op::Syscall => {
                self.row(SYSCALL)?;
                self.bytes(&[0x0f, 0x05])?;
            }
            Op::Breakpoint => {
                self.row(BREAKPOINT)?;
                self.bytes(&[0xcc])?;
            }
            Op::Invalid => {
                self.row(ORIGINAL)?;
                self.bytes(&[0x0f, 0x0b])?;
            }
            Op::MonitorHint => {
                self.row(ORIGINAL)?;
                self.bytes(&[0x90])?;
                return Some(false);
            }
            Op::ProcessorId { register } => {
                // MOV r32, 0 clears the high half and preserves RFLAGS.
                self.row(ORIGINAL)?;
                if register >= 8 {
                    self.bytes(&[0x41])?;
                }
                self.bytes(&[0xb8 | (register & 7), 0, 0, 0, 0])?;
                return Some(false);
            }
            Op::Timestamp { auxiliary } => {
                self.row(if auxiliary { RDTSCP } else { RDTSC })?;
                self.bytes(&[0xcc])?;
            }
            Op::Random { register, width } => {
                self.slot.register = register;
                self.slot.width = width;
                self.row(RANDOM)?;
                self.bytes(&[0xcc])?;
            }
            Op::Repeat { compare, equal } => {
                self.slot.repeat = REP
                    | (u8::from(ins.address32) * ADDRESS32)
                    | (u8::from(compare) * COMPARE)
                    | (u8::from(equal) * EQUAL);
                self.row(STRING)?;
                self.bytes(ins.bytes)?;
                self.row(STRING_DONE)?;
                self.bytes(&[0xcc])?;
            }
        }
        Some(true)
    }

    fn rip_target(ins: Instruction<'_>, next: u64) -> Option<u64> {
        let bytes = ins
            .bytes
            .get(ins.modrm as usize + 1..)?
            .first_chunk::<4>()?;
        let addr = next.wrapping_add_signed(i64::from(i32::from_le_bytes(*bytes)));
        Some(if ins.address32 {
            u64::from(addr as u32)
        } else {
            addr
        })
    }

    fn relocate(&mut self, ins: Instruction<'_>, next: u64) -> Option<()> {
        let m = ins.modrm as usize;
        let target = Self::rip_target(ins, next)?;
        let displacement = target.wrapping_sub(self.ip() + ins.bytes.len() as u64) as i64;
        let suffix = ins.bytes.get(m + 5..)?;
        if ins.address32 || i32::try_from(displacement).is_ok() {
            self.bytes(ins.bytes.get(..=m)?)?;
            self.bytes(&(displacement as i32).to_le_bytes())?;
            return self.bytes(suffix);
        }
        // The low registers need no extra prefix, which would silently
        // change AH..BH. Avoid both explicit operands, VEX.vvvv and the
        // implicit accumulator, count and double-width arithmetic registers.
        let modrm = *ins.bytes.get(m)?;
        let prefix = ins.prefixes as usize;
        let vvvv = if ins.vector == 0 {
            15
        } else {
            let v = *ins
                .bytes
                .get(prefix + if ins.vector == 2 { 1 } else { 2 })?;
            (!v >> 3) & 15
        };
        let reg = [6, 7, 3]
            .into_iter()
            .find(|&r| r != (modrm >> 3) & 7 && r != vvvv)?;
        self.spill(reg, false, SAVE)?;
        self.row(1 + reg)?;
        self.absolute(reg, target)?;
        for (index, &b) in ins.bytes.get(..m)?.iter().enumerate() {
            let b = if ins.vector >= 3 && index == prefix + 1 {
                b | 0x20 // inverted VEX.B
            } else if ins.vector == 0 && ins.rex != 0 && index + 1 == prefix {
                b & !1
            } else {
                b
            };
            self.bytes(&[b])?;
        }
        self.bytes(&[(modrm & 0x38) | reg])?;
        self.bytes(suffix)?;
        // The instruction (possibly a store) has committed. Restore only
        // scratch if interrupted here, and resume at its successor.
        self.mark(
            1 + reg,
            self.slot.source_len + ins.bytes.len() as u8,
            self.left - 1,
        )?;
        self.spill(reg, true, SAVE)
    }

    /// Resolve the entire operand before pushing. This includes CALL RSP,
    /// CALL [RSP+disp], and memory operands relative to the application PC.
    fn capture(&mut self, ins: Instruction<'_>, next: u64) -> Option<()> {
        let at = ins.modrm as usize;
        let m = *ins.bytes.get(at)?;
        if m >= 0xc0 {
            return self.spill((m & 7) | ((ins.rex & 1) << 3), false, TARGET);
        }
        self.spill(0, false, SAVE)?;
        self.row(1)?;
        if ins.relative() {
            self.absolute(0, Self::rip_target(ins, next)?)?;
        }
        let prefixes = ins.bytes.get(..usize::from(ins.prefixes))?;
        if let Some(&seg) = prefixes.iter().rev().find(|&&b| matches!(b, 0x64 | 0x65)) {
            self.bytes(&[seg])?;
        }
        if ins.relative() {
            self.bytes(&[0x48, 0x8b, 0x00])?;
        } else {
            if ins.address32 {
                self.bytes(&[0x67])?;
            }
            self.bytes(&[0x48 | (ins.rex & 3), 0x8b, m & !0x38])?;
            self.bytes(ins.bytes.get(at + 1..)?)?;
        }
        self.spill(0, false, TARGET)?;
        self.spill(0, true, SAVE)
    }
}

#[cfg(test)]
mod tests;
