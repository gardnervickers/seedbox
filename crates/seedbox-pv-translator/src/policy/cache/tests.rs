extern crate std;

use super::*;
use crate::{
    aarch64::{decode, Op, Relative},
    block::translate,
    policy::{
        arena::Control,
        runtime::{configure, Failure, Frame, Return, Runtime, Trap},
        COMPILER, ENTER, RESUME, SYSCALL,
    },
};
use std::{boxed::Box, collections::BTreeMap, vec::Vec};

const BASE: u64 = 0x1000_0000;
const PC: u64 = 0x40_0000;
const IMAGE: u64 = BASE + 0x6000;
const RET: u32 = 0xd65f_03c0;
const PERIOD: u32 = 97;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Event {
    Sync(u32, u32),
    Release(u32, u32),
    Clear,
}

// Only storage and the three Linux operations are substituted. Fetch,
// compilation, packing, linking and recovery all run the production code.
#[derive(Default)]
struct Host {
    pages: BTreeMap<u32, Box<Page>>,
    events: Vec<Event>,
    length: u32,
}

impl Pages for Host {
    fn page(&mut self, off: u32) -> &mut Page {
        assert!((INDEX..self.length).contains(&off));
        self.pages
            .entry(off / PAGE as u32)
            .or_insert_with(|| Box::new([0; PAGE]))
    }
    fn pinned(&self, off: u32) -> Option<&Page> {
        self.pages.get(&(off / PAGE as u32)).map(Box::as_ref)
    }
    fn clear_index(&mut self) {
        for (&number, page) in &mut self.pages {
            if number * (PAGE as u32) < ARENA {
                page.fill(0);
            }
        }
        self.events.push(Event::Clear);
    }
    fn sync(&mut self, off: u32, len: u32) {
        assert!(self.pinned(off).is_some());
        assert!(off >= ARENA && off as usize % PAGE + len as usize <= PAGE);
        self.events.push(Event::Sync(off, len));
    }
    fn release(&mut self, off: u32, value: u32) {
        assert!((INDEX..TARGETS).contains(&off));
        write32(self, off, value).unwrap();
        self.events.push(Event::Release(off, value));
    }
}

fn system(capacity: u64) -> (Runtime, Host) {
    let cfg = configure(PERIOD.into(), 4096, capacity).unwrap();
    let mut state = Runtime::default();
    state.init(BASE, cfg, PERIOD);
    (
        state,
        Host {
            length: cfg.length,
            ..Host::default()
        },
    )
}

fn text(generation: u64) -> Mapping {
    Mapping {
        generation,
        present: 1,
        readable: 1,
        executable: 1,
        start_code: PC,
        end_code: PC + 0x20_0000,
        exec_file: 1,
        denied_writes: 1,
        ..Mapping::default()
    }
}

fn entry(generation: u64) -> Return {
    Return {
        generation,
        credits: PERIOD,
        ..Return::default()
    }
}

fn frame(pc: u64) -> Frame {
    Frame {
        pc,
        sp: 0x80_0000,
        pstate: 0xf000_0000,
        regs: core::array::from_fn(|i| 100 + i as u64),
    }
}

fn fetch(rt: &mut Runtime, h: &mut Host, pc: u64, words: &[u32], m: Mapping) -> (Block, Fetch) {
    let mut b = Block::from_words(pc, words).unwrap();
    rt.task.remaining = WORDS as u32;
    assert_eq!(rt.cache.fetch(&mut rt.task, &mut b, pc, m), Fetch::Read);
    let result = rt
        .cache
        .fetched(h, &mut rt.task, &b, b.count as i32 * 4, m.generation, 0);
    (b, result)
}

