use super::*;
use crate::{
    aarch64::{decode, Op, Relative},
    block::{translate, Block},
};

const BASE: u32 = 0x40_0000;
const PC: u64 = 0x10000;
const TO: u64 = 0x20000;
const ANCHOR_MASK: u32 = (1 << 16) | (1 << 18);

fn compiled(input: &[u32], fixed: bool) -> (Block, Layout) {
    let mut b = Block::from_words(PC, input).unwrap();
    b.fixed = u8::from(fixed);
    b.generation = 1;
    translate(&mut b, u64::from(BASE + CODE), 0x6000).unwrap();
    let layout = pack((&b).into(), &b.steps).unwrap();
    (b, layout)
}

fn at(b: &Block, layout: Layout, i: usize, credit: u32, status: u64) -> Recovery {
    let step = b.steps.get(i).copied().unwrap_or_default();
    recover(layout, i as u32, step, PC, TO, credit, status)
}

#[test]
fn every_valid_layout_fits_the_reserved_slot_and_needs_only_the_aligned_span() {
    for emitted in 1..=EMITTED as u32 {
        for literals in 0..=16 {
            for guard in [0, 3, 4, 12, 36, 44, 66, 120, 255] {
                let b = Build {
                    count: 64,
                    allowance: 64,
                    emitted,
                    literals,
                    guard,
                    results: [31; 2],
                    fixed: 0,
                    published: 0,
                    leaf: 0,
                };
                let end = (emitted + u32::from(guard)).div_ceil(2) * 8 + u32::from(literals) * 8;
                let Some(p) = layout(b) else {
                    assert!(end > 512);
                    continue;
                };
                assert_eq!(u32::from(p.source), CODE + end);
                let need = u32::from(p.source) + 256 + emitted * 2;
                assert!((need..need + 8).contains(&u32::from(p.size)));
                assert_eq!(p.size % 8, 0);
                assert!(p.size <= 1024);
                assert_eq!(p.entry == 0, guard == 0);
            }
        }
    }
}

#[test]
fn corrupted_shapes_and_recovery_rows_are_rejected_before_publication() {
    let b = Build {
        count: 4,
        allowance: 64,
        emitted: 10,
        literals: 0,
        guard: 0,
        results: [31; 2],
        fixed: 1,
        published: 0,
        leaf: 0,
    };
    let mut rows = [Step::default(); EMITTED];
    for bad in [
        Build { count: 0, ..b },
        Build { count: 65, ..b },
        Build { allowance: 63, ..b },
        Build {
            allowance: u32::MAX,
            ..b
        },
        Build {
            emitted: u32::MAX,
            ..b
        },
        Build { emitted: 7, ..b },
        Build { leaf: 1, ..b },
        Build {
            leaf: 1,
            emitted: 25,
            fixed: 0,
            ..b
        },
        Build {
            leaf: 2,
            emitted: 25,
            ..b
        },
        Build { guard: 16, ..b },
        Build {
            guard: 1,
            fixed: 0,
            ..b
        },
        Build { literals: 17, ..b },
        Build {
            results: [1, 32],
            ..b
        },
    ] {
        assert!(pack(bad, &rows).is_none());
    }
    for (word, restore) in [
        (5, 0),
        (LIVE_CREDIT | 5, 0),
        (LIVE_CREDIT, CHECK_DEBIT),
        (LIVE_CREDIT, TRANSFER),
        (4, CHECK_STORE),
        (0, 255),
        (0, DIRECT_CALL),
    ] {
        rows[9] = Step { word, restore };
        assert!(pack(b, &rows).is_none());
    }
    rows[9] = Step::default();
    rows[10].restore = 255; // scratch past the active prefix is never published
    assert!(pack(b, &rows).is_some());
}

