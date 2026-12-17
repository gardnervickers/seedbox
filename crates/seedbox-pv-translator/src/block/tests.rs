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
        padding: [0; 30],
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
