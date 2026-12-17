use super::*;
use crate::policy::arena::{restore, Control, Page, Registers, Restored, PAGE};

// Construct actual guest page bytes independently of the reader. Match the
// Linux writer, including its downward-growing scratch literal pool.
fn put(page: &mut Page, at: usize, pc: u64, b: &Block, layout: Layout) -> usize {
    let data = &mut page[at..at + layout.size as usize];
    data[..8].copy_from_slice(&pc.to_le_bytes());
    data[8..16].copy_from_slice(&b.generation.to_le_bytes());
    data[20..22].copy_from_slice(&layout.size.to_le_bytes());
    data[22..24].copy_from_slice(&layout.source.to_le_bytes());
    data[24..32].copy_from_slice(&[
        layout.count,
        layout.allowance,
        layout.emitted,
        layout.results[0],
        layout.results[1],
        layout.flags,
        layout.guard,
        layout.entry,
    ]);
    let n = (b.emitted + u32::from(b.guard)) as usize;
    let pool = n.next_multiple_of(2);
    for i in 0..pool + 2 * b.literals as usize {
        let from = if i < pool {
            i
        } else {
            128 - 2 * b.literals as usize + i - pool
        };
        let start = 32 + 4 * i;
        data[start..start + 4].copy_from_slice(&b.code[from].to_le_bytes());
    }
    let mut start = layout.source as usize;
    for w in &b.source[..b.count as usize] {
        data[start..start + 4].copy_from_slice(&w.to_le_bytes());
        start += 4;
    }
    for step in &b.steps[..b.emitted as usize] {
        data[start..start + 2].copy_from_slice(&[step.word, step.restore]);
        start += 2;
    }
    at + data.len()
}

fn inputs() -> (Control, Registers) {
    (
        Control {
            regs: core::array::from_fn(|i| 0xa000 + i as u64),
            saved_credit: 71,
            value: [0xfeed, 0xcafe],
            ..Control::default()
        },
        core::array::from_fn(|i| 0xb000 + i as u64),
    )
}

#[test]
fn packed_call_and_leaf_recover_the_logical_target_credit_and_lr() {
    let mut page = [0; PAGE];
    let (b, layout) = compiled(&[0x1000_0003, 0x9400_0003], true);
    let second = put(&mut page, 0, PC, &b, layout);
    let (leaf, l) = compiled(&[0xf940_0000, 0xd65f_03c0], true);
    put(&mut page, second, TO, &leaf, l);
    let (c, regs) = inputs();
    let call = CODE + (u32::from(b.links[1][0]) - 7) * 4;
    let mut before = regs;
    let r = restore(Some(&page), call, &c, &mut before);
    assert_eq!((r.pc, r.remaining), (PC + 16, 0));
    assert_eq!(before[30], regs[30]);
    let body = second as u32 + CODE + 4 * (l.leaf_start().unwrap() + 2);
    let mut during = regs;
    let r = restore(Some(&page), body, &c, &mut during);
    assert_eq!((r.pc, r.remaining, r.credits), (TO, 64, regs[18] as u32));
    let mut after = regs;
    let r = restore(Some(&page), call + 4, &c, &mut after);
    assert_eq!((r.pc, r.remaining), (PC + 8, 0));
    for i in 0..31 {
        let expected = if matches!(i, 16 | 18 | 30) {
            c.regs[i]
        } else {
            regs[i]
        };
        assert_eq!(during[i], expected);
        assert_eq!(after[i], expected);
    }
}

#[test]
fn borrowed_registers_and_exclusive_results_have_the_right_precedence() {
    let mut page = [0; PAGE];
    let (c, regs) = inputs();
    for (word, kind) in [(0xc87f_4810, LOADED), (0xc824_4410, CHECK_STORE)] {
        let (b, l) = compiled(&[word], true);
        put(&mut page, 0, PC, &b, l);
        let offset = CODE + 4 * b.steps.iter().position(|s| s.restore == kind).unwrap() as u32;
        let mut physical = regs;
        physical[6] = 0;
        let r = restore(Some(&page), offset, &c, &mut physical);
        assert_eq!(r.pc, PC + 4);
        assert_eq!(r.remaining, 63);
        assert_eq!(physical[6], c.regs[6]);
        if kind == LOADED {
            assert_eq!([physical[16], physical[18]], c.value);
            assert_eq!(r.clear_epoch, 0);
        } else {
            assert_eq!(physical[4], 0);
            assert_eq!(r.clear_epoch, 1);
        }
    }

    let (b, l) = compiled(&[0xf800_8612, 0xd65f_03c0], true);
    put(&mut page, 0, PC, &b, l);
    let mut physical = regs;
    let r = restore(Some(&page), CODE + 4 * 11, &c, &mut physical);
    assert_eq!(r.credits, 71);
    assert_eq!(physical[0], c.regs[0]);
    assert_eq!(physical[16], regs[16]);
    assert_eq!(physical[18], regs[18]);
}

#[test]
fn invalid_offsets_and_truncated_pages_do_not_change_registers() {
    let mut page = [0; PAGE];
    let (b, l) = compiled(&[0x1400_0000], true);
    let end = put(&mut page, 0, PC, &b, l);
    let (c, regs) = inputs();
    let invalid = |page: &Page, off| {
        let mut x = regs;
        assert_eq!(restore(Some(page), off, &c, &mut x), Restored::default());
        assert_eq!(x, regs);
    };
    for off in [
        0,
        28,
        CODE + 4 * b.emitted,
        l.source.into(),
        end as u32 + CODE,
        4092,
        u32::MAX,
    ] {
        invalid(&page, off);
    }
    for size in [0u16, 1, 24, 32, 56, 1025, u16::MAX] {
        page[20..22].copy_from_slice(&size.to_le_bytes());
        invalid(&page, CODE);
    }
}

#[test]
fn dispatcher_restore_uses_the_target_before_restoring_x17() {
    let (c, mut regs) = inputs();
    let next = regs[17];
    regs[18] = 0;
    let r = restore(None, (SYSCALL + 4) as u32, &c, &mut regs);
    assert_eq!((r.pc, r.remaining, r.credits), (next, 0, 1));
    assert_eq!(regs[16..19], c.regs[16..19]);
}
