use super::*;
use crate::aarch64::decode;

const PC: u64 = 0x400000;
const RUNTIME: u64 = 0x1000_6000;
const CACHE: u64 = 0x1002_0200;
const NOP: u32 = 0xd503_201f;

fn window(input: &[u32]) -> Block {
    let mut block = Block::from_words(PC, input).unwrap();
    block.generation = 1;
    block.steps.fill(Step {
        word: 255,
        restore: 255,
    });
    block
}

fn build(input: &[u32]) -> Block {
    let mut b = window(input);
    translate(&mut b, CACHE, RUNTIME).unwrap();
    assert!(b.count > 0 && b.count as usize <= input.len());
    for step in &b.steps[..b.emitted as usize] {
        assert!(u32::from(step.word & !LIVE_CREDIT) <= b.count);
        assert!(step.restore <= INDIRECT_PROBE || step.restore == DIRECT_CALL);
    }
    b
}

fn last_gate(b: &Block) -> u64 {
    let i = b.emitted as usize - 1;
    let Op::Relative(Relative::Jump, dest) = decode(CACHE + i as u64 * 4, &b.code[i].to_le_bytes())
        .unwrap()
        .op
    else {
        panic!("missing exit")
    };
    dest - RUNTIME
}

#[test]
fn fixed_text_has_precise_recovery_before_and_after_the_debit() {
    for n in 1..=WORDS {
        let mut b = window(&[NOP; WORDS][..n]);
        b.fixed = 1;
        b.source[n - 1] = 0x1400_0000;
        translate(&mut b, CACHE, RUNTIME).unwrap();
        assert_eq!(b.count as usize, n);
        assert_eq!(b.guard, 0);
        assert_eq!(b.code[1], 0x1400_0005);
        assert!(b.steps[2..6].iter().map(|s| s.restore).eq([
            INDIRECT_PROBE,
            BEFORE_RESTORE,
            BEFORE_DEBIT,
            CHECK_DEBIT
        ]));
        assert_eq!(b.code[5] & 0xff00_001f, 0x3400_0012);
        assert_eq!(5 + ((b.code[5] >> 5) & 0x7ffff), b.emitted - 1);
        assert_eq!(b.steps[b.emitted as usize - 1].restore, CHECK_DEBIT);
        assert_eq!(b.code[b.emitted as usize - 1], 0xd420_0000 | (0x524 << 5));
    }
    for (generation, allowance) in [(0, 64), (1, 63)] {
        let mut b = window(&[NOP]);
        b.fixed = 1;
        b.generation = generation;
        b.allowance = allowance;
        assert_eq!(translate(&mut b, CACHE, RUNTIME), Err(Error::InvalidWindow));
    }
}

#[test]
fn a_physical_split_is_not_a_new_debit() {
    let mut page = window(&[NOP]);
    page.pc += 4092;
    translate(&mut page, CACHE, RUNTIME).unwrap();
    assert_eq!(last_gate(&page), RESUME);
    page.allowance = 1;
    translate(&mut page, CACHE, RUNTIME).unwrap();
    assert_eq!(last_gate(&page), ENTER);
    let full = build(&[NOP; 64]);
    assert_eq!((full.count, last_gate(&full)), (64, ENTER));
    let dense = build(&[0x9100_0610; 64]); // add x16,x16,#1
    assert!(dense.count < 64);
    assert_eq!(last_gate(&dense), RESUME);
    let pool = build(&[0x1000_0002; 64]); // ADR
    assert!(pool.count < 64);
    assert_eq!(last_gate(&pool), RESUME);
}

#[test]
fn store_writeback_and_link_have_exact_commit_points() {
    let b = build(&[0xf800_8601, 0xd63f_03c0, 0]); // str x1,[x16],#8; blr x30
    assert_eq!(b.count, 2);
    let expected = [
        (0, 18), // restore X17 at entry
        (0, 0),
        (0, 1),
        (0, 1),
        (0, 33), // original X16 live, X0 borrowed
        (1, 33), // writeback committed, X16 still authoritative
        (1, 1),
        (1, 1),
        (1, 0),
        (1, 18),
        (1, 18),
        (1, 18 | 64),
    ];
    assert_eq!(b.emitted as usize, expected.len() + 9);
    for (i, (word, restore)) in expected.into_iter().enumerate() {
        assert_eq!(b.steps[i], Step { word, restore }, "offset {}", i * 4);
    }
    assert_eq!(b.code[4], 0xf800_8601);
    assert_eq!(b.code[9], 0xaa1e_03f1); // capture X30 before updating it
    assert_eq!(b.code[126], PC as u32 + 8);
    assert!(b.steps[12..b.emitted as usize]
        .iter()
        .all(|s| s.restore == 132));
    assert_eq!(last_gate(&b), SLOW);
}