#[test]
fn patched_jumps_decode_to_exact_guard_or_debit_in_both_directions() {
    for w in [
        0x1400_0002,
        0x5400_0041,
        0x3400_0050,
        0x3708_0051,
        0x3708_0052,
    ] {
        let (from, _) = compiled(&[w], true);
        for exit in from.links {
            let Exit { site, kind, .. } = exit;
            if site == 0 {
                continue;
            }
            for fixed in [false, true] {
                let (_, target) = compiled(&[0x1400_0000], fixed);
                for dest in [0x6_0000, BASE - 64, BASE, BASE + 256, 0x80_0000] {
                    let patch = branch(BASE, exit, dest, target).unwrap();
                    let i = ((patch.offset - BASE - CODE) / 4) as usize;
                    let word = (from.code[i] & patch.keep) | patch.bits;
                    let op = decode(u64::from(patch.offset), &word.to_le_bytes())
                        .unwrap()
                        .op;
                    let Op::Relative(k, addr) = op else {
                        panic!("non-branch patch")
                    };
                    let entry = if !fixed {
                        target.entry - 1
                    } else if kind == Link::Saved as u8 {
                        target.entry + 1
                    } else {
                        target.entry + 2
                    };
                    assert_eq!(addr, u64::from(dest) + u64::from(entry) * 4);
                    if k != Relative::Jump {
                        assert_eq!(word & patch.keep, w & patch.keep);
                        assert_eq!(i, usize::from(exit.condition));
                    } else {
                        assert!(i == site as usize || i + 2 == site as usize);
                    }
                }
            }
        }
    }
}

#[test]
fn conditional_immediates_use_signed_limits_and_fall_back_to_plain_b() {
    let (_, target) = compiled(&[0x1400_0000], true);
    let base = BASE + CODE + 4 * 6;
    let exit = |site, kind| Exit {
        site,
        kind,
        literal: 1,
        condition: 6,
    };
    for (kind, limit) in [(Link::Cond19, 1 << 18), (Link::Test14, 1 << 13)] {
        for words in [-limit - 1, -limit, limit - 1, limit] {
            let dest = base.wrapping_add_signed(words * 4) - (u32::from(target.entry) + 2) * 4;
            let patch = branch(BASE, exit(12, kind as u8), dest, target).unwrap();
            assert_eq!(patch.offset == base, (-limit..limit).contains(&words));
        }
    }
    assert!(branch(BASE, exit(2, 255), BASE, target).is_none());
    assert!(branch(BASE, exit(1, Link::Cond19 as u8), BASE, target).is_none());
    assert!(branch(BASE, exit(2, Link::Plain as u8), 0xf000_0000, target).is_none());
}

#[test]
fn linked_and_guarded_entries_charge_exactly_once_at_each_recovery_point() {
    let (b, l) = compiled(&[0x1400_0000], true);
    for credit in [0, 1, u32::MAX] {
        for i in [2, 3, 4, 5, l.emitted as usize - 1] {
            let r = at(&b, l, i, credit, 0);
            assert_eq!(r.pc, if i == 2 { TO } else { PC });
            assert_eq!(r.remaining, if i >= 5 && credit != 0 { 64 } else { 0 });
            assert_eq!(
                r.restore,
                ANCHOR_MASK
                    | match i {
                        2 => 0b1011 << 14,
                        3 => 1 << 17,
                        _ => 0,
                    }
            );
        }
    }
    for n in [1, 17, 32] {
        let mut words = [0xd503_201f; 32];
        words[n - 1] = 0x1400_0000;
        let (b, l) = compiled(&words[..n], false);
        assert!(l.guard > 0);
        let start = l.emitted as usize;
        let end = start + l.guard as usize;
        for i in start..end {
            let r = at(&b, l, i, 42, 0);
            assert_eq!(r.pc, PC);
            assert_eq!(r.restore & (3 << 14) != 0, i != start);
            assert_eq!(r.remaining == 64, i >= start + 2);
        }
        for i in [start + 2, start + 3] {
            assert_eq!(at(&b, l, i, 0, 0).remaining, 0);
        }
    }
}

#[test]
fn store_success_is_never_reissued_and_failed_status_is_not_success() {
    let (b, l) = compiled(&[0xc824_4410], true);
    for (i, step) in b.steps[..l.emitted as usize].iter().enumerate() {
        if step.restore == CHECK_STORE {
            let failed = at(&b, l, i, 3, 1);
            assert_eq!(
                (
                    failed.pc,
                    failed.remaining,
                    failed.results,
                    failed.clear_epoch
                ),
                (PC, 64, Results::None, 0)
            );
            let done = at(&b, l, i, 3, 0);
            assert_eq!(
                (done.pc, done.remaining, done.results, done.clear_epoch),
                (PC + 4, 63, Results::ZeroStatus, 1)
            );
            assert_eq!(done.restore, ANCHOR_MASK | 255);
        } else if step.restore == STORED {
            let r = at(&b, l, i, 3, 1);
            assert_eq!(
                (r.pc, r.results, r.clear_epoch),
                (PC + 4, Results::Store, 1)
            );
        }
    }
}