// Exercise a whole private compiler round trip. The kernel owns neither
// the initial application SP nor any values the compiler leaves behind.
fn compile(rt: &mut Runtime, h: &mut Host, pc: u64, words: &[u32], m: Mapping) -> (u32, Block) {
    let (mut b, f) = fetch(rt, h, pc, words, m);
    assert_eq!(f, Fetch::Compile);
    let before = frame(pc);
    let mut regs = before;
    let event = entry(m.generation);
    let a = rt.resume(h, &mut regs, event);
    assert_eq!(a.dispatch, 0);
    assert_eq!(regs.pc, BASE + u64::from(COMPILER));
    assert_eq!(
        (regs.regs[0], regs.regs[2], regs.sp),
        (BASE + 1024, IMAGE, IMAGE)
    );
    let dest = rt.cache.destination();
    assert_eq!(regs.regs[1], BASE + u64::from(dest + CODE));
    translate(&mut b, regs.regs[1], regs.regs[2]).unwrap();
    regs = frame(IMAGE + 0x150);
    regs.regs.fill(9);
    regs.sp = IMAGE - 100;
    assert_eq!(rt.trap(h, &regs, 0x522), Trap::Publish);
    assert!(!rt.interrupted(&mut regs));
    assert_eq!(regs, before);
    assert_eq!(
        rt.publish(h, pc, 0, &b, m.generation, 0),
        Failure::default()
    );
    assert_eq!(rt.task.ready, dest);
    let a = rt.resume(h, &mut regs, event);
    assert_eq!(a.dispatch, 1);
    assert_eq!(regs.pc, BASE + u64::from(dest + CODE));
    assert_eq!(regs.regs[16..19], [BASE, pc, PERIOD.into()]);
    assert_eq!((regs.pstate, regs.sp), (before.pstate, before.sp));
    (dest, b)
}

#[test]
fn publication_links_both_directions_and_releases_only_after_sync() {
    let (mut rt, mut h) = system(32);
    let target = PC + 64;
    let (first, b) = compile(&mut rt, &mut h, PC, &[0x1400_0010], text(1));
    let patch = first + CODE + 4 * u32::from(b.links[0].site - 2);
    assert_eq!(
        h.events,
        [
            Event::Sync(first + CODE, b.emitted * 4),
            Event::Release(bucket(PC), first)
        ]
    );
    let (second, back) = compile(&mut rt, &mut h, target, &[0x17ff_fff0], text(1));
    assert_eq!(
        &h.events[2..],
        &[
            Event::Sync(patch, 4),
            Event::Sync(second + CODE, back.emitted * 4),
            Event::Release(bucket(target), second)
        ]
    );
    for (at, to) in [
        (patch, second),
        (second + CODE + 4 * u32::from(back.links[0].site - 2), first),
    ] {
        let word = read32(&mut h, at).unwrap();
        let op = decode(at.into(), &word.to_le_bytes()).unwrap().op;
        assert_eq!(op, Op::Relative(Relative::Jump, u64::from(to + CODE + 16)));
    }
    assert_eq!(rt.cache.stats.compilations, 2);
    assert_eq!(
        rt.cache.stats.row_bytes,
        u64::from((b.emitted + back.emitted) * 2)
    );
}

#[test]
fn restoring_a_jit_version_refreshes_its_proof_and_promotes_the_old_slot() {
    let (mut rt, mut h) = system(32);
    let mut m = Mapping {
        shared: 1,
        ..text(1)
    };
    let (old, _) = compile(&mut rt, &mut h, PC, &[0x5280_0020, RET], m);
    m.generation = 2;
    let (new, _) = compile(&mut rt, &mut h, PC, &[0x5280_0040, RET], m);
    assert_eq!(read32(&mut h, bucket(PC)), Some(new));
    m.generation = 3;
    let (_, result) = fetch(&mut rt, &mut h, PC, &[0x5280_0020, RET], m);
    assert_eq!(result, Fetch::Hit);
    assert_eq!(rt.task.ready, old);
    assert_eq!(read32(&mut h, bucket(PC)), Some(old));
    assert_eq!(read32(&mut h, old + NEXT), Some(new));
    assert_eq!(read32(&mut h, new + NEXT), Some(0));
    assert_eq!(read32(&mut h, old + 8), Some(3));
    assert_eq!(
        (rt.cache.stats.compilations, rt.cache.stats.refreshes),
        (2, 1)
    );
}