#[test]
fn stop_before_unreachable_bytes_and_reject_invalid_source() {
    assert!(Block::from_words(PC, &[]).is_err());
    assert!(Block::from_words(PC, &[NOP; WORDS + 1]).is_err());
    // An encoding with no model stops the block; the following words are
    // never reached and never compiled.
    const REFUSED: u32 = 0xc840_7c00;
    for edge in [0x1400_0000, 0x5400_0000, 0x3410_0010, 0x3708_0011] {
        let b = build(&[edge, REFUSED]);
        assert_eq!((b.count, last_gate(&b)), (1, ENTER));
    }
    let b = build(&[0xd61f_0200, REFUSED]);
    assert_eq!((b.count, last_gate(&b)), (1, SLOW));
    let b = build(&[0xd400_0001, REFUSED]);
    assert_eq!((b.count, last_gate(&b)), (1, SYSCALL));
    let mut b = window(&[NOP, NOP]);
    b.pc += 4092;
    assert_eq!(translate(&mut b, CACHE, RUNTIME), Err(Error::InvalidWindow));
    let mut b = window(&[0xc840_7c00]);
    assert_eq!(
        translate(&mut b, CACHE, RUNTIME),
        Err(Error::Unsupported(Family::Atomic))
    );
    assert_eq!(b.error, 0xc840_7c00);
    let mut b = window(&[NOP]);
    assert_eq!(
        translate(&mut b, u64::MAX - 3, 0),
        Err(Error::InvalidWindow)
    );
    assert_eq!(translate(&mut b, CACHE, 0), Err(Error::OutOfRange));
    let mut b = window(&[0x17e0_0000]); // B to a target below zero
    assert_eq!(translate(&mut b, CACHE, RUNTIME), Err(Error::Overflow));
    // Every refusal has its own status, so the kernel names what it refused.
    for error in [
        Error::InvalidWindow,
        Error::OutOfRange,
        Error::Overflow,
        Error::Unsupported(Family::Unknown),
        Error::Unsupported(Family::Unpredictable),
        Error::Unsupported(Family::System),
        Error::Unsupported(Family::Atomic),
        Error::Unsupported(Family::Memory),
    ] {
        assert_ne!(error.code(), 0, "{error:?}");
        for other in [
            Error::InvalidWindow,
            Error::OutOfRange,
            Error::Overflow,
            Error::Unsupported(Family::Unknown),
            Error::Unsupported(Family::Unpredictable),
            Error::Unsupported(Family::System),
            Error::Unsupported(Family::Atomic),
            Error::Unsupported(Family::Memory),
        ] {
            assert_eq!(error == other, error.code() == other.code(), "{error:?}");
        }
    }
}

// An undefined word is compiled, not refused: the guest executes the
// permanently undefined encoding and the application takes its own SIGILL
// at the original instruction, like any other recovered trap.
#[test]
fn undefined_words_compile_in_place_and_are_counted() {
    let b = build(&[0xffff_ffff]);
    assert_eq!((b.count, b.undefined, b.undefined_at), (1, 1, 0));
    // One emitted word, borrowing nothing, recovering to the original PC.
    assert_eq!(b.code[1], 0);
    assert_eq!(
        b.steps[1],
        Step {
            word: 0,
            restore: 0
        }
    );
    // A following instruction and a conditional exit still compile: the
    // guest reaches them only if the application handles the trap.
    let b = build(&[0x5400_0040, 0xffff_ffff, 0xd4a0_0001, NOP]);
    assert_eq!((b.count, b.undefined, b.undefined_at), (4, 2, 1));
    assert_eq!((b.code[2], b.code[3]), (0, 0));
    assert_eq!(
        b.steps[2],
        Step {
            word: 1,
            restore: 0
        }
    );
    assert_eq!(
        b.steps[3],
        Step {
            word: 2,
            restore: 0
        }
    );
    let b = build(&[NOP; 2]);
    assert_eq!((b.undefined, b.undefined_at), (0, 0));
}

