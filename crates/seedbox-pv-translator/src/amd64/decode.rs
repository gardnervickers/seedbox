// SPDX-License-Identifier: GPL-2.0
//! Structural decoder for 64-bit user code. Decode only fields needed for
//! relocation and control flow. The processor still validates the operands,
//! feature bits and mandatory prefixes of ordinary instructions. In particular
//! a vector opcode with the same low byte as a branch is never a branch.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// The next page is needed only when the first instruction returns this.
    Truncated,
    /// More than 15 bytes, including prefixes. Long mode raises #GP.
    TooLong,
    /// A transition outside the PV long-mode ABI.
    Unsupported,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Op {
    Copy,
    Serialize,
    Jump(i32),
    Call(i32),
    Condition(u8, i32),
    Loop(u8, i8),
    Indirect { call: bool },
    Return(u16),
    InterruptReturn,
    Syscall,
    Breakpoint,
    Invalid,
    Random { register: u8, width: u8 },
    Timestamp { auxiliary: bool },
    ProcessorId { register: u8 },
    MonitorHint,
    Repeat { compare: bool, equal: bool },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Instruction<'a> {
    pub bytes: &'a [u8],
    pub op: Op,
    pub address32: bool,
    /// Offset of ModRM, or zero when absent.
    pub modrm: u8,
    /// Effective REX byte, zero if absent or superseded by a legacy prefix.
    pub rex: u8,
    pub(crate) prefixes: u8,
    pub(crate) vector: u8,
}

impl Instruction<'_> {
    pub fn relative(&self) -> bool {
        self.modrm != 0
            && self
                .bytes
                .get(self.modrm as usize)
                .is_some_and(|b| b & 0xc7 == 5)
    }
}

struct Cursor<'a> {
    input: &'a [u8],
    pos: u8,
}

impl Cursor<'_> {
    fn skip(&mut self, size: u8) -> Result<(), Error> {
        let end = self.pos + size;
        if end > 15 {
            return Err(Error::TooLong);
        }
        if end as usize > self.input.len() {
            return Err(Error::Truncated);
        }
        self.pos = end;
        Ok(())
    }

    fn byte(&mut self) -> Result<u8, Error> {
        let index = self.pos;
        self.skip(1)?;
        self.input
            .get(index as usize)
            .copied()
            .ok_or(Error::Truncated)
    }

    fn displacement(&mut self) -> Result<i32, Error> {
        let start = self.pos as usize;
        self.skip(4)?;
        let field = self
            .input
            .get(start..)
            .and_then(<[u8]>::first_chunk::<4>)
            .ok_or(Error::Truncated)?;
        Ok(i32::from_le_bytes(*field))
    }

    fn addressing(&mut self, m: u8) -> Result<(), Error> {
        let mode = m >> 6;
        if mode == 3 {
            return Ok(());
        }
        let base = if m & 7 == 4 { self.byte()? & 7 } else { m & 7 };
        self.skip(match mode {
            0 if base == 5 => 4,
            1 => 1,
            2 => 4,
            _ => 0,
        })
    }
}

// Ordinary legacy opcodes with no ModRM. Control transfers have their
// operands consumed separately. The short ALU pairs repeat every eight bytes.
fn has_modrm(map: u8, op: u8, vector: bool) -> bool {
    match map {
        0 => {
            matches!(op, 0x63 | 0x69 | 0x6b | 0x80..=0x8f | 0xc0..=0xc1 | 0xc6..=0xc7 |
                     0xd0..=0xd3 | 0xd8..=0xdf | 0xf6..=0xf7 | 0xfe..=0xff)
                || op < 0x40 && op & 7 <= 3
        }
        1 if vector => op != 0x77,
        1 => !matches!(op, 0x05..=0x09 | 0x0b | 0x0e | 0x30..=0x37 | 0x77 | 0x80..=0x8f |
                           0xa0..=0xa2 | 0xa8..=0xaa | 0xc8..=0xcf),
        _ => true,
    }
}

