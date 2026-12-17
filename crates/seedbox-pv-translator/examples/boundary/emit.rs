//! A bounded test emitter for one contiguous fragment in the probe ELF.
//! Addresses here are offsets from the page-aligned ELF entry. The two
//! fixture pages are adjacent, so the same offsets work after exec.
use seedbox_pv_translator::aarch64::{decode, Indirect, Op, Relative};

pub const PAGE: u32 = 4096;
pub const CAP: usize = 64;
const SCRATCH: u32 = (1 << 16) | (1 << 17);

#[derive(Clone, Copy)]
pub struct Layout {
    pub source: u32,
    pub done: u32,
    pub table: u32,
    pub syscall: u32,
    pub bad_pc: u32,
}

pub struct Output {
    pub code: Vec<u32>,
    pub rows: Vec<Row>,
    pub targets: [u32; CAP],
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Recovery {
    Linear,
    Expand,
    RestoreLink,
}
use Recovery::*;

pub struct Row {
    start: u16,
    end: u16,
    pc: u16,
    recovery: Recovery,
}

impl Row {
    // The private sb_row layout from boundary.h, without a pointer cast.
    pub fn bytes(&self) -> [u8; 8] {
        let [a, b] = self.start.to_le_bytes();
        let [c, d] = self.end.to_le_bytes();
        let [e, f] = self.pc.to_le_bytes();
        let (kind, reg) = match self.recovery {
            Linear => (0, 0),
            Expand => (1, 0),
            RestoreLink => (2, 30),
        };
        [a, b, c, d, e, f, kind, reg]
    }
}

impl Output {
    fn row(&mut self, start: u32, end: u32, pc: u32, recovery: Recovery) {
        // The kernel takes offsets within each page, not ELF addresses.
        let start = (start - PAGE) as u16;
        let end = (end - PAGE) as u16;
        let pc = pc as u16;
        if let Some(prev) = self.rows.last_mut() {
            if recovery == Linear
                && prev.recovery == Linear
                && prev.end == start
                && prev.pc + (start - prev.start) == pc
            {
                prev.end = end;
                return;
            }
        }
        self.rows.push(Row {
            start,
            end,
            pc,
            recovery,
        });
    }
}

fn displacement(pc: u32, dest: u64, bits: u32, scale: u32) -> Result<u32, &'static str> {
    let delta = i128::from(dest) - i128::from(pc);
    let units = delta >> scale;
    let limit = 1i128 << (bits - 1);
    if (units << scale) != delta || !(-limit..limit).contains(&units) {
        return Err("unrepresentable displacement");
    }
    Ok((units as u32) & ((1 << bits) - 1))
}

fn address(rd: u32, pc: u32, dest: u64, page: bool) -> Result<u32, &'static str> {
    let (op, base, shift) = if page {
        (0x9000_0000, pc & !4095, 12)
    } else {
        (0x1000_0000, pc, 0)
    };
    let imm = displacement(base, dest, 21, shift)?;
    Ok(op | ((imm & 3) << 29) | ((imm >> 2) << 5) | rd)
}

fn branch(word: u32, pc: u32, dest: u32, bits: u32) -> Result<u32, &'static str> {
    let shift = if bits == 26 { 0 } else { 5 };
    let keep = !(((1 << bits) - 1) << shift);
    Ok((word & keep) | (displacement(pc, dest.into(), bits, 2)? << shift))
}

// No flag changes. Resolve the original target into X17 before modifying LR,
// including BLR X30. Out-of-fragment or unaligned targets terminate the probe.
fn indirect(code: &mut Vec<u32>, layout: Layout, pc: u32, rn: u8) -> Result<(), &'static str> {
    code.extend([
        address(16, pc, layout.source.into(), false)?,
        0xcb10_0010 | (u32::from(rn) << 5), // sub x16, Xn, x16
        branch(0x3700_0010, pc + 8, layout.bad_pc, 14)?, // tbnz x16, #0
        branch(0x3708_0010, pc + 12, layout.bad_pc, 14)?, // tbnz x16, #1
        0xd348_fe11,                        // lsr x17, x16, #8 (64 words)
        branch(0xb500_0011, pc + 20, layout.bad_pc, 19)?, // cbnz x17
        address(17, pc + 24, layout.table.into(), false)?,
        0xb870_6a30, // ldr w16, [x17, x16]
        address(17, pc + 32, 0, false)?,
        0x8b10_0231, // add x17, x17, x16
    ]);
    Ok(())
}