#[test]
fn packed_literals_follow_code_with_at_most_one_alignment_word() {
    let mut alignments = [false; 2];
    for b in [
        build(&[NOP]),
        build(&[NOP, NOP]),
        build(&[0x1000_0010, 0x9c00_0001, 0x5800_0011, 0x5400_0040]),
        build(&[0x1000_0002; 64]),
    ] {
        alignments[b.emitted as usize % 2] = true;
        let start = (b.emitted + u32::from(b.guard)).next_multiple_of(2);
        let words = 2 * u32::from(b.literals);
        assert!(start + words <= b.code.len() as u32);
        let targets = b.code[..b.emitted as usize]
            .iter()
            .enumerate()
            .filter(|(_, ldr)| *ldr & 0xff00_0000 == 0x5800_0000)
            .map(|(site, ldr)| site as u32 + (ldr >> 5 & 0x7ffff));
        // Cold exits can reference literals reserved before later uses.
        let mut used = [false; 16];
        for target in targets {
            assert!((start..start + words).contains(&target));
            assert_eq!((target - start) % 2, 0);
            let slot = (target - start) as usize / 2;
            assert!(!used[slot]);
            used[slot] = true;
        }
        assert!(used[..b.literals as usize].iter().all(|v| *v));
    }
    assert_eq!(alignments, [true, true]);
    assert_eq!(build(&[0x1000_0002; 64]).literals, 16);
}

#[test]
fn publication_ends_a_logical_block_even_with_credit_to_spare() {
    for instruction in [0xd50b_7530, 0xd503_3f9f, 0xd503_3fdf, 0xd503_30df] {
        // IC IVAU X16, DSB SY, ISB SY and ISB #0
        let b = build(&[instruction, NOP]);
        assert_eq!((b.count, b.published, last_gate(&b)), (1, 1, ENTER));
        let original = b.code.iter().position(|&w| w == instruction).unwrap();
        assert_eq!(b.steps[original].word, 0);
        assert_eq!(b.steps[original + 1].word, 1);
    }
    let mut bad = window(&[NOP]);
    bad.fixed = 2;
    assert_eq!(
        translate(&mut bad, CACHE, RUNTIME),
        Err(Error::InvalidWindow)
    );
}

#[test]
fn exclusive_commit_is_recoverable_before_and_after_status_save() {
    // LDXP X16,X17,[X0] and STXP W4,X16,X17,[X0].
    let load = build(&[0xc87f_4410, NOP]);
    assert_eq!(load.results, [16, 17]);
    assert!(load.steps[..load.emitted as usize].contains(&Step {
        word: 1,
        restore: 129
    }));
    let store = build(&[0xc824_4410, NOP]);
    assert_eq!(store.results, [31, 4]);
    assert_eq!(store.count, 2);
    assert_eq!(last_gate(&store), RESUME);
    // An unpaired LDAXR + ADD + STLXR + CBNZ loop fuses into one fixed block.
    let mut fused = window(&[
        0xc85f_fc01, // ldaxr x1, [x0]
        0x9100_0422, // add x2, x1, #1
        0xc803_fc02, // stlxr w3, x2, [x0]
        0x35ff_ffa3, // cbnz w3, -12
    ]);
    fused.fixed = 1;
    translate(&mut fused, CACHE, RUNTIME).unwrap();
    assert_eq!(fused.count, 4);
    assert_eq!(fused.results, [1, 3]);
    assert!(fused.steps[..fused.emitted as usize].contains(&Step {
        word: 1,
        restore: crate::policy::LOADED_SINGLE
    }));
    assert!(fused.steps[..fused.emitted as usize].contains(&Step {
        word: 3,
        restore: crate::policy::STORED
    }));
    let code = &store.code[..store.emitted as usize];
    let physical = code.iter().position(|&w| w == 0xc826_0801).unwrap();
    let steps = &store.steps[physical..physical + 6];
    // Physical failure can retry. On success W6 alone proves the store
    // committed until it is saved, then the saved status is authoritative.
    assert!(steps.iter().map(|s| (s.word, s.restore)).eq([
        (0, 128),
        (0, 130),
        (0, 130),
        (0, 128),
        (0, 130),
        (1, 131)
    ]));
    let branch = code[physical + 1];
    assert_eq!(branch & 0xff00_001f, 0x3500_0006);
    let delta = ((branch << 8) as i32) >> 13;
    assert_eq!(code[(physical as i32 + 1 + delta) as usize], 0xc87f_1c06);
    // Reject a zero epoch even if TPIDRRO_EL0 is zero.
    let cbz = code
        .iter()
        .position(|&w| w & 0xff00_001f == 0xb400_0005)
        .unwrap();
    let fail = cbz + ((code[cbz] >> 5) & 0x7ffff) as usize;
    assert_eq!(code[fail], 0x5280_0026);
}

