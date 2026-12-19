use super::*;

const BASE: u64 = 0x40_0000;
const CACHE: u64 = BASE + PAGE as u64;

fn sample() -> Map {
    let mut rows = [Row::default(); CAP];
    rows[..4].copy_from_slice(&[
        Row {
            start: 0,
            end: 8,
            pc: 0,
            kind: LINEAR,
            reg: 0,
        },
        Row {
            start: 8,
            end: 20,
            pc: 8,
            kind: EXPAND,
            reg: 0,
        },
        Row {
            start: 20,
            end: 24,
            pc: 16,
            kind: RESTORE,
            reg: 30,
        },
        Row {
            start: 24,
            end: 4096,
            pc: 16,
            kind: LINEAR,
            reg: 0,
        },
    ]);
    Map { count: 4, rows }
}

#[test]
fn restart_never_enters_a_spill_or_the_middle_of_an_expansion() {
    let map = sample();
    assert!(map.valid());
    assert_eq!(map.rows[2].bytes(), [20, 0, 24, 0, 16, 0, RESTORE, 30]);
    for offset in (0..u64::from(PAGE)).step_by(4) {
        let r = map.recover(BASE, CACHE + offset, 0, 0);
        let (pc, entry) = match offset {
            0 | 4 => (offset, offset),
            8..20 => (8, 8),
            20 => (16, 24),
            _ => (offset - 8, offset),
        };
        assert_eq!(r.pc, BASE + pc);
        assert_eq!(r.spill, if offset == 20 { 30 } else { 31 });
        assert_eq!(map.dispatch(pc), Some(entry as u32));
    }
    for bad in [1, 12, 4088, 4092, 4096, u64::MAX - 3] {
        assert_eq!(map.dispatch(bad), None);
    }
    for gate in [0, 4, 8, 12, 16, 20] {
        let r = map.recover(BASE, BASE + DISPATCH + gate, BASE + 12, BASE + 40);
        let pc = match gate {
            0 | 4 => BASE + 12,
            8 | 12 | 16 => BASE + 36,
            _ => 0,
        };
        assert_eq!(r, Recovered { pc, spill: 31 });
    }
}

#[test]
fn malformed_maps_fail_before_the_first_dispatch() {
    for count in [0, 1, 3, 65, u32::MAX] {
        let mut m = sample();
        m.count = count;
        assert!(!m.valid());
    }
    for reg in 0..=u8::MAX {
        let mut m = sample();
        m.rows[2].reg = reg;
        assert_eq!(m.valid(), reg < 31 && !matches!(reg, 16 | 17));
    }
    for i in 0..10 {
        let mut m = sample();
        match i {
            0 => m.rows[0].start = 4,
            1 => m.rows[0].end = 5,
            2 => m.rows[0].pc = 4,
            3 => m.rows[1].kind = 8,
            4 => m.rows[1].reg = 12,
            5 => m.rows[1].pc = 4,
            6 => m.rows[2].pc = 12,
            7 => m.rows[3].pc = 32,
            8 => m.rows[3].end = 4092,
            _ => m.rows[3].end = 4100,
        }
        assert!(!m.valid(), "change {i}");
    }
}

fn fixture() -> (Probe, Frame) {
    let mut probe = Probe {
        base: 0,
        x16: 0,
        logical_pc: 0,
        charges: 12,
        redirects: 30,
        in_cache: 0,
        map: sample(),
    };
    let frame = Frame {
        regs: core::array::from_fn(|i| 0x8000 + i as u64),
        sp: 0x1a000,
        pc: BASE + 16,
        pstate: 0xf000_0000,
    };
    probe.start(BASE);
    (probe, frame)
}

#[test]
fn an_interrupt_restores_the_spill_once_and_preserves_the_application_frame() {
    let (mut p, mut frame) = fixture();
    let original = frame;
    p.enter(&mut frame);
    assert_eq!((frame.pc, frame.regs[16]), (BASE + DISPATCH, BASE + 24));
    assert_eq!((p.charges, p.redirects), (0, 1));
    p.recover(&mut frame);
    assert_eq!(frame, original);

    p.enter(&mut frame);
    frame.pc = CACHE + 20;
    frame.regs[16] = original.regs[30];
    frame.regs[30] = 0;
    p.recover(&mut frame);
    p.recover(&mut frame);
    assert_eq!(frame, original);
    assert_eq!(p.redirects, 2);
    p.start(BASE);
    assert_eq!(p.redirects, 0);
    frame.pc = BASE + 12;
    p.enter(&mut frame);
    assert_eq!(frame.pc, BASE + BAD_PC);
    assert_eq!(frame.regs, original.regs);
    assert_eq!(p.redirects, 0);
}

