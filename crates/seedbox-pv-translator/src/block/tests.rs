use super::*;

const PC: u64 = 0x400000;
const RUNTIME: u64 = 0x1000_6000;
const CACHE: u64 = 0x1002_0200;
const NOP: u32 = 0xd503_201f;

fn window(input: &[u32]) -> Block {
    let mut block = Block {
        pc: PC,
        generation: 1,
        count: input.len() as u32,
        allowance: 64,
        emitted: 0,
        error: 0,
        source: [0; WORDS],
        steps: [Step {
            word: 255,
            restore: 255,
        }; EMITTED],
        results: [0; 2],
        literals: 0,
        literal_uses: [0; 16],
        published: 0,
        padding: [0; 12],
        code: [0; 128],
    };
    block.source[..input.len()].copy_from_slice(input);
    block
}

fn build(input: &[u32]) -> Block {
    let mut b = window(input);
    translate(&mut b, CACHE, RUNTIME).unwrap();
    assert!(b.count > 0 && b.count as usize <= input.len());
    for step in &b.steps[..b.emitted as usize] {
        assert!(u32::from(step.word) <= b.count);
        assert!(step.restore <= 131);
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
    assert_eq!(b.emitted as usize, expected.len());
    for (i, (word, restore)) in expected.into_iter().enumerate() {
        assert_eq!(b.steps[i], Step { word, restore }, "offset {}", i * 4);
    }
    assert_eq!(b.code[4], 0xf800_8601);
    assert_eq!(b.code[9], 0xaa1e_03f1); // capture X30 before updating it
    assert_eq!(b.code[126], PC as u32 + 8);
    assert_eq!(last_gate(&b), ENTER);
}

#[test]
fn stop_before_unreachable_bytes_and_reject_invalid_source() {
    for edge in [
        0x1400_0000,
        0xd61f_0200,
        0x5400_0000,
        0x3410_0010,
        0x3708_0011,
    ] {
        let b = build(&[edge, 0xffff_ffff]);
        assert_eq!((b.count, last_gate(&b)), (1, ENTER));
    }
    let b = build(&[0xd400_0001, 0xffff_ffff]);
    assert_eq!((b.count, last_gate(&b)), (1, SYSCALL));
    let mut b = window(&[NOP, NOP]);
    b.pc += 4092;
    assert_eq!(translate(&mut b, CACHE, RUNTIME), Err(Error::InvalidWindow));
    let mut b = window(&[0xffff_ffff]);
    assert_eq!(translate(&mut b, CACHE, RUNTIME), Err(Error::Unsupported));
    assert_eq!(b.error, 0xffff_ffff);
    let mut b = window(&[NOP]);
    assert_eq!(
        translate(&mut b, u64::MAX - 3, 0),
        Err(Error::InvalidWindow)
    );
    assert_eq!(translate(&mut b, CACHE, 0), Err(Error::OutOfRange));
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
        let start = b.emitted.next_multiple_of(2);
        let words = 2 * u32::from(b.literals);
        assert!(start + words <= b.code.len() as u32);
        for n in 0..usize::from(b.literals) {
            let site = b.literal_uses[n];
            let ldr = b.code[site as usize];
            assert_eq!(ldr & 0xff00_0000, 0x5800_0000);
            let relative = ldr >> 5 & 0x7ffff;
            assert_eq!(
                u32::from(site) + relative,
                start + words - 2 * (n as u32 + 1)
            );
        }
    }
    assert_eq!(alignments, [true, true]);
    assert_eq!(build(&[0x1000_0002; 64]).literals, 16);
}

#[test]
fn publication_ends_a_logical_block_even_with_credit_to_spare() {
    for instruction in [0xd50b_7530, 0xd503_3f9f] {
        // IC IVAU, X16 and DSB SY
        let b = build(&[instruction, NOP]);
        assert_eq!((b.count, b.published, last_gate(&b)), (1, 1, ENTER));
        let original = b.code.iter().position(|&w| w == instruction).unwrap();
        assert_eq!(b.steps[original].word, 0);
        assert_eq!(b.steps[original + 1].word, 1);
    }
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
    assert_eq!(store.results, [4, 31]);
    assert_eq!(last_gate(&store), RESUME);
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
}
