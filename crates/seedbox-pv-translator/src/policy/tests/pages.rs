extern crate std;

use super::*;
use crate::policy::arena::{restore, Control, Page, Registers, Restored, PAGE};

fn put(page: &mut Page, at: usize, b: &Block, layout: Layout) -> usize {
    cache::encode(&mut page[at..], b, layout, 0).unwrap();
    at + usize::from(layout.size)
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
    let second = put(&mut page, 0, &b, layout);
    let (mut leaf, l) = compiled(&[0xf940_0000, 0xd65f_03c0], true);
    leaf.pc = TO;
    put(&mut page, second, &leaf, l);
    let (c, regs) = inputs();
    let call = CODE + (u32::from(b.links[1].site) - 7) * 4;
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
        put(&mut page, 0, &b, l);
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
    put(&mut page, 0, &b, l);
    let mut physical = regs;
    let r = restore(Some(&page), CODE + 4 * 11, &c, &mut physical);
    assert_eq!(r.credits, 71);
    assert_eq!(physical[0], c.regs[0]);
    assert_eq!(physical[16], regs[16]);
    assert_eq!(physical[18], regs[18]);
}

#[test]
fn mops_rewind_starts_with_the_logical_instruction_and_live_operands() {
    // Linux subtracts 4 or 8 from the recovered PC. The physical instructions
    // are further apart because both the anchor and the credit must spill.
    for sequence in [
        [0x19c4_0650, 0x19c4_4650, 0x19c4_8650], // SET [X16]!, X18!, X4
        [0x1d11_0650, 0x1d51_0650, 0x1d91_0650], // CPY [X16]!, [X17]!, X18!
    ] {
        let (b, l) = compiled(&sequence, false);
        let mut page = [0; PAGE];
        put(&mut page, 0, &b, l);
        let (control, regs) = inputs();
        for (stage, word) in sequence.into_iter().enumerate().skip(1) {
            let site = b.code.iter().position(|&w| w == word).unwrap();
            let mut physical = regs;
            physical[0] = u64::from(BASE); // temporary anchor
            let r = restore(Some(&page), CODE + 4 * site as u32, &control, &mut physical);
            assert_eq!(r.pc - stage as u64 * 4, PC);
            assert_eq!(r.credits, 71);
            assert_eq!(physical[0], control.regs[0]);
            assert_eq!(physical[16..19], regs[16..19]);
        }
    }
}

#[test]
fn an_interrupted_load_can_only_expose_x16_after_it_commits() {
    for fixed in [false, true] {
        for (load, pair) in [(0xf940_0010, false), (0xa940_4810, true)] {
            // LDR X16,[X0] or LDP X16,X18,[X0]. X16 holds the anchor
            // before a pure output. The page still holds the old value
            // immediately after the load, before its first spill.
            let (b, l) = compiled(&[load, 0xd65f_03c0], fixed);
            let mut page = [0; PAGE];
            put(&mut page, 0, &b, l);
            let i = b.code.iter().position(|&w| w == load).unwrap();
            let (control, regs) = inputs();
            for committed in [false, true] {
                let mut physical = regs;
                let mut expected = regs;
                expected[1] = control.regs[1]; // X1 borrowed around the load
                if !committed {
                    physical[16] = u64::from(BASE);
                    expected[16] = control.regs[16];
                }
                if !pair {
                    expected[18] = control.regs[18];
                }
                let off = CODE + 4 * (i as u32 + u32::from(committed));
                let r = restore(Some(&page), off, &control, &mut physical);
                assert_eq!(physical, expected);
                assert_eq!(r.pc, PC + 4 * u64::from(committed));
                assert_eq!(r.remaining, 64 - u8::from(committed));
                assert_eq!(r.credits, if pair { 71 } else { regs[18] as u32 });
            }
        }
    }
}

#[test]
fn a_fault_after_address_materialization_restores_the_load_destination() {
    for fixed in [false, true] {
        for base in [16, 18] {
            for dst in (0..31).filter(|x| !matches!(x, 16 | 18)) {
                let adr = 0x1000_0000 | base;
                let load = 0xf940_0000 | base << 5 | dst;
                let (b, layout) = compiled(&[adr, load, 0xd503_201f], fixed);
                let mut page = [0; PAGE];
                put(&mut page, 0, &b, layout);
                let rebased = 0xf940_0000 | dst << 5 | dst;
                let site = b.code.iter().position(|&w| w == rebased).unwrap();
                let (mut control, regs) = inputs();
                control.regs[base as usize] = PC;
                for committed in [false, true] {
                    let mut physical = regs;
                    let mut expected = regs;
                    for i in [16, 18] {
                        expected[i] = control.regs[i];
                    }
                    if !committed {
                        physical[dst as usize] = PC;
                        expected[dst as usize] = control.regs[dst as usize];
                    }
                    let off = CODE + 4 * (site as u32 + u32::from(committed));
                    let r = restore(Some(&page), off, &control, &mut physical);
                    assert_eq!(physical, expected);
                    assert_eq!(r.pc, PC + 4 + 4 * u64::from(committed));
                    assert_eq!(r.remaining, 63 - u8::from(committed));
                    assert_eq!(r.credits, regs[18] as u32);
                }
            }
        }
    }
}