#[test]
fn truncated_mapping_fixture_exercises_both_guard_shapes() {
    for n in [3, 35] {
        let mut words = [0xd503_201f; 35];
        words[n - 2] = 0x5280_04a0; // mov w0,#37
        words[n - 1] = 0xd65f_03c0; // ret
        let (_, l) = compiled(&words[..n], false);
        assert_ne!(l.guard, 0);
        assert_eq!(l.guard == SHARED_GUARD, n == 35);
    }
}

#[test]
fn shared_guard_preserves_the_unpaid_pc_and_debits_once_before_comparing() {
    let mut input = [0xd503_201f; WORDS];
    input[WORDS - 1] = 0x1400_0000;
    let (block, l) = compiled(&input, false);
    assert_eq!(l.guard, 3);
    for i in 0..3 {
        let r = at(&block, l, usize::from(l.emitted) + i, 2, 0);
        assert_eq!((r.pc, r.remaining), (PC, 0));
        assert_eq!(r.restore & (3 << 14), if i == 0 { 0 } else { 3 << 14 });
    }
    let pair = (3 << 14) | (7 << 16);
    for ip in (0x1dc..0x200).step_by(4) {
        let r = dispatch(ip, PC, TO, 7);
        assert_eq!((r.pc, r.restore), (PC, pair));
        assert_eq!(r.remaining, if ip < 0x1f8 { 0 } else { 64 });
    }
    for ip in (0x28..0x3c).step_by(4) {
        let r = dispatch(ip, TO, PC, 7);
        assert_eq!((r.pc, r.remaining), (PC, 64));
        assert_eq!(r.restore, (0x3f << 9) | (7 << 16));
    }
}

#[test]
fn dispatcher_covers_every_spill_and_the_fast_clock_successor() {
    for ip in (0..=0x1fc).step_by(4) {
        let r = dispatch(ip, TO, PC, 7);
        if (0x184..0x1a0).contains(&ip) {
            assert_eq!((r.pc, r.remaining, r.restore), (TO, 64, 7 << 16));
        } else if ip >= ENTER || ip == SYSCALL + 4 {
            let left = if ip >= 0x1f8 { 64 } else { 0 };
            assert_eq!((r.pc, r.remaining), (TO, left));
            assert_eq!(r.restore & (3 << 14) != 0, ip > ENTER);
        } else if ip == SYSCALL {
            assert_eq!((r.pc, r.remaining), (TO - 4, 1));
        } else {
            let saved = (16..64).contains(&ip) || ip >= 80;
            assert_eq!(r.pc, if saved { PC } else { TO });
            assert_eq!(r.restore & (0x3f << 9) != 0, saved);
            let left = match ip {
                0..=24 | 0x140 => 0,
                28..=60 => 64,
                _ => 7,
            };
            assert_eq!(r.remaining, left);
        }
    }
}

#[test]
fn both_reserved_registers_are_live_only_during_their_own_spills() {
    let (b, l) = compiled(&[0xf800_8612, 0x9400_0004], true); // str x18,[x16],#8; bl
                                                              // Walk from the first save through the last restore. The application
                                                              // store commits between the two rows where both registers are live.
    let masks = [
        ANCHOR_MASK,
        ANCHOR_MASK,
        1 << 16,
        (1 << 16) | 1,
        (1 << 16) | 1,
        1,
        1,
        (1 << 16) | 1,
        (1 << 16) | 1,
        1 << 16,
        1 << 16,
    ];
    for (i, mask) in masks.into_iter().enumerate() {
        let r = at(&b, l, 6 + i, 1, 0);
        assert_eq!(r.restore, mask);
        let done = u8::from(i >= 6);
        assert_eq!((r.pc, r.remaining), (PC + 4 * u64::from(done), 64 - done));
    }
    let start = 6 + masks.len();
    let before = at(&b, l, start, 1, 0);
    assert_eq!(
        (before.pc, before.remaining, before.literal_pc),
        (PC + 4, 63, 0)
    );
    for i in start + 1..start + 3 {
        let r = at(&b, l, i, 1, 0);
        assert_eq!((r.remaining, r.literal_pc, r.restore), (0, 1, ANCHOR_MASK));
    }
    let sent = at(&b, l, b.links[1].site as usize, 1, 0);
    assert_eq!(
        (sent.pc, sent.remaining, sent.restore),
        (TO, 0, ANCHOR_MASK | (1 << 17))
    );
}