fn immediate(map: u8, op: u8, m: u8, operand: u8, address32: bool, mandatory: u8) -> u8 {
    let word = operand.min(4);
    match map {
        0 => match op {
            0x04..=0x3c if op & 7 == 4 => 1,
            0x05..=0x3d if op & 7 == 5 => word,
            0x68 | 0x69 | 0x81 | 0xa9 | 0xc7 => word,
            0x6a
            | 0x6b
            | 0x80
            | 0x82
            | 0x83
            | 0xa8
            | 0xb0..=0xb7
            | 0xc0
            | 0xc1
            | 0xc6
            | 0xd4
            | 0xd5
            | 0xe4..=0xe7 => 1,
            0xa0..=0xa3 => {
                if address32 {
                    4
                } else {
                    8
                }
            }
            0xb8..=0xbf => operand,
            0xc8 => 3,
            0xf6 if m & 0x38 <= 8 => 1,
            0xf7 if m & 0x38 <= 8 => word,
            _ => 0,
        },
        1 => match op {
            0x0f | 0x70..=0x73 | 0xa4 | 0xac | 0xba | 0xc2 | 0xc4..=0xc6 => 1,
            // SSE4a EXTRQ / INSERTQ with immediate length and offset.
            0x78 if matches!(mandatory, 0x66 | 0xf2) => 2,
            _ => 0,
        },
        3 => 1,
        // AVX-512 FP16 VCMPPH / VCMPSH.
        5 if op == 0xc2 => 1,
        _ => 0,
    }
}