#[test]
fn miss_payment_signal_and_syscall_paths_only_change_their_own_frame() {
    let (mut rt, mut h) = system(1);
    let mut regs = frame(PC);
    let mut c = Control {
        pc: PC,
        regs: regs.regs,
        remaining: 64,
        ..Control::default()
    };
    let mut e = entry(1);
    assert_eq!(rt.resume(&mut h, &mut regs, e).dispatch, 1);
    assert_eq!(regs.pc, IMAGE + ENTER);
    let mut original = regs;
    assert!(rt.syscall(&mut regs, 1, 2, 3).is_none());
    assert_eq!(regs, original);
    assert_eq!(rt.trap(&mut h, &regs, 0x521), Trap::Application);
    regs.pc = IMAGE + 0x144;
    regs.regs[9..15].fill(0);
    assert_eq!(rt.trap(&mut h, &regs, 0x521), Trap::Miss);
    assert!(rt.interrupted(&mut regs));
    rt.recover(&h, &mut regs, &c);
    assert_eq!(regs, frame(PC));
    let (base, b) = compile(&mut rt, &mut h, PC, &[0xd400_0001], text(1));
    regs = frame(BASE + u64::from(base + CODE + (b.emitted - 1) * 4));
    regs.regs[18] = 1;
    assert_eq!(rt.trap(&mut h, &regs, 0x524), Trap::Application);
    regs.regs[18] = 0;
    assert_eq!(rt.trap(&mut h, &regs, 0x524), Trap::Pay);
    assert!(rt.interrupted(&mut regs));
    let r = rt.recover(&h, &mut regs, &c);
    assert_eq!((regs.pc, r.remaining, r.credits), (PC, 0, 1));
    e.credits = rt.paid();
    assert_eq!(e.credits, PERIOD);
    assert_eq!(rt.resume(&mut h, &mut regs, e).remaining, 64);
    assert_eq!(regs.pc, IMAGE + RESUME);
    regs.pc = IMAGE + SYSCALL + 4;
    regs.regs[17] = PC + 4;
    assert_eq!(
        rt.syscall(&mut regs, c.regs[16], c.regs[17], c.regs[18]),
        Some(PERIOD)
    );
    assert_eq!(regs, frame(PC + 4));
    assert!(!rt.interrupted(&mut regs));
    regs.pc = PC;
    assert_eq!(rt.resume(&mut h, &mut regs, e).remaining, 1);
    c.remaining = 1;
    assert!(rt.interrupted(&mut regs));
    rt.recover(&h, &mut regs, &c);
    assert_eq!(regs.pc, PC);
    rt.task.transfer();
    original = regs;
    rt.resume(&mut h, &mut regs, e);
    assert_eq!((regs.pc, regs.regs[17]), (IMAGE + ENTER, original.pc));
    assert_eq!(rt.cache.stats.charges, 1);
}

#[test]
fn configuration_rejects_unrepresentable_or_overlapping_inputs() {
    assert_eq!(configure(1, 516, 0).unwrap().capacity, 65536);
    assert_eq!(
        configure(u32::MAX.into(), 40960, 1).unwrap().length,
        ARENA + 4096
    );
    assert_eq!(configure(1, 516, 65536).unwrap().length, ARENA + (8 << 20));
    for (period, image, slots) in [
        (0, 516, 1),
        (1 << 32, 516, 1),
        (1, 515, 1),
        (1, 40961, 1),
        (1, 516, 65537),
        (1, 516, u64::MAX),
    ] {
        assert!(configure(period, image, slots).is_none());
    }
}