#[test]
fn only_an_immutable_single_block_leaf_can_hold_a_private_link() {
    const RET: u32 = 0xd65f_03c0;
    let eligible = [0x8b15_0000, 0xca40_0c00, RET];
    let (b, l) = compiled(&eligible, true);
    let start = l.leaf_start().unwrap() as usize;
    assert_eq!(&b.code[start + 2..start + 5], &eligible);
    assert_eq!(start + 6, b.emitted as usize);
    assert_eq!(at(&b, l, start - 1, 0, 0).restore & (1 << 30), 0);
    for i in 0..6 {
        for credit in [0, 1, 83] {
            let r = at(&b, l, start + i, credit, 0);
            assert_eq!(r.restore, ANCHOR_MASK | (1 << 30));
            let (pc, remaining) = match i {
                0 => (PC, 0),
                1 | 5 => (PC, if credit == 0 { 0 } else { 64 }),
                _ => (PC + (i as u64 - 2) * 4, 66 - i as u8),
            };
            assert_eq!((r.pc, r.remaining), (pc, remaining));
        }
    }
    assert!(compiled(&eligible, false).1.leaf_start().is_none());
    for op in [
        0x9100_03c0, // mov x0,x30
        0xaa00_03fe, // mov x30,x0
        0xa9bf_7bfd, // stp x29,x30,[sp,#-16]!
        0x8b10_0001, // add x1,x0,x16
        0x8b12_0001, // add x1,x0,x18
        0x1000_0000, // adr x0,.
        0xd65f_0000, // ret x0
    ] {
        assert!(
            compiled(&[op, RET], true).1.leaf_start().is_none(),
            "{op:x}"
        );
    }
    let mut long = [0x9100_0400; 64];
    long[63] = RET;
    assert!(compiled(&long, true).1.leaf_start().is_none());
}

#[test]
fn direct_calls_patch_to_the_guard_the_body_or_a_private_return() {
    let (b, l) = compiled(&[0x9400_0800], true);
    let [cont, call, ..] = b.links;
    assert_eq!(call.kind, Link::Call as u8);
    let dest = BASE - 2048;
    for (input, fixed, back) in [
        (0xd65f_03c0, false, 0),
        (0x1400_0000, true, 8),
        (0xd65f_03c0, true, 7),
    ] {
        let (_, target) = compiled(&[input], fixed);
        let p = branch(BASE, call, dest, target).unwrap();
        assert_eq!(p.offset, BASE + CODE + 4 * u32::from(call.site - back));
        let op = decode(p.offset as u64, &p.bits.to_le_bytes()).unwrap().op;
        let (kind, offset) = match back {
            0 => (Relative::Jump, 4 * u32::from(target.entry - 1)),
            8 => (Relative::Jump, CODE + 16),
            _ => (Relative::Call, CODE + 4 * target.leaf_start().unwrap()),
        };
        assert_eq!(op, Op::Relative(kind, u64::from(dest + offset)));
    }
    let next = branch(BASE, cont, dest, l).unwrap();
    assert_eq!(next.offset, BASE + CODE + 4 * u32::from(cont.site - 2));
    let at_call = |i| at(&b, l, i, 4, 0);
    let site = call.site as usize;
    for i in [site - 8, site - 7, site - 2, site - 1] {
        assert_eq!((at_call(i).literal_pc, at_call(i).remaining), (1, 0));
    }
    for i in site - 6..site - 3 {
        let r = at_call(i);
        assert_eq!(
            (r.pc, r.remaining, r.restore),
            (PC + 4, 0, ANCHOR_MASK | (1 << 30))
        );
    }
    for i in [site - 3, site] {
        let r = at_call(i);
        assert_eq!(
            (r.pc, r.remaining, r.restore),
            (TO, 0, ANCHOR_MASK | (1 << 17))
        );
    }
}