#[test]
fn guards_check_exact_words_whenever_they_fit_before_the_literal_pool() {
    for n in 1..=WORDS {
        let mut b = window(&[NOP; WORDS][..n]);
        b.pc += 4096 - (4 * n) as u64;
        b.source[n - 1] = 0x1400_0000;
        translate(&mut b, CACHE, RUNTIME).unwrap();
        let first = b.emitted as usize;
        let needed = 12 + 4 * n.div_ceil(2);
        let pool = b.code.len() - 2 * b.literals as usize;
        let end = first + b.guard as usize;
        let fail = end - 2;
        let target = |site: usize| {
            let pc = CACHE + 4 * site as u64;
            let instruction = decode(pc, &b.code[site].to_le_bytes()).unwrap();
            let Op::Relative(_, dest) = instruction.op else {
                panic!("not relative at {site}")
            };
            dest
        };
        let at = |i: usize| CACHE + i as u64 * 4;
        if first + needed > pool {
            assert_eq!(b.guard, 3, "{n} words");
            assert_eq!(b.code[first], SAVE_PAIR);
            assert_eq!(b.code[first + 1] & 0x9f00_001f, 0x1000_000e);
            assert_eq!(target(first + 1), CACHE - 32);
            assert_eq!(b.code[first + 2] >> 26, 5);
            assert_eq!(target(first + 2), RUNTIME + 0x1dc);
            continue;
        }
        assert_eq!(b.guard as usize, needed, "{n} words");
        assert_eq!(b.code[first + 1], 0x5100_0652); // sub w18,w18,#1
        assert_eq!(target(first + 2), at(first + 4));
        assert_eq!(b.code[first + 3], 0xd420_a480); // brk #0x524
        assert_eq!(target(first + 5), CACHE - 24);
        assert_eq!(target(first + 7), at(fail));
        let source = end.next_multiple_of(2) + 2 * b.literals as usize;
        for pair in 0..n.div_ceil(2) {
            let load = first + 8 + pair * 4;
            let bytes = if pair * 2 + 1 == n { 4 } else { 8 };
            let instruction = decode(at(load), &b.code[load].to_le_bytes()).unwrap();
            assert_eq!(instruction.word >> 30, if bytes == 4 { 2 } else { 3 });
            assert_eq!(target(load + 1), at(source + pair * 2));
            assert_eq!(target(load + 3), at(fail));
        }
        assert_eq!(target(end - 3), CACHE);
        assert_eq!(target(end - 1), RUNTIME + 0x184);
    }
}

#[test]
fn direct_links_record_the_target_literal_even_across_link_register_writes() {
    for (word, destinations) in [
        (0x1400_0002, [PC + 8, 0]),
        (0x9400_0002, [PC + 8, 0]),
        (0xd63f_03c0, [0, 0]),
    ] {
        let b = build(&[word]);
        for (
            Exit {
                site,
                literal,
                kind,
                ..
            },
            target,
        ) in b.links.into_iter().zip(destinations)
        {
            if target == 0 {
                assert_eq!([site, literal, kind], [0; 3]);
                continue;
            }
            assert_eq!(b.code[site as usize] >> 26, 5);
            assert_eq!(b.code[128 - 2 * literal as usize], target as u32);
        }
    }
    let mut page = window(&[NOP]);
    page.generation = 0;
    translate(&mut page, CACHE, RUNTIME).unwrap();
    assert_eq!(page.guard, 0);
    page.generation = 1;
    page.allowance = 12;
    translate(&mut page, CACHE, RUNTIME).unwrap();
    assert_eq!(page.guard, 0);
}

#[test]
fn a_direct_call_commits_lr_before_either_linked_or_slow_exit() {
    let b = build(&[0x1000_0000, 0x9400_0002]); // ADR then BL pc+8
    let Exit {
        site,
        literal,
        kind,
        ..
    } = b.links[0];
    assert_eq!(literal, b.literals);
    assert_eq!(kind, Link::Plain as u8);
    assert_eq!(b.code[128 - 2 * literal as usize], PC as u32 + 12);
    let i = site as usize;
    assert_eq!(b.code[i - 3] & 31, 30);
    assert_eq!(b.code[i - 2], save(TARGET));
    assert!(b.steps[i - 3..=i].iter().map(|s| s.restore).eq([
        0,
        DIRECT_CALL,
        DIRECT_CALL,
        (TARGET + 1) | TRANSFER
    ]));
}