#[test]
fn fetch_checks_execution_before_reading_and_never_crosses_a_page() {
    let (mut rt, mut h) = system(32);
    let mut b = Block::from_words(PC, &[RET]).unwrap();
    rt.task.remaining = 64;
    let m = text(6);
    for (pc, m, expected) in [
        (PC + 2, m, Fetch::Unaligned),
        (PC, Mapping::default(), Fetch::Unmapped),
        (PC, Mapping { executable: 0, ..m }, Fetch::Denied),
        (PC, Mapping { special: 1, ..m }, Fetch::Denied),
        (BASE + u64::from(ARENA), m, Fetch::Denied),
    ] {
        assert_eq!(rt.cache.fetch(&mut rt.task, &mut b, pc, m), expected);
    }
    let pc = PC + 4092;
    assert_eq!(rt.cache.fetch(&mut rt.task, &mut b, pc, m), Fetch::Read);
    assert_eq!((b.count, b.allowance, b.generation, b.fixed), (1, 64, 6, 1));
    for (n, gen, sw, expected) in [
        (3, 6, 0, Fetch::Truncated),
        (-1, 7, 0, Fetch::Retry),
        (4, 6, 1, Fetch::Retry),
    ] {
        assert_eq!(
            rt.cache.fetched(&mut h, &mut rt.task, &b, n, gen, sw),
            expected
        );
    }
    assert_eq!(rt.task.compile, 0);
    assert!(h.pages.is_empty());
    for proof in [
        Mapping { shared: 1, ..m },
        Mapping { writable: 1, ..m },
        Mapping { exec_file: 0, ..m },
        Mapping { revoked: 1, ..m },
        Mapping { hsm: 1, ..m },
        Mapping {
            denied_writes: 0,
            ..m
        },
        Mapping {
            end_code: PC + 4,
            ..m
        },
    ] {
        assert_eq!(rt.cache.fetch(&mut rt.task, &mut b, PC, proof), Fetch::Read);
        assert_eq!(b.fixed, 0);
    }
    let vdso = Mapping {
        vdso: 1,
        exec_file: 0,
        ..m
    };
    assert_eq!(rt.cache.fetch(&mut rt.task, &mut b, PC, vdso), Fetch::Read);
    assert_eq!(b.fixed, 1);
    rt.task.remaining = 3;
    assert_eq!(rt.cache.fetch(&mut rt.task, &mut b, PC, vdso), Fetch::Read);
    assert_eq!((b.fixed, b.count), (0, 3));
    let xom = Mapping { readable: 0, ..m };
    let (_, b) = compile(&mut rt, &mut h, PC, &[RET], xom);
    assert_eq!((b.fixed, b.generation, b.guard), (0, 0, 0));
    assert_eq!(rt.cache.stats.execute_only, 1);
}

#[test]
fn a_stale_compile_cannot_publish_or_report_a_spurious_unsupported_instruction() {
    for (generation, switches) in [(8, 0), (7, 1)] {
        let (mut rt, mut h) = system(32);
        let (mut b, _) = fetch(&mut rt, &mut h, PC, &[RET], text(7));
        let mut regs = frame(PC);
        rt.resume(&mut h, &mut regs, entry(7));
        assert!(!rt.interrupted(&mut regs));
        assert_eq!(regs, frame(PC));
        b.error = 0xff00_0001;
        b.count = 2;
        assert_eq!(
            rt.publish(&mut h, PC, 1, &b, generation, switches),
            Failure::default()
        );
        assert_eq!(rt.cache.stats.abandoned, 1);
        assert_eq!(
            rt.publish(&mut h, PC, 1, &b, 7, 0),
            Failure {
                pc: PC + 8,
                word: b.error,
                reason: 1
            }
        );
        assert_eq!(rt.publish(&mut h, PC, 0, &b, 7, 0).reason, 2);
        assert!(h.events.is_empty());
        assert_eq!(rt.cache.destination(), ARENA);
        assert_eq!(rt.task.ready, 0);
    }
}