#[test]
fn private_return_advances_exactly_one_uninterrupted_reservation_epoch() {
    for saved in [0, 1, 91, u64::MAX] {
        for current in [0, 1, 91, u64::MAX] {
            for private_return in [0, 1] {
                for switches in [9, 10] {
                    let mut task = Task {
                        switches: 9,
                        private_return,
                        ..Task::default()
                    };
                    let mut has_fixed = 0;
                    let first = task.resume(PC, saved, current, switches, 0, false, &mut has_fixed);
                    let keep =
                        saved != 0 && saved == current && private_return == 1 && switches == 9;
                    assert_eq!(first.epoch, if keep { saved.wrapping_add(1) } else { 0 });
                    assert_eq!(task.switches, switches);
                    assert_eq!(
                        task.resume(PC, 5, 5, switches, 0, false, &mut has_fixed)
                            .epoch,
                        0
                    );
                }
            }
        }
    }
}

#[test]
fn switches_mapping_changes_and_revocation_cancel_pending_work_once() {
    for bits in 0..128 {
        let bit = |i| ((bits >> i) & 1i32) != 0;
        let (switched, stale, changed) = (bit(0), bit(1), bit(2));
        let (fixed, cached, paid, compile) = (bit(3), bit(4), bit(5), bit(6));
        let mut has_fixed = u8::from(cached);
        let mut task = Task {
            compile: compile.into(),
            ready: if compile { 0 } else { 0x60_100 },
            fixed: fixed.into(),
            remaining: if paid { 23 } else { 0 },
            ..Task::default()
        };
        let r = task.resume(
            PC,
            0,
            0,
            switched.into(),
            stale.into(),
            changed,
            &mut has_fixed,
        );
        let fallback = 0x6000 + if paid { RESUME } else { ENTER } as u32;
        let cancelled = switched || stale || changed && (fixed || cached);
        assert_eq!(r.reset != 0, changed && cached);
        assert_eq!(has_fixed != 0, cached && !changed);
        assert_eq!(task.fixed != 0, fixed && !changed);
        assert_eq!(
            r.offset,
            if cancelled {
                fallback
            } else if compile {
                COMPILER
            } else {
                0x60_100 + CODE
            }
        );
        let again = task.resume(
            PC,
            0,
            0,
            switched.into(),
            stale.into(),
            changed,
            &mut has_fixed,
        );
        assert_eq!((again.offset, again.reset), (fallback, 0));
    }
}

#[test]
fn syscall_restart_and_explicit_same_pc_transfers_have_distinct_credit() {
    for pc in [PC, PC + 4] {
        let mut task = Task {
            restart: PC,
            ..Task::default()
        };
        let mut has_fixed = 0;
        let r = task.resume(pc, 0, 0, 0, 0, false, &mut has_fixed);
        assert_eq!(task.remaining, u32::from(pc == PC));
        assert_eq!(
            r.offset,
            0x6000 + if pc == PC { RESUME } else { ENTER } as u32
        );
        assert_eq!(task.restart, 0);
        task.restart = PC;
        task.ready = 0x60_100;
        task.private_return = 1;
        task.fixed = 1;
        task.transfer();
        assert_eq!((task.private_return, task.fixed), (0, 0));
        let transferred = task.resume(PC, 5, 5, 0, 0, false, &mut has_fixed);
        assert_eq!(
            (transferred.offset, transferred.epoch),
            (0x6000 + ENTER as u32, 0)
        );
        assert_eq!(task.remaining, 0);
    }
}

#[test]
fn misaligned_arena_and_dispatch_offsets_fail_closed() {
    let mut regs = [0u64; 31];
    let control = arena::Control {
        pc: PC,
        remaining: 7,
        ..arena::Control::default()
    };
    for bad in [1, 2, 3, PAY_GATE as u32 + 1, SYSCALL as u32 + 2, 0x200] {
        assert_eq!(
            arena::restore(None, bad, &control, &mut regs),
            arena::Restored::default()
        );
    }
}