#[test]
fn linked_conditions_can_bypass_only_their_own_spills() {
    for (word, taken) in [
        (0x5400_0041, Link::Cond19), // b.ne
        (0x3400_0051, Link::Cond19), // cbz w17
        (0x3708_0051, Link::Test14), // tbnz w17,#1
        (0x3400_0050, Link::Saved),  // cbz w16
        (0x3708_0052, Link::Saved),  // tbnz w18,#1
    ] {
        let b = build(&[word]);
        let e = b.links[0];
        assert_eq!(e.kind, taken as u8);
        assert_eq!(b.link_count, 1);
        assert_eq!(b.code[128 - 2 * e.literal as usize], PC as u32 + 8);
        let cond = usize::from(e.condition);
        let jump = usize::from(e.site);
        let at = |index: usize| CACHE + index as u64 * 4;
        let target = decode(at(cond), &b.code[cond].to_le_bytes()).unwrap();
        let first = if taken == Link::Saved {
            assert_eq!(b.steps[cond].restore, TARGET + 1);
            assert_eq!(b.code[cond] & 31, u32::from(TARGET));
            assert_eq!(b.code[cond + 1], restore(TARGET));
            assert_eq!(
                b.steps[cond + 1],
                Step {
                    word: 1,
                    restore: TARGET + 1
                }
            );
            jump - 1
        } else {
            assert_eq!(b.steps[cond], Step::default());
            assert_eq!(b.code[jump - 2], save(TARGET));
            assert_eq!(b.steps[jump - 2], Step::default());
            jump - 2
        };
        assert!(matches!(target.op,Op::Relative(_,dest) if dest==at(first)));
        assert_eq!(
            b.steps[jump],
            Step {
                word: 0,
                restore: TARGET + 1
            }
        );
    }
}

#[test]
fn anchor_spills_follow_the_input_and_output_of_the_original_word() {
    for (word, reads, writes) in [
        (0xf940_0010, false, true), // LDR X16,[X0]
        (0xa940_4002, false, true), // LDP X2,X16,[X0]
        (0xd280_0010, false, true), // MOVZ X16,#0
        (0xf900_0211, true, false), // STR X17,[X16]
        (0xeb30_63ff, true, false), // CMP SP,X16
        (0xd503_211f, true, false), // PACIA1716
        (0xd503_251f, true, true),  // CHKFEAT X16
        (0xf940_0210, true, true),  // LDR X16,[X16]
        (0xf280_0010, true, true),  // MOVK X16,#0
        (0xf800_8612, true, true),  // STR X18,[X16],#8
    ] {
        let b = build(&[word]);
        let at = b.code.iter().position(|&v| v == word).unwrap();
        let tmp = (b.steps[at].restore & 31) - 1;
        assert_eq!(b.code[at - 1] == slot(true, ANCHOR, tmp, ANCHOR), reads);
        assert_eq!(b.code[at + 1] == slot(false, ANCHOR, tmp, ANCHOR), writes);
        // Fault at the original word and stop immediately after its commit.
        for (step, live, done) in [(b.steps[at], reads, 0), (b.steps[at + 1], writes, 1)] {
            assert_eq!(step.word & !LIVE_CREDIT, done);
            assert_eq!(step.restore & LIVE_X16 != 0, live, "{word:08x}");
            assert_eq!(step.restore & 31, tmp + 1);
        }
    }
}

#[test]
fn reserved_address_and_load_keep_separate_fault_points() {
    for base in [ANCHOR, CREDIT] {
        for dst in [0, 15, TARGET, 30] {
            let adr = 0x9000_0000 | u32::from(base);
            let ldr = slot(true, dst, base, 91);
            let b = build(&[adr, ldr, NOP]);
            assert_eq!(b.code[1], save(dst));
            assert_eq!(b.code[3], slot(false, dst, ANCHOR, base));
            assert_eq!(b.code[4], slot(true, dst, dst, 91));
            assert_eq!(b.code[5], NOP);
            for (step, (word, restore)) in b.steps[1..=5].iter().zip([
                (0, 0),
                (0, dst + 1),
                (0, dst + 1),
                (1, dst + 1),
                (2, 0),
            ]) {
                assert_eq!(*step, Step { word, restore });
            }
        }
    }
}