pub fn translate(layout: Layout, source: &[u8]) -> Result<Output, &'static str> {
    let (words, remainder) = source.as_chunks::<4>();
    if words.is_empty()
        || words.len() > CAP
        || !remainder.is_empty()
        || layout.source & 3 != 0
        || layout.source > PAGE - source.len() as u32
        || layout.done > 2 * PAGE - 8
        || layout.done <= PAGE + layout.source
        || (layout.done | layout.syscall | layout.bad_pc) & 3 != 0
        || layout.syscall < 2 * PAGE
        || layout.bad_pc < 2 * PAGE
        || layout.table > PAGE - (CAP * 4) as u32
        || layout.table & 3 != 0
    {
        return Err("invalid fragment");
    }
    let mut out = Output {
        code: Vec::new(),
        rows: Vec::new(),
        targets: [layout.bad_pc; CAP],
    };
    let mut fixups = Vec::new();
    let entry = PAGE + layout.source;
    let here = |code: &[u32]| entry + (code.len() as u32) * 4;
    for (i, bytes) in words.iter().enumerate() {
        let pc = layout.source + (i as u32) * 4;
        let insn = decode(pc.into(), bytes).map_err(|_| "unsupported instruction")?;
        if (insn.reads | insn.writes) & SCRATCH != 0 {
            return Err("fixture reserves X16 and X17");
        }
        let start = here(&out.code);
        out.targets[i] = start;
        let word = insn.word;
        let link = matches!(
            insn.op,
            Op::Relative(Relative::Call, _) | Op::Indirect(Indirect::Call, _)
        );
        if let Op::Indirect(_, rn) = insn.op {
            indirect(&mut out.code, layout, start, rn)?;
        }
        if link {
            let at = here(&out.code);
            out.code.push(0xaa1e_03f0); // mov x16, x30
            out.code.push(address(30, at + 4, (pc + 4).into(), false)?);
        }
        match insn.op {
            Op::Copy => out.code.push(word),
            Op::Relative(kind @ (Relative::Adr | Relative::Adrp), dest) => {
                out.code
                    .push(address(word & 31, start, dest, kind == Relative::Adrp)?);
            }
            Op::Relative(Relative::Literal, dest) => {
                let imm = displacement(start, dest, 19, 2)?;
                out.code.push((word & !0x00ff_ffe0) | (imm << 5));
            }
            Op::Relative(kind, dest) => {
                let target = dest
                    .checked_sub(layout.source.into())
                    .ok_or("non-local branch")?;
                if target > source.len() as u64 {
                    return Err("non-local branch");
                }
                let bits = match kind {
                    Relative::Call | Relative::Jump => 26,
                    Relative::TestBit => 14,
                    _ => 19,
                };
                fixups.push((out.code.len(), target as usize / 4, bits));
                out.code.push(if link { 0x1400_0000 } else { word });
            }
            Op::Indirect(..) => out.code.push(0xd61f_0220), // br x17
            Op::Svc(0) => {
                out.code.push(address(17, start, (pc + 4).into(), false)?);
                out.code
                    .push(branch(0x1400_0000, start + 4, layout.syscall, 26)?);
            }
            Op::Svc(_) | Op::Brk(_) => return Err("unsupported trap"),
        }
        let end = here(&out.code);
        if end + 4 > layout.done {
            return Err("cache slot full");
        }
        if link {
            // Until the branch retires the old X30 is authoritative.
            out.row(start, end - 4, pc, Expand);
            out.row(end - 4, end, pc, RestoreLink);
        } else {
            out.row(
                start,
                end,
                pc,
                if end == start + 4 { Linear } else { Expand },
            );
        }
    }

    // Resolve forward and backward edges after all expansions are laid out.
    let end = here(&out.code);
    for (index, target, bits) in fixups {
        let dest = if target == words.len() {
            end
        } else {
            out.targets[target]
        };
        out.code[index] = branch(out.code[index], entry + index as u32 * 4, dest, bits)?;
    }
    out.code.push(branch(0x1400_0000, end, layout.done, 26)?);
    out.row(
        end,
        2 * PAGE - 4,
        layout.source + source.len() as u32,
        Linear,
    );
    out.row(2 * PAGE - 4, 2 * PAGE, PAGE - 4, Linear);
    Ok(out)
}

#[cfg(test)]
mod tests;