#[test]
fn invalid_offsets_and_truncated_pages_do_not_change_registers() {
    let mut page = [0; PAGE];
    let (b, l) = compiled(&[0x1400_0000], true);
    let end = put(&mut page, 0, &b, l);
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

#[test]
fn fallthroughs_and_their_cold_exits_recover_the_same_paid_window() {
    let input = [
        0x9100_0400,
        0x5400_0101, // add, b.ne
        0x9100_0400,
        0x3708_0101, // add, tbnz
        0x9100_0400,
        0x3400_0103, // add, cbz
        0x9100_0400,
        0x9400_0004, // add, bl
    ];
    let (b, l) = compiled(&input, true);
    assert_eq!(b.count, 8);
    let mut page = [0; PAGE];
    put(&mut page, 0, &b, l);
    let (c, regs) = inputs();
    let run = |i: u32, credit: u64| {
        let mut x = regs;
        x[18] = credit;
        let r = restore(Some(&page), CODE + 4 * i, &c, &mut x);
        (r.pc, r.remaining)
    };
    assert_eq!(run(5 + ((b.code[5] >> 5) & 0x7ffff), 0), (PC, 0));
    for (i, &exit) in b.links[..3].iter().enumerate() {
        let pc = PC + 8 * i as u64 + 4;
        let cond = u32::from(exit.condition);
        let gate = u32::from(exit.site);
        let taken = decode(4 * u64::from(cond), &b.code[cond as usize].to_le_bytes()).unwrap();
        assert!(matches!(taken.op, Op::Relative(_,to) if to==4*u64::from(gate-2)));
        let patch = branch(BASE, exit, BASE + 4096, l).unwrap();
        assert_eq!(patch.offset, BASE + CODE + cond * 4);
        let before = 63 - 2 * i as u8;
        assert_eq!(run(cond, 4), (pc, before));
        for cold in gate - 2..=gate {
            assert_eq!(run(cold, 4), (pc, before));
        }
        assert_eq!(run(cond + 1, 4), (pc + 4, before - 1));
    }
    assert_eq!(
        b.steps.iter().filter(|s| s.restore == BEFORE_DEBIT).count(),
        1
    );
    let call = u32::from(b.links[4].site) - 7;
    assert_eq!(run(call, 3), (PC + 44, 0));
    assert_eq!(run(call + 1, 3), (PC + 32, 0));
}

#[test]
fn physical_exit_limits_preserve_the_remaining_allowance_for_all_mappings() {
    let branches = [0x5400_0101; WORDS];
    for fixed in [false, true] {
        let (b, l) = compiled(&branches, fixed);
        assert_eq!(b.count as usize, SIDE_EXITS);
        assert_eq!(usize::from(b.link_count), SIDE_EXITS);
        assert!(b.links[..SIDE_EXITS].iter().all(|e| e.site != 0));
        let end = b.steps[..b.emitted as usize]
            .iter()
            .position(|s| u32::from(s.word) == b.count)
            .unwrap();
        let r = at(&b, l, end, 7, 0);
        assert_eq!(
            (r.pc, r.remaining),
            (PC + 4 * u64::from(b.count), 64 - b.count as u8)
        );
        assert_eq!(b.code[end + 1], 0x5280_0011 | u32::from(r.remaining) << 5);
    }
    for tail in [
        0x9100_0400,
        0xf800_8612,
        0x1000_0001,
        0x5800_0011,
        0xc824_4410,
    ] {
        for stride in 1..=WORDS {
            let mut input = [tail; WORDS];
            for i in (stride - 1..WORDS).step_by(stride) {
                input[i] = 0x5400_0101;
            }
            let (b, l) = compiled(&input, true);
            assert!(b.emitted as usize <= EMITTED);
            assert!(l.size <= 1024);
        }
    }
}

#[test]
fn every_word_in_coalesced_folded_and_fused_expansions_recovers_precisely() {
    let cases: &[(&str, &[u32], bool)] = &[
        // Go stack-check prologue: ldr x16, [x28, #16]; sub x17, sp, #0x1a0; cmp x17, x16; b.ls +16
        (
            "x16_write_mid_read",
            &[0xf940_0b90, 0xd106_83f1, 0xeb10_023f, 0x5400_0089],
            true,
        ),
        // Consecutive X16 reads without write: add x1, x16, #1; add x2, x16, #2
        ("x16_read_read", &[0x9100_0601, 0x9100_0a02], true),
        // Consecutive X18 instructions with a middle non-X18 copy
        (
            "x18_run_with_mid",
            &[0x9100_0652, 0x9100_0820, 0x9100_0e52],
            true,
        ),
        // Outlined atomic pattern: adrp x16, ...; ldrb w16, [x16, #0]; cbz w16, +16; nop
        (
            "adrp_ldrb_cbz_x16",
            &[0x9000_0010, 0x3940_0210, 0x3400_0090, 0xd503_201f],
            true,
        ),
        // Same pattern on X18
        (
            "adrp_ldrb_cbz_x18",
            &[0x9000_0012, 0x3940_0252, 0x3400_0092, 0xd503_201f],
            true,
        ),
        // Fused unpaired LDAXR + ADD + STLXR + CBNZ loop
        (
            "fused_ldaxr_stlxr",
            &[0xc85f_fc01, 0x9100_0422, 0xc803_fc02, 0x35ff_ffa3],
            true,
        ),
        // Non-leaf RET with site-local inline SB_FAST
        ("nonleaf_ret_inline_fast", &[0x9000_0000, 0xd65f_03c0], true),
    ];

    for &(name, words, fixed) in cases {
        let mut page = [0; PAGE];
        let (b, layout) = compiled(words, fixed);
        put(&mut page, 0, &b, layout);
        let (c, base_regs) = inputs();
        // Derive the expected liveness from the emitted instructions and the
        // decoder, independently of the rows the emitter wrote. X16 holds the
        // application value from its load out of the control page, or from a
        // write by the original instruction, until the anchor is restored,
        // and the control page copy goes stale from such a write until the
        // value is stored back. Where only the register has the value the row
        // must say so; where only the control page has it the row must not.
        let mut holds = false;
        let mut current = true;
        let mut live_credit = false;
        for local in 0..usize::from(layout.emitted) {
            let step = b.steps[local];
            let word = b.code[local];
            let (before_holds, before_current) = (holds, current);
            let expected_credit = live_credit;
            if word & 0xffff_fc1f == 0xf940_4010 {
                // ldr x16, [xN, #128]
                holds = true;
            } else if word & 0xffff_fc1f == 0xf900_4010 {
                // str x16, [xN, #128]
                current = true;
            } else if word & 0xffe0_ffff == 0xaa00_03f0 {
                // mov x16, xN
                holds = false;
            } else if word == 0xf940_4a12 {
                // ldr x18, [x16, #144]
                live_credit = true;
            } else if word == 0xf940_7e12 {
                // ldr x18, [x16, #248]
                live_credit = false;
            } else if decode(PC + 4 * local as u64, &word.to_le_bytes())
                .is_ok_and(|i| i.writes & (1 << 16) != 0)
            {
                holds = true;
                current = false;
            }
            if step.restore < 128 {
                let live = step.restore & LIVE_X16 != 0;
                if !before_holds {
                    assert!(!live, "{name}@{local} X16 is not in the register");
                } else if !before_current {
                    assert!(live, "{name}@{local} only the register has X16");
                }
            }
            assert_eq!(
                step.word & LIVE_CREDIT != 0,
                expected_credit,
                "{name}@{local} credit liveness"
            );
            assert!(
                valid_step(step, layout.count, b.literals),
                "{name} word {local}: invalid step {step:?}"
            );
            let mut regs = base_regs;
            let r = restore(Some(&page), CODE + 4 * local as u32, &c, &mut regs);
            let n = step.word & !LIVE_CREDIT;
            // Credit must match saved_credit iff X18 is live application data.
            if step.word & LIVE_CREDIT != 0 {
                assert_eq!(
                    regs[CREDIT as usize], base_regs[CREDIT as usize],
                    "{name}@{local}"
                );
                assert_eq!(r.credits, c.saved_credit as u32, "{name}@{local}");
            } else {
                assert_eq!(
                    regs[CREDIT as usize], c.regs[CREDIT as usize],
                    "{name}@{local}"
                );
                assert_eq!(
                    r.credits, base_regs[CREDIT as usize] as u32,
                    "{name}@{local}"
                );
            }
            let x16_live = step.restore < 128 && step.restore & LIVE_X16 != 0;
            assert_eq!(
                regs[ANCHOR as usize],
                if x16_live {
                    base_regs[ANCHOR as usize]
                } else {
                    c.regs[ANCHOR as usize]
                },
                "{name}@{local}"
            );
            // Unborrowed callee-saved registers are never overwritten by recovery.
            for reg in 19..30 {
                assert_eq!(regs[reg], base_regs[reg], "{name}@{local} x{reg}");
            }
            // Logical PC is either an in-block word or an explicit transfer target.
            if step.restore < 128 && step.restore & TRANSFER == 0 {
                assert_eq!(r.pc, PC + 4 * u64::from(n), "{name}@{local}");
            }
            if step.restore == LOADED_SINGLE {
                assert_eq!(
                    regs[usize::from(b.results[0])],
                    c.value[0],
                    "{name}@{local}"
                );
            }
            if step.restore == STORED {
                assert_eq!(
                    regs[usize::from(b.results[1])],
                    c.value[0],
                    "{name}@{local}"
                );
                assert_eq!(r.clear_epoch, 1, "{name}@{local}");
            }
        }
    }
}