#[test]
fn lookahead_stops_at_the_fetched_window_and_rejects_reserved_outputs() {
    let adr = 0x9000_0010;
    let mut b = window(&[adr]);
    b.source[1] = slot(true, TARGET, ANCHOR, 0);
    translate(&mut b, CACHE, RUNTIME).unwrap();
    assert_eq!(b.count, 1);
    assert_eq!(b.code[4], restore(TARGET));
    for op in [
        slot(false, TARGET, ANCHOR, 0),
        slot(true, TARGET, 8, 0),
        slot(true, CREDIT, ANCHOR, 0),
        slot(true, 31, ANCHOR, 0),
    ] {
        let b = build(&[adr, op]);
        assert_eq!(b.code[4], restore(TARGET));
        assert!(b.code[5..b.emitted as usize].contains(&op));
    }
    // Reloading into the same reserved register (e.g. outlined atomics) folds safely.
    let folded = build(&[adr, 0x3940_0210]); // adrp x16, ...; ldrb w16, [x16, #0]
    assert_eq!(folded.count, 2);
    assert_eq!(folded.code[4], 0x3940_0231); // ldrb w17, [x17, #0]
    assert_eq!(folded.code[5], slot(false, TARGET, ANCHOR, ANCHOR));
    assert_eq!(folded.code[6], restore(TARGET));

    // A following CBZ/CBNZ/TBZ/TBNZ on the same reserved register folds before restore(TARGET).
    let folded_cbz = build(&[adr, 0x3940_0210, 0x3400_0090, NOP]); // ...; cbz w16, +16; nop
    assert_eq!(folded_cbz.count, 4);
    assert_eq!(folded_cbz.code[4], 0x3940_0231); // ldrb w17, [x17, #0]
    assert_eq!(folded_cbz.code[5], slot(false, TARGET, ANCHOR, ANCHOR));
    assert_eq!(folded_cbz.code[6] & 0xff00_001f, 0x3400_0011); // cbz w17, side_exit
    assert_eq!(folded_cbz.code[7], restore(TARGET));
    assert_eq!(folded_cbz.code[8], NOP);
}

#[test]
fn consecutive_x16_and_x18_instructions_coalesce_spills() {
    // Go function prologue: ldr x16, [x28, #16]; sub x17, sp, #0x1a0; cmp x17, x16
    let ldr_x16 = 0xf940_0b90;
    let sub_x17 = 0xd106_83f1;
    let cmp_x16 = 0xeb10_023f;
    let b = build(&[ldr_x16, sub_x17, cmp_x16]);
    assert_eq!(b.count, 3);
    // Entry(1) + save(x0), mov(x0,x16), ldr, sub, cmp, store(x16), mov(x16,x0), restore(x0) = 9
    // plus split(5) = 14 emitted words (vs 19 uncoalesced).
    assert_eq!(b.code[1], save(0));
    assert_eq!(b.code[2], mov(0, ANCHOR));
    assert_eq!(b.code[3], ldr_x16);
    assert_eq!(b.code[4], sub_x17);
    assert_eq!(b.code[5], cmp_x16);
    assert_eq!(b.code[6], slot(false, ANCHOR, 0, ANCHOR));
    assert_eq!(b.code[7], mov(ANCHOR, 0));
    assert_eq!(b.code[8], restore(0));
    assert_eq!(
        b.steps[3],
        Step {
            word: 0,
            restore: 1
        }
    );
    assert_eq!(
        b.steps[4],
        Step {
            word: 1,
            restore: 1 | LIVE_X16
        }
    );
    assert_eq!(
        b.steps[5],
        Step {
            word: 2,
            restore: 1 | LIVE_X16
        }
    );
    assert_eq!(
        b.steps[6],
        Step {
            word: 3,
            restore: 1 | LIVE_X16
        }
    );
    assert_eq!(
        b.steps[7],
        Step {
            word: 3,
            restore: 1
        }
    );

    // Consecutive X18 instructions share one credit save/restore pair.
    let add_x18_a = 0x9100_0652; // add x18, x18, #1
    let add_x18_b = 0x9100_0a52; // add x18, x18, #2
    let b18 = build(&[add_x18_a, add_x18_b]);
    assert_eq!(b18.count, 2);
    assert_eq!(b18.code[1], slot(false, CREDIT, ANCHOR, 31));
    assert_eq!(b18.code[2], restore(CREDIT));
    assert_eq!(b18.code[3], add_x18_a);
    assert_eq!(b18.code[4], add_x18_b);
    assert_eq!(b18.code[5], save(CREDIT));
    assert_eq!(b18.code[6], slot(true, CREDIT, ANCHOR, 31));
    assert_eq!(
        b18.steps[3],
        Step {
            word: LIVE_CREDIT,
            restore: 0
        }
    );
    assert_eq!(
        b18.steps[4],
        Step {
            word: 1 | LIVE_CREDIT,
            restore: 0
        }
    );
}