/// Decode the first instruction. Never inspect an operand in a following
/// instruction, even for the prefix-heavy NOPs used for function alignment.
pub fn decode(input: &[u8]) -> Result<Instruction<'_>, Error> {
    let mut cursor = Cursor { input, pos: 0 };
    let (mut address32, mut short, mut lock) = (false, false, false);
    let (mut rep, mut rex) = (0, 0);
    let mut op = loop {
        let b = cursor.byte()?;
        match b {
            0x66 => short = true,
            0x67 => address32 = true,
            0xf0 => lock = true,
            0xf2 | 0xf3 => rep = b,
            0x26 | 0x2e | 0x36 | 0x3e | 0x64 | 0x65 => (),
            0x40..=0x4f => {
                rex = b;
                continue;
            }
            _ => break b,
        }
        rex = 0;
    };
    let prefixes = cursor.pos - 1;
    let mut vector = 0;
    let map = match op {
        0x0f => {
            op = cursor.byte()?;
            if op == 0x38 || op == 0x3a {
                let map = if op == 0x38 { 2 } else { 3 };
                op = cursor.byte()?;
                map
            } else {
                1
            }
        }
        0x62 | 0xc4 | 0xc5 => {
            vector = match op {
                0xc5 => 2,
                0xc4 => 3,
                _ => 4,
            };
            let selector = cursor.byte()?;
            let map = match vector {
                2 => 1,
                3 => selector & 31,
                _ => selector & 7,
            };
            cursor.skip(vector - 2)?;
            op = cursor.byte()?;
            // New maps can change both the length and control-flow rules.
            if !(1..=3).contains(&map) && !(vector == 4 && matches!(map, 5 | 6)) {
                return Err(Error::Unsupported);
            }
            map
        }
        _ => 0,
    };
    let operand = if rex & 8 != 0 {
        8
    } else if short {
        2
    } else {
        4
    };
    let mut modrm = 0;
    let mut m = 0;
    // AMD XOP, not a POP memory operand. The guest is offered no XOP, LWP,
    // FMA4 or TBM, so the instruction must fault as it does on a processor
    // without them. The byte read as ModRM is the XOP map selector; the
    // operands after it are never decoded, because the faulting form that
    // replaces the instruction also ends the slot.
    let mut xop = false;
    if has_modrm(map, op, vector != 0) {
        let pos = cursor.pos;
        m = cursor.byte()?;
        xop = map == 0 && op == 0x8f && m & 31 >= 8;
        // MOV to/from control and debug registers ignores ModRM.mod and has no
        // memory addressing mode, so leave `modrm` zero to avoid RIP-relative
        // classification. Same for XOP's map selector byte.
        if !xop && !(map == 1 && vector == 0 && matches!(op, 0x20..=0x23)) {
            modrm = pos;
            cursor.addressing(m)?;
        }
    }
    let group = (m >> 3) & 7;
    let effect = match (map, op) {
        _ if xop => Op::Invalid,
        _ if vector != 0 => {
            cursor.skip(immediate(map, op, m, operand, address32, 0))?;
            Op::Copy
        }
        (0, 0x70..=0x7f) => Op::Condition(op & 15, i32::from(cursor.byte()? as i8)),
        (1, 0x80..=0x8f) => Op::Condition(op & 15, cursor.displacement()?),
        (0, 0xe0..=0xe3) => Op::Loop(op, cursor.byte()? as i8),
        (0, 0xe8) => Op::Call(cursor.displacement()?),
        (0, 0xe9) => Op::Jump(cursor.displacement()?),
        (0, 0xeb) => Op::Jump(i32::from(cursor.byte()? as i8)),
        (0, 0xff) if group == 2 || group == 4 => Op::Indirect { call: group == 2 },
        (0, 0xff) if group == 3 || group == 5 => return Err(Error::Unsupported),
        (0, 0xc3) => Op::Return(0),
        (0, 0xc2) => Op::Return(u16::from_le_bytes([cursor.byte()?, cursor.byte()?])),
        // A program returns to its own code segment with IRETQ to load RIP,
        // RFLAGS and RSP at once. REX.W overrides an operand-size prefix.
        // The narrower IRETs truncate RIP and RSP, which a 64-bit program
        // cannot use, and a far return has no use but a second code segment.
        // SYSENTER, SYSEXIT and SYSRET are copied instead: SYSENTER_CS is
        // invalid without CONFIG_IA32_EMULATION and the ring-0 pair faults at
        // CPL3, so the processor raises the same #GP it raises natively.
        (0, 0xcf) if operand == 8 => Op::InterruptReturn,
        (0, 0xca | 0xcb | 0xcf) => return Err(Error::Unsupported),
        // Vector 0x80 has no gate either, so INT 0x80 is an ordinary INT n.
        (0, 0xcd) => match cursor.byte()? {
            3 => Op::Breakpoint,
            _ => Op::Copy,
        },
        (0, 0xcc) => Op::Breakpoint,
        (1, 0x05) => Op::Syscall,
        // CPUID and SERIALIZE can publish writes to the following code.
        (1, 0xa2) => Op::Serialize,
        (1, 0x01) if m == 0xe8 => Op::Serialize,
        (1, 0x31) => Op::Timestamp { auxiliary: false },
        (1, 0x01) if m == 0xf9 => Op::Timestamp { auxiliary: true },
        (1, 0xc7) if m >= 0xf0 => {
            if group == 7 && rep == 0xf3 {
                // RDPID reads the virtual CPU's TSC_AUX, as does RDTSCP.
                // Both Intel SDM and AMD APM ignore 66H on RDPID.
                Op::ProcessorId {
                    register: (m & 7) | ((rex & 1) << 3),
                }
            } else if rep == 0 {
                Op::Random {
                    register: (m & 7) | ((rex & 1) << 3),
                    width: operand,
                }
            } else {
                Op::Invalid
            }
        }
        // With CR4.PCE clear, ordinary RDPMC raises #GP in user mode.
        // No host performance counter is accessible to the PV guest.
        (1, 0x33) => Op::Copy,
        // User-mode MONITORX/MWAITX complete without waiting on the host clock.
        // Privileged MONITOR/MWAIT stay Op::Copy so they raise #GP in user mode.
        (1, 0x01) if matches!(m, 0xfa | 0xfb) => Op::MonitorHint,
        // UD2, RDPRU, the WAITPKG instructions and the remaining
        // transactional pair are unavailable. A processor without RTM
        // raises #UD for all four transactional forms.
        (1, 0x0b) => Op::Invalid,
        (1, 0x01) if matches!(m, 0xd5 | 0xd6) => Op::Invalid,
        (1, 0x01) if m == 0xfd => Op::Invalid,
        (1, 0xae) if m & 0xf8 == 0xf0 && (short || rep != 0) => Op::Invalid,
        // XABORT and XBEGIN need RTM, which guest CPUID does not advertise
        // and no deterministic transaction can provide.
        (0, 0xc6) if m == 0xf8 => {
            cursor.skip(1)?;
            Op::Invalid
        }
        (0, 0xc7) if m == 0xf8 => {
            // REX.W overrides the operand-size prefix: the displacement is
            // 16-bit only for the operand size the prefixes actually select.
            cursor.skip(if operand == 2 { 2 } else { 4 })?;
            Op::Invalid
        }
        (0, 0xa4..=0xa7 | 0xaa..=0xaf) if rep != 0 => Op::Repeat {
            compare: matches!(op, 0xa6 | 0xa7 | 0xae | 0xaf),
            equal: rep == 0xf3,
        },
        _ => {
            let mandatory = if rep != 0 {
                rep
            } else if short {
                0x66
            } else {
                0
            };
            cursor.skip(immediate(map, op, m, operand, address32, mandatory))?;
            Op::Copy
        }
    };
    Ok(Instruction {
        bytes: input.get(..cursor.pos as usize).ok_or(Error::Truncated)?,
        op: if lock && effect != Op::Copy {
            Op::Invalid
        } else {
            effect
        },
        address32,
        modrm,
        rex,
        prefixes,
        vector,
    })
}

#[cfg(test)]
mod tests;