#[test]
fn capacity_reset_erases_pending_links_and_restarts_publication_at_the_first_slot() {
    let (mut rt, mut h) = system(1);
    compile(&mut rt, &mut h, PC, &[0x1400_0010], text(1));
    h.events.clear();
    let (off, b) = compile(&mut rt, &mut h, PC + 64, &[RET], text(1));
    assert_eq!(off, ARENA);
    assert_eq!(
        h.events,
        [
            Event::Clear,
            Event::Sync(off + CODE, b.emitted * 4),
            Event::Release(bucket(PC + 64), off)
        ]
    );
    assert_eq!(read32(&mut h, bucket(PC)), Some(0));
    assert_eq!(
        read32(&mut h, TARGETS + 16 * ((PC as u32 >> 2) & (BUCKETS - 1))),
        Some(0)
    );
    assert_eq!(rt.cache.stats.resets, 1);
    let mut info = entry(2);
    info.revoked = 1;
    let mut regs = frame(PC);
    rt.resume(&mut h, &mut regs, info);
    assert_eq!(read32(&mut h, bucket(PC + 64)), Some(0));
    assert_eq!(rt.cache.stats.resets, 2);
    rt.resume(&mut h, &mut regs, info);
    assert_eq!(rt.cache.stats.resets, 2);
}

#[test]
fn variable_slots_pack_up_to_the_last_safe_page_offset_and_recover_from_pinned_bytes() {
    let (mut rt, mut h) = system(256);
    let mut prev = 0;
    let mut crossings = 0;
    for i in 0..96 {
        let pc = PC + i * 256;
        let mut words = [0x9100_0400; 64];
        let count = 1 + (i as usize * 11) % 64;
        words[count - 1] = RET;
        let (off, b) = compile(&mut rt, &mut h, pc, &words[..count], text(1));
        assert!(off as usize % PAGE <= PAGE - SLOT);
        assert!(off > prev);
        if prev != 0 && off % 4096 == 0 {
            crossings += 1;
        }
        prev = off;
        let before = h.pages.len();
        let c = Control {
            regs: frame(pc).regs,
            ..Control::default()
        };
        let mut regs = frame(BASE + u64::from(off + CODE + 6 * 4));
        regs.regs[16] = BASE;
        regs.regs[18] = 7;
        assert_eq!(b.count as usize, count);
        let r = rt.recover(&h, &mut regs, &c);
        assert_eq!(regs, frame(pc));
        assert_eq!((r.pc, r.remaining, r.credits), (pc, 64, 7));
        assert_eq!(h.pages.len(), before);
    }
    assert!(crossings > 3);
    assert_eq!(rt.cache.stats.resets, 0);
    assert_eq!(rt.cache.stats.compilations, 96);
}

#[test]
fn colliding_pcs_keep_distinct_versions_and_a_bounded_search() {
    let (mut rt, mut h) = system(32);
    let mut offsets = [0; CHAIN + 1];
    let pc = |i: usize| PC + i as u64 * 0x4_0010;
    for (i, at) in offsets.iter_mut().enumerate() {
        assert_eq!(bucket(pc(i)), bucket(PC));
        *at = compile(&mut rt, &mut h, pc(i), &[RET], text(1)).0;
    }
    let (_, result) = fetch(&mut rt, &mut h, pc(1), &[RET], text(1));
    assert_eq!(result, Fetch::Hit);
    assert_eq!(rt.task.ready, offsets[1]);
    assert_eq!(read32(&mut h, bucket(PC)), Some(offsets[1]));
    assert_eq!(read32(&mut h, offsets[1] + NEXT), Some(offsets[CHAIN]));
    assert_eq!(read32(&mut h, offsets[2] + NEXT), Some(offsets[0]));
    let before = rt.cache.stats.collisions;
    let (_, result) = fetch(&mut rt, &mut h, PC, &[RET], text(1));
    assert_eq!(result, Fetch::Compile);
    assert_eq!(rt.cache.stats.collisions - before, CHAIN as u64);
}