#[test]
fn simultaneous_anchor_and_counter_spills_preserve_writeback() {
    let b = build(&[0xf800_8612, 0xd61f_0240]); // STR X18,[X16],#8; BR X18
    let store = b.code.iter().position(|w| *w == 0xf800_8612).unwrap();
    assert_eq!(
        b.steps[store],
        Step {
            word: LIVE_CREDIT,
            restore: LIVE_X16 | 1
        }
    );
    assert_eq!(
        b.steps[store + 1],
        Step {
            word: LIVE_CREDIT | 1,
            restore: LIVE_X16 | 1
        }
    );
    assert_eq!(b.steps[store + 5].word, LIVE_CREDIT | 1);
    assert_eq!(b.steps[store + 6].word, 1);
    assert_eq!(b.code[store + 7], slot(true, TARGET, ANCHOR, CREDIT));
    let dense = build(&[0xf800_8612; 64]);
    assert_eq!(last_gate(&dense), RESUME);
    assert!(dense.count > 0 && dense.count < 64);
}

#[test]
fn untaken_conditions_keep_one_budget_across_every_page_and_exit_split() {
    // No branch in this path is taken. Changing the alignment, access
    // proof or number of spills cannot move the next logical debit.
    for page_words in 1..=WORDS {
        for mode in 0..3 {
            for stride in [1, 2, 5, 16, 64] {
                let mut input = [NOP; WORDS];
                for (i, w) in input.iter_mut().enumerate().step_by(stride) {
                    *w = [0x5400_0041, 0x3500_0050, 0x3700_0052][i % 3];
                }
                let mut used = 0;
                while used < WORDS {
                    let pc = PC + 4096 - (page_words * 4) as u64 + (used * 4) as u64;
                    let end = if used < page_words { page_words } else { WORDS };
                    let mut b = Block::from_words(pc, &input[used..end]).unwrap();
                    b.allowance = (WORDS - used) as u32;
                    b.fixed = u8::from(mode == 0 && used == 0);
                    b.generation = u64::from(mode != 2);
                    translate(&mut b, CACHE, RUNTIME).unwrap();
                    assert!(b.count > 0 && b.count <= b.allowance);
                    let layout = crate::policy::pack((&b).into(), &b.steps).unwrap();
                    let terminal = b.steps[..b.emitted as usize]
                        .iter()
                        .position(|s| u32::from(s.word) == b.count && s.restore == 0)
                        .unwrap();
                    used += b.count as usize;
                    let remaining = WORDS - used;
                    let r = crate::policy::recover(
                        layout,
                        terminal as u32,
                        b.steps[terminal],
                        pc,
                        0,
                        7,
                        0,
                    );
                    assert_eq!(
                        (r.pc, r.remaining),
                        (pc + 4 * u64::from(b.count), remaining as u8)
                    );
                    let (gate, dest) = if remaining == 0 {
                        assert_eq!(
                            b.links[usize::from(b.link_count) - 1].site as usize,
                            terminal + 2
                        );
                        (terminal + 2, ENTER)
                    } else {
                        assert!(b.links[..usize::from(b.link_count)]
                            .iter()
                            .all(|e| e.condition != 0));
                        assert_eq!(b.code[terminal + 1], 0x5280_0011 | (remaining as u32) << 5);
                        (terminal + 4, RESUME)
                    };
                    assert_eq!(
                        decode(CACHE + gate as u64 * 4, &b.code[gate].to_le_bytes())
                            .unwrap()
                            .op,
                        Op::Relative(Relative::Jump, RUNTIME + dest)
                    );
                }
                assert_eq!(used, WORDS);
            }
        }
    }
}