#[test]
fn c_headers_match_rust_abi_constants() {
    extern crate std;
    use std::borrow::ToOwned;
    use std::collections::BTreeMap;
    use std::path::Path;
    use std::string::String;
    use std::vec::Vec;

    // Every SB_* define is accounted for: a plain integer joins the map and
    // is compared below, an expression is reported separately, and anything
    // else fails rather than silently leaving a hole in the comparison.
    let parse = |rel: &str| -> (BTreeMap<String, u64>, Vec<String>) {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(rel);
        let text = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{path:?}: {e}"));
        let (mut map, mut derived) = (BTreeMap::new(), Vec::new());
        for line in text.lines() {
            let trimmed = line.trim();
            let Some(rest) = trimmed
                .strip_prefix("#define")
                .filter(|rest| rest.starts_with([' ', '\t']))
            else {
                continue;
            };
            let mut parts = rest.split_whitespace();
            let (Some(name), value) = (parts.next(), parts.next()) else {
                continue;
            };
            // Function-like macros are not ABI constants.
            if !name.starts_with("SB_") || name.contains('(') {
                continue;
            }
            let Some(value) = value else {
                assert!(name.ends_with("_H"), "{path:?}: {name} has no value");
                continue;
            };
            match value
                .strip_prefix("0x")
                .map_or_else(|| value.parse::<u64>(), |hex| u64::from_str_radix(hex, 16))
            {
                Ok(parsed) => {
                    map.insert(name.to_owned(), parsed);
                }
                Err(_) => {
                    assert!(
                        value.starts_with('('),
                        "{path:?}: {name} = {value} is neither an integer nor an expression"
                    );
                    derived.push(name.to_owned());
                }
            }
        }
        (map, derived)
    };

    let (dyn_h, dyn_derived) = parse("../seedbox-machine/guest/kernel/boundary/dynamic.h");
    // The two prctl numbers and the dispatcher's own lookup entry have no
    // Rust definition; everything else compares against the value Rust uses.
    let dyn_expected = [
        ("SB_ARM_DYNAMIC", 0x5342_0100),
        ("SB_STATS", 0x5342_0101),
        ("SB_INDEX", u64::from(cache::INDEX)),
        ("SB_TARGETS", u64::from(cache::TARGETS)),
        ("SB_BUCKETS", u64::from(cache::BUCKETS)),
        ("SB_FAST_SLOTS", u64::from(cache::FAST_SLOTS)),
        ("SB_CHAIN", cache::CHAIN as u64),
        ("SB_CODE", u64::from(CODE)),
        ("SB_WORDS", WORDS as u64),
        ("SB_PAID", PAID),
        ("SB_RESUME", RESUME),
        ("SB_LOOKUP", 0x60),
        ("SB_PAY_GATE", PAY_GATE),
        ("SB_FAST", ENTER),
        ("SB_RETRY", RETRY),
        ("SB_SLOW", SLOW),
        ("SB_VERIFY", VERIFY),
        ("SB_VERIFIED_PAID", VERIFIED_PAID),
        ("SB_COMPILE", u64::from(COMPILER - crate::launch::RUNTIME)),
        ("SB_PC", core::mem::offset_of!(arena::Control, pc) as u64),
        (
            "SB_GENERATION",
            core::mem::offset_of!(arena::Control, generation) as u64,
        ),
        (
            "SB_REMAINING",
            core::mem::offset_of!(arena::Control, remaining) as u64,
        ),
        (
            "SB_RESUMES",
            core::mem::offset_of!(arena::Control, resumes) as u64,
        ),
        ("SB_NEXT", u64::from(cache::NEXT)),
        (
            "SB_SOURCE",
            20 + core::mem::offset_of!(Layout, source) as u64,
        ),
        ("SB_COUNT", 20 + core::mem::offset_of!(Layout, count) as u64),
        (
            "SB_ALLOWANCE",
            20 + core::mem::offset_of!(Layout, allowance) as u64,
        ),
        ("SB_FLAGS", 20 + core::mem::offset_of!(Layout, flags) as u64),
        (
            "SB_GUARD_ENTRY",
            20 + core::mem::offset_of!(Layout, entry) as u64,
        ),
        (
            "SB_STATS_BYTES",
            core::mem::size_of::<cache::Stats>() as u64,
        ),
        ("SB_PAY", u64::from(PAY_IMM)),
        ("SB_MISS", u64::from(MISS_IMM)),
        ("SB_PUBLISH", u64::from(PUBLISH_IMM)),
    ];
    for (name, expected) in dyn_expected {
        assert_eq!(dyn_h.get(name).copied(), Some(expected), "dynamic.h {name}");
    }
    assert_eq!(
        dyn_h.len(),
        dyn_expected.len(),
        "uncovered SB_* #define in dynamic.h"
    );
    assert!(dyn_derived.is_empty(), "{dyn_derived:?}");

    use crate::amd64::{emit, runtime};
    let (amd64_h, amd64_derived) = parse("../seedbox-machine/guest/kernel/boundary/amd64.h");
    let amd64_expected = [
        ("SB_ARM_AMD64", 0x5342_0200),
        ("SB_AMD64_STATS", 0x5342_0201),
        (
            "SB_AMD64_STATS_BYTES",
            core::mem::size_of::<runtime::Stats>() as u64,
        ),
    ];
    for (name, expected) in amd64_expected {
        assert_eq!(amd64_h.get(name).copied(), Some(expected), "amd64.h {name}");
    }
    assert_eq!(
        amd64_h.len(),
        amd64_expected.len(),
        "uncovered SB_* #define in amd64.h"
    );
    assert!(amd64_derived.is_empty(), "{amd64_derived:?}");

    // amd64.c carries the slot geometry instead of a header.
    let (amd64_c, amd64_c_derived) = parse("../seedbox-machine/guest/kernel/boundary/amd64.c");
    for (name, expected) in [
        ("SB_SLOTS", u64::from(runtime::SLOTS)),
        ("SB_SLOT_SIZE", emit::SIZE as u64),
    ] {
        assert_eq!(amd64_c.get(name).copied(), Some(expected), "amd64.c {name}");
    }
    assert_eq!(amd64_c.len(), 2, "uncovered SB_* #define in amd64.c");
    // The page count and total length follow from the two sizes above.
    assert_eq!(amd64_c_derived, ["SB_PAGES", "SB_LENGTH"]);
    assert_eq!(
        u64::from(runtime::SLOTS) * emit::SIZE as u64 % 4096,
        0,
        "the AMD64 arena must be a whole number of pages"
    );
}