#[test]
fn invalid_output_cannot_reset_the_arena_or_publish_a_deferred_patch() {
    let (mut rt, mut h) = system(1);
    let (first, _) = compile(&mut rt, &mut h, PC, &[0x1400_0010], text(7));
    let to = PC + 64;
    for i in 0..9 {
        let (mut b, f) = fetch(&mut rt, &mut h, to, &[0x1400_0020], text(7));
        assert_eq!(f, Fetch::Compile);
        translate(
            &mut b,
            BASE + u64::from(rt.cache.destination() + CODE),
            IMAGE,
        )
        .unwrap();
        match i {
            0 => b.generation = 3,
            1 => b.pc += 4,
            2 => b.fixed = 0,
            3 => b.allowance -= 1,
            4 => b.links[0].site = b.emitted as u8,
            5 => b.links[0].kind = u8::MAX,
            6 => b.links[0].literal = 0,
            7 => b.links[0].kind = super::super::Link::Cond19 as u8,
            _ => b.steps[0].word = 100,
        }
        h.events.clear();
        assert_eq!(rt.publish(&mut h, to, 0, &b, 7, 0).reason, 2);
        assert!(h.events.is_empty(), "change {i}");
        assert_eq!(rt.cache.stats.resets, 0);
        assert_eq!(read32(&mut h, bucket(PC)), Some(first));
        assert_eq!(rt.cache.pending(to).pc, to);
    }
}

#[test]
fn returns_remember_both_known_and_future_targets_only_in_fixed_text() {
    use crate::policy::{RETURN_PROBE, RETURN_TRAP, SAVE_PAIR};
    for (early, fixed) in [(true, true), (false, true), (true, false), (false, false)] {
        let (mut rt, mut h) = system(16);
        let target = PC + 64;
        let publish_target = |rt: &mut Runtime, h: &mut Host| {
            let m = Mapping {
                shared: u8::from(!fixed),
                ..text(2)
            };
            compile(rt, h, target, &[0xd400_0001], m).0
        };
        let dest = early.then(|| publish_target(&mut rt, &mut h));
        let (at, b) = compile(&mut rt, &mut h, PC, &[0x9100_0400, RET], text(2));
        let i = b
            .code
            .windows(RETURN_PROBE.len())
            .position(|a| a == RETURN_PROBE)
            .unwrap();
        let first = at + CODE + i as u32 * 4;
        let trap = first + 16;
        assert_eq!(read32(&mut h, trap), Some(0xd420_0000 | (RETURN_TRAP << 5)));
        let control = Control {
            regs: frame(PC).regs,
            ..Control::default()
        };
        let mut regs = frame(BASE + u64::from(trap));
        regs.regs[17] = target;
        regs.regs[18] = 17;
        regs.regs[30] = target;
        assert_eq!(rt.trap(&mut h, &regs, RETURN_TRAP), Trap::Linked);
        assert_eq!(read32(&mut h, trap), Some(SAVE_PAIR));
        assert!(rt.interrupted(&mut regs));
        let restored = rt.recover(&h, &mut regs, &control);
        assert_eq!(
            (restored.pc, restored.remaining, restored.credits),
            (target, 0, 17)
        );
        assert_eq!(regs.regs[17], control.regs[17]);
        assert_eq!(regs.regs[30], target);
        let dest = dest.unwrap_or_else(|| publish_target(&mut rt, &mut h));
        if !fixed {
            assert_eq!(read32(&mut h, first), Some(RETURN_PROBE[0]));
            continue;
        }
        for (site, op, addr) in [
            (first, Relative::Literal, dest),
            (first + 8, Relative::Compare, dest + CODE + 12),
        ] {
            let w = read32(&mut h, site).unwrap();
            assert_eq!(
                decode(site.into(), &w.to_le_bytes()).unwrap().op,
                Op::Relative(op, addr.into())
            );
        }
        for ip in (first..=trap).step_by(4) {
            let mut regs = frame(BASE + u64::from(ip));
            regs.regs[17] = if ip == trap { target + 4 } else { 0 };
            regs.regs[18] = 7;
            regs.regs[30] = target + 4;
            let r = rt.recover(&h, &mut regs, &control);
            assert_eq!(regs.regs[30], target + 4);
            assert_eq!(regs.regs[17], control.regs[17]);
            assert_eq!(
                (r.pc, r.remaining),
                if ip == trap {
                    (target + 4, 0)
                } else {
                    (PC + 4, 63)
                }
            );
        }
    }
}