#[test]
fn a_probe_gate_requires_both_the_private_instruction_and_a_valid_successor() {
    for (gate, imm, action) in [(PROGRESS, 0x510, Gate::Payment), (FETCH, 0x511, Gate::Read)] {
        for next in [BASE, BASE - 4, BASE + 12, BASE + 16, BASE + 17, BASE + 20] {
            let (mut p, mut frame) = fixture();
            frame.regs[17] = next;
            let mut expected = frame;
            p.enter(&mut frame);
            frame.pc = BASE + gate;
            let saved = frame;
            assert_eq!(p.breakpoint(&mut frame, imm ^ 1), Gate::Application);
            assert_eq!(frame, saved);
            if next != BASE + 20 {
                assert_eq!(p.breakpoint(&mut frame, imm), Gate::Invalid);
                assert_eq!(frame, saved);
                assert_eq!(p.charges, 0);
            } else {
                assert_eq!(p.breakpoint(&mut frame, imm), action);
                expected.pc = next;
                assert_eq!(frame, expected);
                assert_eq!(p.charges, u64::from(action == Gate::Payment));
                frame.pc = BASE + gate;
                assert_eq!(p.breakpoint(&mut frame, imm), Gate::Application);
            }
        }
    }
    // Recovery at a gate rejects invalid X17 and misaligned PCs.
    for (pc, next) in [
        (BASE + DISPATCH + 8, 0),
        (BASE + PROGRESS, BASE + 16),
        (BASE + PAGE as u64 + 1, BASE + 20),
    ] {
        let (mut p, mut frame) = fixture();
        p.enter(&mut frame);
        frame.pc = pc;
        frame.regs[17] = next;
        p.recover(&mut frame);
        assert_eq!(frame.pc, 0);
    }
}

#[test]
fn probe_syscall_exposes_a_rewindable_logical_pc_only_at_the_svc_successor() {
    let (mut p, mut frame) = fixture();
    frame.regs[17] = frame.pc + 4;
    let mut expected = frame;
    p.enter(&mut frame);
    assert!(!p.syscall(&mut frame));
    frame.pc = BASE + DISPATCH + 8 + 4;
    assert!(p.syscall(&mut frame));
    expected.pc += 4;
    assert_eq!(frame, expected);
    frame.pc -= 4;
    p.enter(&mut frame);
    assert_eq!(frame.regs[16], BASE + 24);
    p.start(0);
    let untouched = frame;
    p.enter(&mut frame);
    p.recover(&mut frame);
    assert!(p.syscall(&mut frame));
    assert_eq!(frame, untouched);
}

#[test]
fn probe_checks_the_entire_image_and_row_copy_before_linux_access() {
    for bad in [0, BASE + 1, BASE + 2, u64::MAX - 3, u64::MAX - BAD_PC - 3] {
        assert_eq!(Probe::image_span(bad), None);
    }
    assert_eq!(Probe::image_span(BASE), Some(2 * PAGE + 24));
    for n in 1..=CAP as u64 {
        assert_eq!(Map::row_count(n, 0), Some(n as u32));
        assert_eq!(Map::row_count(n, 1 << 32), None);
    }
    for bad in [0, CAP as u64 + 1, (1 << 32) + 1, u64::MAX] {
        assert_eq!(Map::row_count(bad, 0), None);
    }
    let (mut p, _) = fixture();
    let mut map = sample();
    map.rows[0].pc = 1;
    assert!(!p.install(&map));
    assert!(p.map.valid());
    map = sample();
    map.rows[2].reg = 3;
    assert!(p.install(&map));
    map.rows[2].reg = 8;
    assert_eq!((p.map.rows[2].reg, map.rows[2].reg), (3, 8));
}

#[test]
fn a_misaligned_probe_read_completes_without_requesting_a_linux_read() {
    for low in 1..=3 {
        let (mut p, mut frame) = fixture();
        frame.regs[0] = BASE + low;
        frame.regs[17] = frame.pc + 4;
        let mut expected = frame;
        expected.pc += 4;
        p.enter(&mut frame);
        frame.pc = BASE + FETCH;
        assert_eq!(p.breakpoint(&mut frame, 0x511), Gate::ReadFault);
        assert_eq!(frame, expected);
        assert_eq!(p.charges, 0);
    }
}