/// The build-time dispatcher audit mirrors recovery::dispatch to decide
/// which register writes each offset may make. Compare the two directly so
/// the mirror cannot drift from the policy it checks.
#[test]
fn the_dispatcher_audit_mirrors_recovery_dispatch() {
    extern crate std;
    use std::path::Path;
    use std::process::Command;
    use std::string::String;
    use std::vec::Vec;

    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let script = root.join("guest/audit-dispatch.py");
    let header = root.join("../seedbox-machine/guest/kernel/boundary/dynamic.h");
    let program = std::format!(
        "import importlib.util\n\
         from pathlib import Path\n\
         spec = importlib.util.spec_from_file_location('audit', {script:?})\n\
         audit = importlib.util.module_from_spec(spec)\n\
         spec.loader.exec_module(audit)\n\
         defines = audit.parse_defines(Path({header:?}))\n\
         masks = (audit.restore_mask(ip, defines)\n\
                  for ip in range(0, defines['SB_COMPILE'], 4))\n\
         print(' '.join(str(mask) for mask in masks))\n",
    );
    #[allow(
        clippy::disallowed_methods,
        reason = "a unit-test process writes no executable, so this fork cannot copy a descriptor to one"
    )]
    let out = Command::new("python3")
        .arg("-c")
        .arg(program)
        .output()
        .expect("python3 is required for the dispatcher audit check");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8(out.stdout).unwrap();
    let masks: Vec<u32> = stdout
        .split_whitespace()
        .map(|field| field.parse().unwrap())
        .collect();
    assert_eq!(
        masks.len(),
        (COMPILER - crate::launch::RUNTIME) as usize / 4
    );
    for (step, &mask) in masks.iter().enumerate() {
        let ip = 4 * step as u64;
        assert_eq!(dispatch(ip, 0, 0, 1).restore, mask, "ip {ip:#x}");
    }
}

mod pages;
