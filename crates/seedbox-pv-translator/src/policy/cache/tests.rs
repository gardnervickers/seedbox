extern crate std;

use super::*;
use crate::{
    aarch64::{decode, Family, Op, Relative},
    block::{translate, Error},
    policy::{
        arena::Control,
        mapping::configure,
        runtime::{
            Frame, Guest, Mm, Outcome, Reason, Return, Runtime, Shared, Stopped, ThreadState, Trap,
        },
        COMPILER, ENTER, RESUME, SYSCALL,
    },
};
use std::{boxed::Box, cell::RefCell, collections::BTreeMap, rc::Rc, vec::Vec};

const BASE: u64 = 0x1000_0000;
const PC: u64 = 0x40_0000;
const IMAGE: u64 = BASE + 0x6000;
const RET: u32 = 0xd65f_03c0;
const PERIOD: u32 = 97;

/// Where a Linux call that can sleep falls relative to a borrow of the
/// process-wide cache. A sibling thread of the same address space takes its
/// own borrow whenever one of those calls schedules.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Step {
    Borrow,
    Release,
    Sleeps(&'static str),
}

type Log = Rc<RefCell<Vec<Step>>>;

/// The shared cache as every thread of the address space reaches it.
struct Process<'a> {
    shared: &'a mut Shared,
    log: Log,
}

impl Mm for Process<'_> {
    fn with<R>(&mut self, act: impl FnOnce(&mut Shared) -> R) -> R {
        self.log.borrow_mut().push(Step::Borrow);
        let result = act(self.shared);
        self.log.borrow_mut().push(Step::Release);
        result
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Event {
    Sync(u32, u32),
    Release(u32, u32),
    Clear,
}

/// What a sibling thread of the same `mm_struct` does while this thread
/// sleeps in a cold page allocation: it can reset the shared index, as its
/// own publication does when the arena wraps, and publish its own block at
/// the destination this thread has not advanced yet.
#[derive(Clone, Copy)]
struct Sibling {
    reset: bool,
    publish_at: u32,
    pc: u64,
}

impl Sibling {
    fn run(self, h: &mut Host) {
        if self.reset {
            h.clear_index(INDEX_PAGES);
        }
        if self.publish_at != 0 {
            write64(h, self.publish_at, self.pc).unwrap();
        }
    }
}

// Only storage and Linux operations are substituted. Fetch,
// compilation, packing, linking and recovery all run the production code.
#[derive(Default)]
struct Host {
    pages: BTreeMap<u32, Box<Page>>,
    events: Vec<Event>,
    length: u32,
    control: Control,
    mapping: Mapping,
    now: Return,
    unavailable: bool,
    switch_on_alloc: bool,
    sibling: Option<Sibling>,
    log: Log,
    source: Vec<u32>,
    reads: Vec<(u64, u32)>,
    scratch: Option<Block>,
    charges: Vec<Frame>,
}

impl Stopped for Host {
    fn control(&self) -> &Control {
        &self.control
    }
    fn clear_epoch(&mut self) {
        self.control.epoch = 0;
    }
    fn observe(&self) -> Return {
        self.now
    }
}

impl Guest for Host {
    fn mapping(&mut self, _: u64) -> Mapping {
        // Linux takes the mapping lock, which it can sleep on.
        self.log.borrow_mut().push(Step::Sleeps("mapping"));
        self.mapping
    }
    fn read(&mut self, pc: u64, dst: &mut [u32; WORDS], count: u32) -> i32 {
        // Reading application text can fault.
        self.log.borrow_mut().push(Step::Sleeps("read"));
        self.reads.push((pc, count));
        let n = (count as usize).min(self.source.len());
        dst[..n].copy_from_slice(&self.source[..n]);
        4 * n as i32
    }
    fn stage(&mut self, b: &Block) {
        self.scratch = Some(b.clone());
    }
    fn compiled(&self) -> Block {
        self.scratch.clone().unwrap()
    }
    fn charge(&mut self, frame: &Frame) {
        // A progress charge can yield the CPU to a sibling thread.
        self.log.borrow_mut().push(Step::Sleeps("charge"));
        self.charges.push(*frame);
    }
}

impl Host {
    fn resume(&mut self, rt: &mut Runtime, regs: &mut Frame, e: Return) -> Control {
        self.now = e;
        let mut control = self.control;
        rt.resume_logical(self, regs, &mut control, e);
        self.control = control;
        self.control
    }
}

impl Pinned for Host {
    fn length(&self) -> u32 {
        self.length
    }
    fn pinned(&self, at: Location) -> Option<&Page> {
        self.pages.get(&at.slot).map(Box::as_ref)
    }
    fn clear_index(&mut self, count: u32) {
        for (_, page) in self.pages.range_mut(..count) {
            page.fill(0);
        }
        self.events.push(Event::Clear);
    }
}

impl Pages for Host {
    fn pin(&mut self, at: Location) -> Option<&mut Page> {
        assert!((INDEX..self.length).contains(&at.offset()));
        if self.unavailable && !self.pages.contains_key(&at.slot) {
            return None;
        }
        if !self.pages.contains_key(&at.slot) {
            // Linux can sleep in shmem_read_mapping_page and run a sibling
            // thread of the same address space before the page is pinned.
            self.log.borrow_mut().push(Step::Sleeps("pin"));
            if self.switch_on_alloc {
                self.now.switches += 1;
                self.switch_on_alloc = false;
            }
            if let Some(action) = self.sibling.take() {
                self.now.switches += 1;
                action.run(self);
            }
        }
        Some(
            self.pages
                .entry(at.slot)
                .or_insert_with(|| Box::new([0; PAGE])),
        )
    }
    fn writable(&mut self, at: Location) -> Option<&mut Page> {
        assert!((INDEX..self.length).contains(&at.offset()));
        self.pages.get_mut(&at.slot).map(Box::as_mut)
    }
    fn sync(&mut self, at: Location, len: u32) -> Option<()> {
        assert!(self.pinned(at).is_some());
        assert!(at.offset() >= ARENA && at.within + len <= PAGE_BYTES);
        self.events.push(Event::Sync(at.offset(), len));
        Some(())
    }
    fn release(&mut self, at: Location, value: u32) -> Option<()> {
        let off = at.offset();
        assert!((INDEX..TARGETS).contains(&off));
        write32(self, off, value)?;
        self.events.push(Event::Release(off, value));
        Some(())
    }
}

fn system(capacity: u64) -> (Runtime, Host) {
    let cfg = configure(PERIOD.into(), 4096, capacity).unwrap();
    let mut state = Runtime::default();
    let mut control = Control::default();
    state.init(BASE, cfg, u64::MAX, &mut control);
    (
        state,
        Host {
            length: cfg.length,
            control,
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
    rt.thread.task.remaining = WORDS as u32;
    assert_eq!(
        rt.shared.cache.fetch(&mut rt.thread.task, &mut b, pc, m),
        Fetch::Read
    );
    let result = rt.shared.cache.fetched(
        h,
        &mut rt.thread.task,
        &b,
        b.count as i32 * 4,
        m.generation,
        0,
    );
    (b, result)
}

// Exercise a whole private compiler round trip. The kernel owns neither
// the initial application SP nor any values the compiler leaves behind.
fn compile(rt: &mut Runtime, h: &mut Host, pc: u64, words: &[u32], m: Mapping) -> (u32, Block) {
    compile_with_credit(rt, h, pc, words, m, PERIOD)
}

fn compile_with_credit(
    rt: &mut Runtime,
    h: &mut Host,
    pc: u64,
    words: &[u32],
    m: Mapping,
    credit: u32,
) -> (u32, Block) {
    let (mut b, f) = fetch(rt, h, pc, words, m);
    assert_eq!(f, Fetch::Compile);
    let before = frame(pc);
    let mut regs = before;
    let event = entry(m.generation);
    let before_control = h.control;
    let a = h.resume(rt, &mut regs, event);
    assert_eq!(a.regs, before_control.regs);
    assert_eq!(a.generation, m.generation);
    assert_eq!(regs.pc, BASE + u64::from(COMPILER));
    assert_eq!(
        (regs.regs[0], regs.regs[2], regs.sp),
        (BASE + 1024, IMAGE, IMAGE)
    );
    let dest = rt.shared.cache.destination();
    assert_eq!(regs.regs[1], BASE + u64::from(dest + CODE));
    translate(&mut b, regs.regs[1], regs.regs[2]).unwrap();
    regs = frame(IMAGE + 0x150);
    regs.regs.fill(9);
    regs.sp = IMAGE - 100;
    regs.regs[0] = 0;
    h.scratch = Some(b.clone());
    h.now.generation = m.generation;
    assert_eq!(rt.breakpoint(h, &mut regs, 0x522), Outcome::default());
    assert_eq!(regs, before);
    assert_eq!(rt.thread.task.ready, dest);
    let a = h.resume(rt, &mut regs, event);
    assert_eq!(a.pc, before.pc);
    assert_eq!(a.regs[16..19], before.regs[16..19]);
    assert_eq!(a.remaining, b.allowance);
    assert_eq!(regs.pc, BASE + u64::from(dest + CODE));
    assert_eq!(regs.regs[16..19], [BASE, pc, credit.into()]);
    assert_eq!((regs.pstate, regs.sp), (before.pstate, before.sp));
    (dest, b)
}

#[test]
fn cache_addresses_exclude_control_and_never_cross_a_page_on_sync() {
    let (_, mut h) = system(1);
    for off in [0, INDEX - 1, h.length, u32::MAX] {
        assert_eq!(Location::new(off, h.length), None);
        assert!(bytes(&mut h, off).is_none());
    }
    assert!(Location::new(INDEX, h.length - 1).is_none());
    for off in INDEX..h.length {
        let at = Location::new(off, h.length).unwrap();
        assert_eq!(at.offset(), off);
        assert_eq!(at.slot * PAGE_BYTES + INDEX + at.within, off);
        assert_eq!(at.slot < INDEX_PAGES, off < ARENA);
    }
    let last = h.length - 4;
    for (off, size) in [
        (INDEX, 4),
        (ARENA, 0),
        (ARENA, 5),
        (ARENA + 1, 4),
        (last, 8),
        (last, u32::MAX),
    ] {
        assert_eq!(sync(&mut h, off, size), None);
    }
    assert!(h.events.is_empty() && h.pages.is_empty());
    // Only an explicit pin allocates; every other access needs a live page.
    assert_eq!(write32(&mut h, last, 0x1234), None);
    pin(&mut h, last).unwrap();
    write32(&mut h, last, 0x1234).unwrap();
    sync(&mut h, last, 4).unwrap();
    assert_eq!(h.events, [Event::Sync(last, 4)]);
}

#[test]
fn publication_links_both_directions_and_releases_only_after_sync() {
    check_links(false);
    check_links(true);
}

fn check_links(far: bool) {
    let (mut rt, mut h) = system(if far { 0 } else { 32 });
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
    if far {
        // Exercise both ends of the actual default range without filling it.
        rt.shared.cache.cursor = h.length - PAGE_BYTES;
    }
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
        let word = resident32(&h, at).unwrap();
        let op = decode(at.into(), &word.to_le_bytes()).unwrap().op;
        assert_eq!(op, Op::Relative(Relative::Jump, u64::from(to + CODE + 16)));
    }
    assert_eq!(rt.shared.cache.stats.compilations, 2);
    assert_eq!(
        rt.shared.cache.stats.row_bytes,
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
    assert_eq!(resident32(&h, bucket(PC)), Some(new));
    m.generation = 3;
    let (_, result) = fetch(&mut rt, &mut h, PC, &[0x5280_0020, RET], m);
    assert_eq!(result, Fetch::Hit);
    assert_eq!(rt.thread.task.ready, old);
    assert_eq!(resident32(&h, bucket(PC)), Some(old));
    assert_eq!(resident32(&h, old + NEXT), Some(new));
    assert_eq!(resident32(&h, new + NEXT), Some(0));
    assert_eq!(resident32(&h, old + 8), Some(3));
    assert_eq!(
        (
            rt.shared.cache.stats.compilations,
            rt.shared.cache.stats.refreshes
        ),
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
    let e = entry(1);
    assert_eq!(h.resume(&mut rt, &mut regs, e).remaining, 0);
    assert_eq!(regs.pc, IMAGE + ENTER);
    let mut original = regs;
    assert!(!rt.syscall(&mut regs, &c));
    assert_eq!(regs, original);
    assert_eq!(rt.trap(&h, &regs, 0x521), None);
    regs.pc = IMAGE + 0x144;
    regs.regs[9..15].fill(0);
    assert_eq!(rt.trap(&h, &regs, 0x521), Some(Trap::Miss));
    assert!(rt.interrupted(&mut regs));
    rt.recover(&h, &mut regs, &c);
    assert_eq!(regs, frame(PC));
    let (base, b) = compile(&mut rt, &mut h, PC, &[0xd400_0001], text(1));
    regs = frame(BASE + u64::from(base + CODE + (b.emitted - 1) * 4));
    regs.regs[18] = 1;
    assert_eq!(rt.trap(&h, &regs, 0x524), None);
    regs.regs[18] = 0;
    assert_eq!(rt.trap(&h, &regs, 0x524), Some(Trap::Pay));
    assert!(rt.interrupted(&mut regs));
    let r = rt.recover(&h, &mut regs, &c);
    assert_eq!((regs.pc, r.remaining, r.credits), (PC, 0, 1));
    rt.paid();
    assert_eq!(h.resume(&mut rt, &mut regs, e).remaining, 64);
    assert_eq!((regs.pc, regs.regs[18]), (IMAGE + RESUME, PERIOD.into()));
    regs.pc = IMAGE + SYSCALL + 4;
    regs.regs[17] = PC + 4;
    assert!(rt.syscall(&mut regs, &c));
    assert_eq!(regs, frame(PC + 4));
    assert!(!rt.interrupted(&mut regs));
    regs.pc = PC;
    assert_eq!(h.resume(&mut rt, &mut regs, e).remaining, 1);
    c.remaining = 1;
    assert!(rt.interrupted(&mut regs));
    rt.recover(&h, &mut regs, &c);
    assert_eq!(regs.pc, PC);
    rt.thread.task.transfer();
    original = regs;
    h.resume(&mut rt, &mut regs, e);
    assert_eq!((regs.pc, regs.regs[17]), (IMAGE + ENTER, original.pc));
    assert_eq!(rt.shared.cache.stats.charges, 1);
}

// Model the dispatcher's exact live register set at its two BRK sites.
fn dispatch_gate(h: &mut Host, regs: &mut Frame, offset: u64, credit: u64) {
    h.control.pc = regs.regs[17];
    h.control.regs[9..15].copy_from_slice(&regs.regs[9..15]);
    regs.regs[9..15].fill(0);
    regs.regs[18] = credit;
    regs.pc = IMAGE + offset;
}

#[test]
fn source_cursor_never_becomes_the_application_pc_or_x17() {
    let pc = PC + 4096 - 64 * 4;
    for ip in (0xb0..0x140).step_by(4).chain([0x144]) {
        let (mut rt, mut h) = system(32);
        let mut regs = frame(pc);
        h.resume(&mut rt, &mut regs, entry(1));
        dispatch_gate(&mut h, &mut regs, ip, 3);
        h.control.remaining = 64;
        // The final post-indexed load advances to the next page.
        regs.regs[17] = PC + 4096;
        if ip == 0x144 {
            let result = rt.breakpoint(&mut h, &mut regs, 0x521);
            assert_eq!((result.reason, result.pc), (Reason::Unmapped, pc));
        } else {
            rt.interrupt(&mut h, &mut regs);
        }
        assert_eq!(regs, frame(pc), "interrupted at {ip:#x}");
        assert_eq!(rt.thread.task.remaining, 64);
        assert!(h.charges.is_empty());
    }
}

#[test]
fn payment_miss_and_compiler_round_trip_charge_the_application_once() {
    let (mut rt, mut h) = system(32);
    assert_eq!(h.control.ctr, !(1 << 29));
    let pc = PC + 4092;
    let original = frame(pc);
    let mut regs = original;
    h.resume(&mut rt, &mut regs, entry(1));
    let untouched = regs;
    assert_eq!(
        rt.breakpoint(&mut h, &mut regs, 0x520).reason,
        Reason::Application
    );
    assert_eq!(regs, untouched);
    dispatch_gate(&mut h, &mut regs, 0x140, 1);
    assert_eq!(rt.breakpoint(&mut h, &mut regs, 0x520), Outcome::default());
    rt.interrupt(&mut h, &mut regs);
    assert_eq!(regs, original);
    assert_eq!(h.charges, [original]);

    let c = h.resume(&mut rt, &mut regs, entry(1));
    assert_eq!((regs.pc, c.remaining), (IMAGE + RESUME, 64));
    assert_eq!(regs.regs[18], u64::from(PERIOD));
    h.mapping = text(1);
    h.now.generation = 1;
    h.source.push(RET);
    dispatch_gate(&mut h, &mut regs, 0x144, PERIOD.into());
    assert_eq!(rt.breakpoint(&mut h, &mut regs, 0x521), Outcome::default());
    assert_eq!(regs, original);
    assert_eq!(h.reads, [(pc, 1)]);
    h.resume(&mut rt, &mut regs, entry(1));
    assert_eq!(regs.pc, BASE + u64::from(COMPILER));
    let b = h.scratch.as_mut().unwrap();
    assert_eq!((b.pc, b.count, b.source[0], b.allowance), (pc, 1, RET, 64));
    translate(b, regs.regs[1], regs.regs[2]).unwrap();
    regs.pc = IMAGE + 0x150;
    regs.regs[0] = 0;
    assert_eq!(rt.breakpoint(&mut h, &mut regs, 0x522), Outcome::default());
    assert_eq!(regs, original);
    let dest = rt.thread.task.ready;
    assert_ne!(dest, 0);
    h.resume(&mut rt, &mut regs, entry(1));
    assert_eq!(regs.pc, BASE + u64::from(dest + CODE));
    assert_eq!(regs.regs[18], u64::from(PERIOD));
    assert_eq!(h.charges, [original]);
    assert_eq!(rt.shared.cache.stats.charges, 1);
}

#[test]
fn miss_faults_and_interrupted_reads_never_stage_code_or_recharge() {
    let pc = PC + 4092;
    let m = text(1);
    for (pc, mapping, generation, switches, reason, reads) in [
        (pc + 2, m, 1, 0, Reason::Unaligned, 0),
        (pc, Mapping::default(), 1, 0, Reason::Unmapped, 0),
        (pc, Mapping { executable: 0, ..m }, 1, 0, Reason::Denied, 0),
        (pc, m, 1, 0, Reason::Truncated, 1),
        (pc, m, 2, 0, Reason::Handled, 1),
        (pc, m, 1, 1, Reason::Handled, 1),
    ] {
        let (mut rt, mut h) = system(32);
        h.mapping = mapping;
        let mut regs = frame(pc);
        rt.thread.task.remaining = 7;
        h.resume(&mut rt, &mut regs, entry(1));
        h.now = Return {
            generation,
            switches,
            ..Return::default()
        };
        dispatch_gate(&mut h, &mut regs, 0x144, 3);
        let result = rt.breakpoint(&mut h, &mut regs, 0x521);
        assert_eq!(result.reason, reason);
        assert_eq!(result.pc, if reason == Reason::Handled { 0 } else { pc });
        assert_eq!(regs, frame(pc));
        assert_eq!(h.reads.len(), reads);
        assert!(h.scratch.is_none() && h.pages.is_empty() && h.charges.is_empty());
        assert_eq!((rt.thread.task.compile, rt.thread.task.ready), (0, 0));
        let c = h.resume(
            &mut rt,
            &mut regs,
            Return {
                switches,
                ..entry(generation)
            },
        );
        assert_eq!(
            (regs.pc, regs.regs[18], c.remaining),
            (IMAGE + RESUME, 3, 7)
        );
    }
}

#[test]
fn private_faults_preserve_reservations_and_paid_work_only_across_uninterrupted_returns() {
    let end = BASE + u64::from(configure(PERIOD.into(), 4096, 1).unwrap().length);
    for (address, switches, signal, epoch) in [
        (BASE, 0, false, 10),
        (IMAGE, 0, false, 10),
        (BASE + u64::from(INDEX), 0, false, 10),
        (end - 1, 0, false, 10),
        (end, 0, false, 0),
        (BASE - 1, 0, false, 0),
        (PC, 0, false, 0),
        (IMAGE, 1, false, 0),
        (IMAGE, 0, true, 0),
    ] {
        let (mut rt, mut h) = system(1);
        let mut regs = frame(PC);
        rt.thread.task.remaining = 7;
        h.resume(&mut rt, &mut regs, entry(1));
        regs.regs[18] = 3;
        h.control.epoch = 9;
        rt.memory_fault(address);
        rt.interrupt(&mut h, &mut regs);
        assert_eq!(regs, frame(PC));
        if signal {
            rt.transfer(&mut h);
        }
        let c = h.resume(
            &mut rt,
            &mut regs,
            Return {
                switches,
                epoch: 9,
                ..entry(1)
            },
        );
        assert_eq!((c.epoch, c.remaining), (epoch, if signal { 0 } else { 7 }));
        assert_eq!(regs.regs[18], 3);
        assert!(h.charges.is_empty());
    }
}

#[test]
fn a_compiler_stack_fault_retries_from_the_saved_application_frame() {
    let (mut rt, mut h) = system(1);
    let mut regs = frame(PC);
    assert_eq!(
        fetch(&mut rt, &mut h, PC, &[RET], text(1)).1,
        Fetch::Compile
    );
    h.resume(&mut rt, &mut regs, entry(1));
    assert_eq!(regs.pc, BASE + u64::from(COMPILER));
    h.control.epoch = 9;
    regs.regs.fill(0);
    rt.memory_fault(regs.sp - 16);
    rt.interrupt(&mut h, &mut regs);
    assert_eq!(regs, frame(PC));
    let c = h.resume(
        &mut rt,
        &mut regs,
        Return {
            epoch: 9,
            ..entry(1)
        },
    );
    assert_eq!((regs.pc, c.epoch, c.remaining), (IMAGE + RESUME, 10, 64));
    assert!(h.charges.is_empty() && h.events.is_empty());
}

#[test]
fn invalid_spilled_credit_cannot_wrap_the_next_debit() {
    for (saved, expected) in [(0, 1), (7, 7), (PERIOD + 1, 1), (u32::MAX, 1)] {
        let (mut rt, mut h) = system(1);
        let (off, b) = compile(&mut rt, &mut h, PC, &[0xf800_8612, RET], text(1));
        let live = b
            .steps
            .iter()
            .position(|s| s.word & crate::policy::LIVE_CREDIT != 0)
            .unwrap();
        let mut regs = frame(BASE + u64::from(off + CODE) + 4 * live as u64);
        h.control.saved_credit = saved.into();
        rt.interrupt(&mut h, &mut regs);
        assert_eq!(regs.pc, PC);
        h.resume(&mut rt, &mut regs, entry(1));
        assert_eq!(regs.regs[18], expected);
        assert!(h.charges.is_empty());
    }
}

#[test]
fn final_return_writes_only_the_dispatch_fields_and_ignores_user_credit() {
    let (mut rt, mut h) = system(1);
    let mut regs = frame(PC);
    h.control = Control {
        regs: [u64::MAX; 31],
        saved_credit: u64::MAX,
        remaining: u32::MAX,
        resumes: 27,
        address: 0x2000,
        shape: 8,
        epoch: 12,
        value: [42, 43],
        ..h.control
    };
    let mut expected = h.control;
    expected.regs[16..19].copy_from_slice(&regs.regs[16..19]);
    expected.pc = PC;
    expected.generation = 7;
    expected.epoch = 0;
    expected.remaining = 0;
    assert_eq!(h.resume(&mut rt, &mut regs, entry(7)), expected);
    assert_eq!(regs.regs[18], u64::from(PERIOD));
}

#[test]
fn final_recovery_preserves_a_frame_already_edited_by_linux() {
    for work in [false, true] {
        for credit in [1, PERIOD] {
            let (mut rt, mut h) = system(1);
            let mut logical = frame(PC);
            let mut regs = logical;
            h.resume(&mut rt, &mut regs, entry(1));
            regs.regs[18] = credit.into();
            if work {
                rt.interrupt(&mut h, &mut regs);
                assert_eq!(regs, logical);
                rt.transfer(&mut h);
                logical = Frame {
                    pc: PC + 4,
                    sp: logical.sp - 16,
                    regs: core::array::from_fn(|i| u64::MAX - i as u64),
                    pstate: 0xa000_0000,
                };
                regs = logical;
            }
            // The masked return also runs on the path with no pending work.
            rt.interrupt(&mut h, &mut regs);
            assert_eq!(regs, logical);
            let c = h.resume(&mut rt, &mut regs, entry(1));
            assert_eq!((regs.pc, c.pc, c.remaining), (IMAGE + ENTER, logical.pc, 0));
            assert_eq!(regs.regs[18], u64::from(credit));
            rt.interrupt(&mut h, &mut regs);
            assert_eq!(regs, logical);
            assert!(h.charges.is_empty());
        }
    }
}

#[test]
fn syscall_preserves_partial_credit_through_restart_and_redirection() {
    for (pc, transfer, left) in [(PC + 4, false, 0), (PC, false, 1), (PC, true, 0)] {
        let (mut rt, mut h) = system(1);
        let mut regs = frame(PC);
        h.resume(&mut rt, &mut regs, entry(1));
        assert_eq!(regs.regs[18], u64::from(PERIOD));
        regs.pc = IMAGE + SYSCALL + 4;
        regs.regs[17] = PC + 4;
        for credit in [0, PERIOD + 1] {
            regs.regs[18] = credit.into();
            let invalid = regs;
            assert!(!rt.syscall(&mut regs, &h.control));
            assert_eq!(regs, invalid);
        }
        regs.regs[18] = 3;
        assert!(rt.syscall(&mut regs, &h.control));
        assert_eq!(regs, frame(PC + 4));
        assert_eq!(rt.snapshot(0, 0).hits, u64::from(PERIOD - 3));
        if transfer {
            h.control.epoch = 19;
            rt.transfer(&mut h);
            assert_eq!(h.control.epoch, 0);
        }
        regs.pc = pc;
        let a = h.resume(&mut rt, &mut regs, entry(2));
        assert_eq!((regs.regs[17], regs.regs[18], a.remaining), (pc, 3, left));
        assert_eq!(regs.pc, IMAGE + if left == 0 { ENTER } else { RESUME });
    }
}

#[test]
fn masked_return_recovers_a_compiler_fault_before_reusing_the_credit() {
    let (mut rt, mut h) = system(1);
    let mut regs = frame(PC);
    let mut control = h.control;
    assert_eq!(
        fetch(&mut rt, &mut h, PC, &[RET], text(1)).1,
        Fetch::Compile
    );
    rt.resume(&mut h, &mut regs, &mut control, entry(1));
    assert_eq!(regs.pc, BASE + u64::from(COMPILER));
    rt.memory_fault(regs.sp - 16);
    regs.regs.fill(u64::MAX);
    control.epoch = 9;
    rt.resume(
        &mut h,
        &mut regs,
        &mut control,
        Return {
            epoch: 9,
            ..entry(1)
        },
    );
    assert_eq!(
        (regs.pc, control.epoch, control.remaining),
        (IMAGE + RESUME, 10, 64)
    );
    h.control = control;
    rt.interrupt(&mut h, &mut regs);
    assert_eq!(regs, frame(PC));
    assert!(h.charges.is_empty());
}

#[test]
fn masked_return_matches_separate_interrupt_and_resume() {
    for (syscall, restart, transfer) in [
        (false, false, false),
        (false, false, true),
        (true, false, false),
        (true, true, false),
        (true, true, true),
    ] {
        for revoked in [false, true] {
            let run = |combined| {
                let (mut rt, mut h) = system(8);
                compile(&mut rt, &mut h, PC, &[RET], text(1));
                let mut regs = frame(PC);
                h.resume(&mut rt, &mut regs, entry(1));
                regs.regs[18] = 3;
                if syscall {
                    regs.pc = IMAGE + SYSCALL + 4;
                    regs.regs[17] = PC + 4;
                    assert!(rt.syscall(&mut regs, &h.control));
                    if restart {
                        regs.pc = PC;
                    }
                }
                if transfer {
                    rt.interrupt(&mut h, &mut regs);
                    rt.transfer(&mut h);
                }
                if syscall || transfer {
                    regs.regs[16..19].copy_from_slice(&[111, 222, 333]);
                    regs.pstate = 0xd000_0000;
                }
                let info = Return {
                    switches: 7,
                    generation: 4,
                    epoch: 9,
                    text_generation: u64::from(revoked),
                };
                h.control.epoch = 9;
                let c = if combined {
                    let mut c = h.control;
                    rt.resume(&mut h, &mut regs, &mut c, info);
                    c
                } else {
                    rt.interrupt(&mut h, &mut regs);
                    h.resume(&mut rt, &mut regs, info)
                };
                (
                    regs,
                    c,
                    rt.thread.task,
                    rt.shared.cache.stats.resets,
                    h.charges,
                )
            };
            assert_eq!(run(true), run(false));
        }
    }
}

#[test]
fn syscall_return_rechecks_text_and_cannot_carry_a_reservation() {
    for revoked in [false, true] {
        for switches in [0, 3] {
            for restart in [false, true] {
                let (mut rt, mut h) = system(8);
                compile(&mut rt, &mut h, PC, &[RET], text(1));
                let mut regs = frame(PC);
                h.resume(&mut rt, &mut regs, entry(1));
                regs.pc = IMAGE + SYSCALL + 4;
                regs.regs[17] = PC + 4;
                regs.regs[18] = 3;
                assert!(rt.syscall(&mut regs, &h.control));
                rt.interrupt(&mut h, &mut regs);
                if restart {
                    regs.pc -= 4;
                }
                h.control.epoch = 11;
                let info = Return {
                    switches,
                    generation: 2,
                    epoch: 11,
                    text_generation: u64::from(revoked),
                };
                let c = h.resume(&mut rt, &mut regs, info);
                assert_eq!(
                    (c.epoch, c.remaining, c.generation),
                    (0, u32::from(restart), 2)
                );
                assert_eq!(regs.pc, IMAGE + if restart { RESUME } else { ENTER });
                assert_eq!(regs.regs[18], 3);
                assert_eq!(rt.thread.task.switches, switches);
                assert_eq!(rt.thread.task.restart, 0);
                assert_eq!(rt.shared.cache.stats.resets, u64::from(revoked));
            }
        }
    }
}

#[test]
fn mapping_changes_and_forced_writes_revoke_only_the_affected_proofs() {
    for (area, overlaps) in [
        (0x1000..0x2000, false),
        (0x1000..0x3000, true),
        (0x2000..0x5000, true),
        (0x3000..0x4000, true),
        (0x4000..0x6000, true),
        (0x5000..0x6000, false),
    ] {
        for vdso in [0, 1] {
            for executable in [0, 1] {
                let m = Mapping {
                    start_code: 0x2000,
                    end_code: 0x5000,
                    vdso,
                    executable,
                    ..text(1)
                };
                let write = m.invalidate(area.clone(), false);
                let remap = m.invalidate(area.clone(), true);
                assert_eq!(write.revoke_text, overlaps || vdso != 0);
                assert_eq!(remap.revoke_text, write.revoke_text);
                assert!(!write.advance_generation);
                assert_eq!(remap.advance_generation, executable != 0);
            }
        }
    }
}

#[test]
fn fetch_checks_execution_before_reading_and_never_crosses_a_page() {
    let (mut rt, mut h) = system(32);
    let mut b = Block::from_words(PC, &[RET]).unwrap();
    rt.thread.task.remaining = 64;
    let m = text(6);
    for (pc, m, expected) in [
        (PC + 2, m, Fetch::Unaligned),
        (PC, Mapping::default(), Fetch::Unmapped),
        (PC, Mapping { executable: 0, ..m }, Fetch::Denied),
        (PC, Mapping { special: 1, ..m }, Fetch::Denied),
        (BASE + u64::from(ARENA), m, Fetch::Denied),
    ] {
        assert_eq!(
            rt.shared.cache.fetch(&mut rt.thread.task, &mut b, pc, m),
            expected
        );
    }
    let pc = PC + 4092;
    assert_eq!(
        rt.shared.cache.fetch(&mut rt.thread.task, &mut b, pc, m),
        Fetch::Read
    );
    assert_eq!((b.count, b.allowance, b.generation, b.fixed), (1, 64, 6, 1));
    for (n, gen, sw, expected) in [
        (3, 6, 0, Fetch::Truncated),
        (-1, 7, 0, Fetch::Retry),
        (4, 6, 1, Fetch::Retry),
    ] {
        assert_eq!(
            rt.shared
                .cache
                .fetched(&mut h, &mut rt.thread.task, &b, n, gen, sw),
            expected
        );
    }
    assert_eq!(rt.thread.task.compile, 0);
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
        assert_eq!(
            rt.shared
                .cache
                .fetch(&mut rt.thread.task, &mut b, PC, proof),
            Fetch::Read
        );
        assert_eq!(b.fixed, 0);
    }
    let vdso = Mapping {
        vdso: 1,
        exec_file: 0,
        ..m
    };
    assert_eq!(
        rt.shared.cache.fetch(&mut rt.thread.task, &mut b, PC, vdso),
        Fetch::Read
    );
    assert_eq!(b.fixed, 1);
    rt.thread.task.remaining = 3;
    assert_eq!(
        rt.shared.cache.fetch(&mut rt.thread.task, &mut b, PC, vdso),
        Fetch::Read
    );
    assert_eq!((b.fixed, b.count), (0, 3));
    let xom = Mapping { readable: 0, ..m };
    let (_, b) = compile(&mut rt, &mut h, PC, &[RET], xom);
    assert_eq!((b.fixed, b.generation, b.guard), (0, 0, 0));
    assert_eq!(rt.shared.cache.stats.execute_only, 1);
}

#[test]
fn identical_bytes_reuse_the_guard_but_only_readable_mappings_validate_in_user_mode() {
    let (mut rt, mut h) = system(8);
    let shared = Mapping {
        shared: 1,
        ..text(1)
    };
    let (off, block) = compile(&mut rt, &mut h, PC, &[RET], shared);
    assert_ne!(block.guard, 0);
    for (generation, readable, expected) in [(2, 0, 0u64), (3, 1, 3)] {
        let mapping = Mapping {
            generation,
            readable,
            ..shared
        };
        let (_, result) = fetch(&mut rt, &mut h, PC, &[RET], mapping);
        assert_eq!((result, rt.thread.task.ready), (Fetch::Hit, off));
        let header = resident(&h, off).unwrap();
        assert_eq!(&header[8..16], &expected.to_le_bytes());
        let mut regs = frame(PC);
        h.resume(&mut rt, &mut regs, entry(generation));
        assert_eq!(regs.pc, BASE + u64::from(off + CODE));
    }
    assert_eq!(rt.shared.cache.stats.compilations, 1);
    assert_eq!(rt.shared.cache.stats.refreshes, 2);
    assert_eq!(rt.shared.cache.stats.execute_only, 1);
}

fn library() -> Mapping {
    Mapping {
        boot_file: 1,
        fetched: 1,
        exec_file: 0,
        denied_writes: 0,
        start_code: 0,
        end_code: 0,
        ..text(1)
    }
}

#[test]
fn boot_text_requires_a_clean_private_mapping_and_no_writer() {
    let (mut rt, _) = system(8);
    let mut b = Block::default();
    let m = library();
    for (map, allowance, fixed) in [
        (m, 64, 1),
        (m, 63, 0),
        (Mapping { boot_file: 0, ..m }, 64, 0),
        (Mapping { fetched: 0, ..m }, 64, 1),
        (Mapping { exec_file: 1, ..m }, 64, 0),
        (Mapping { writer: 1, ..m }, 64, 0),
        (
            Mapping {
                writable_alias: 1,
                ..m
            },
            64,
            0,
        ),
        (
            Mapping {
                private_copy: 1,
                ..m
            },
            64,
            0,
        ),
        (Mapping { revoked: 1, ..m }, 64, 0),
        (Mapping { hsm: 1, ..m }, 64, 0),
        (Mapping { readable: 0, ..m }, 64, 0),
        (Mapping { writable: 1, ..m }, 64, 0),
        (Mapping { shared: 1, ..m }, 64, 0),
    ] {
        rt.thread.task.remaining = allowance;
        assert_eq!(
            rt.shared.cache.fetch(&mut rt.thread.task, &mut b, PC, map),
            Fetch::Read
        );
        assert_eq!(b.fixed, fixed, "{map:?}");
    }
    for change in [false, true] {
        let affected = m.invalidate(PC..PC + 4096, change);
        assert!(affected.revoke_library);
        assert!(!affected.revoke_text);
        assert_eq!(affected.advance_generation, change);
        for other in [
            Mapping { boot_file: 0, ..m },
            Mapping { fetched: 0, ..m },
            Mapping { executable: 0, ..m },
        ] {
            assert!(!other.invalidate(PC..PC + 4096, change).revoke_library);
        }
    }
}

#[test]
fn a_write_after_fetch_discards_the_pending_compile_without_another_debit() {
    let (mut rt, mut h) = system(8);
    let (_, action) = fetch(&mut rt, &mut h, PC, &[RET], library());
    assert_eq!(action, Fetch::Compile);
    let mut regs = frame(PC);
    let now = Return {
        text_generation: 1,
        ..entry(1)
    };
    let c = h.resume(&mut rt, &mut regs, now);
    assert_eq!(regs.pc, IMAGE + RESUME);
    assert_eq!((c.pc, c.remaining), (PC, WORDS as u32));
    assert_eq!((rt.thread.task.fixed, rt.thread.task.compile), (0, 0));
    assert_eq!(rt.shared.cache.stats.resets, 0);
    assert!(h.charges.is_empty());
}

#[test]
fn a_file_write_retires_each_threads_links_once_even_without_a_vma_change() {
    for ready in [false, true] {
        let (mut rt, mut h) = system(8);
        let (off, b) = compile(&mut rt, &mut h, PC, &[RET], library());
        assert_eq!(b.fixed, 1);
        if ready {
            let (_, f) = fetch(&mut rt, &mut h, PC, &[RET], library());
            assert_eq!(f, Fetch::Hit);
            assert_eq!(rt.thread.task.ready, off);
        }
        let mut regs = frame(PC);
        let now = Return {
            text_generation: 3,
            ..entry(1)
        };
        let c = h.resume(&mut rt, &mut regs, now);
        assert_eq!(regs.pc, IMAGE + RESUME);
        assert_eq!(c.remaining, WORDS as u32);
        assert_eq!(rt.shared.cache.stats.resets, 1);
        assert_eq!(resident32(&h, bucket(PC)), Some(0));
        assert_eq!((rt.shared.cache.has_fixed, rt.thread.task.ready), (0, 0));
        let mut regs = frame(PC);
        h.resume(&mut rt, &mut regs, now);
        assert_eq!(rt.shared.cache.stats.resets, 1);
        assert!(h.charges.is_empty());
    }
}

#[test]
fn a_stale_compile_cannot_publish_or_report_a_spurious_unsupported_instruction() {
    for (generation, switches) in [(8, 0), (7, 1)] {
        let (mut rt, mut h) = system(32);
        let (mut b, _) = fetch(&mut rt, &mut h, PC, &[RET], text(7));
        let mut regs = frame(PC);
        h.resume(&mut rt, &mut regs, entry(7));
        assert!(!rt.interrupted(&mut regs));
        assert_eq!(regs, frame(PC));
        b.error = 0xff00_0001;
        b.count = 2;
        h.now = Return {
            generation,
            switches,
            ..Return::default()
        };
        let refused = Error::Unsupported(Family::Unknown).code();
        assert_eq!(rt.publish(&mut h, PC, refused, &b), Outcome::default());
        assert_eq!(rt.shared.cache.stats.abandoned, 1);
        h.now = entry(7);
        assert_eq!(
            rt.publish(&mut h, PC, refused, &b),
            Outcome {
                pc: PC + 8,
                word: b.error,
                reason: Reason::Unsupported
            }
        );
        assert_eq!(rt.publish(&mut h, PC, 0, &b).reason, Reason::InvalidBlock);
        assert!(h.events.is_empty());
        assert_eq!(rt.shared.cache.destination(), ARENA);
        assert_eq!(rt.thread.task.ready, 0);
    }
}

// A block with an undefined word is published like any other. The counter
// and the reported word let a fixture or the host notice a decoder that
// mistook a live encoding for an undefined one.
#[test]
fn a_published_undefined_word_is_counted_and_reported_once() {
    let (mut rt, mut h) = system(32);
    let (mut b, f) = fetch(
        &mut rt,
        &mut h,
        PC,
        &[0xd503_201f, 0xffff_ffff, RET],
        text(7),
    );
    assert_eq!(f, Fetch::Compile);
    let mut regs = frame(PC);
    h.resume(&mut rt, &mut regs, entry(7));
    let dest = rt.shared.cache.destination();
    translate(&mut b, BASE + u64::from(dest + CODE), IMAGE).unwrap();
    assert_eq!((b.count, b.undefined, b.undefined_at), (3, 1, 1));
    h.now = entry(7);
    assert_eq!(
        rt.publish(&mut h, PC, 0, &b),
        Outcome {
            pc: PC + 4,
            word: 0xffff_ffff,
            reason: Reason::UndefinedWord,
        }
    );
    assert_eq!(rt.shared.cache.stats.undefined, 1);
    assert_eq!(rt.thread.task.ready, dest);
    // dynamic.c asserts the same two positions in enum sb_reason.
    assert_eq!(Reason::UndefinedWord as u32, 10);
    assert_eq!(Reason::UnmodelledMemory as u32, 17);
}

#[test]
fn a_collision_in_the_small_index_uses_four_distinct_buckets() {
    for i in 0..4 {
        // The shifted high bits cancel the low bits, so these addresses
        // have the same hash in the low sixteen bits.
        let pc = PC + i * 0x1_0004;
        assert_eq!(bucket(pc), bucket(PC) + (i as u32) * 0x1_0000);
        assert!((INDEX..TARGETS).contains(&bucket(pc)));
    }
    assert_eq!(bucket(PC), bucket(PC + 0x4_0010));
}

#[test]
fn payment_recovers_a_displaced_target_without_changing_the_charge() {
    let (mut rt, mut h) = system(8);
    let (first, _) = compile(&mut rt, &mut h, PC, &[RET], text(1));
    let alias = PC + u64::from(FAST_SLOTS) * 4;
    let (second, _) = compile(&mut rt, &mut h, alias, &[RET], text(1));
    let collision = PC + 0x4_0010;
    let (head, _) = compile(&mut rt, &mut h, collision, &[RET], text(1));
    assert_eq!(resident32(&h, TARGETS), Some(alias as u32));
    assert_eq!(resident32(&h, bucket(PC)), Some(head));
    let before = h.pages.len();
    h.unavailable = true;
    h.events.clear();
    for (i, (pc, target, offset)) in [
        (PC, PC, first),
        (PC + 0x20_0000, PC, first),
        (alias, alias, second),
    ]
    .into_iter()
    .enumerate()
    {
        let mut regs = frame(pc);
        h.resume(&mut rt, &mut regs, entry(1));
        dispatch_gate(&mut h, &mut regs, 0x140, 1);
        assert_eq!(rt.breakpoint(&mut h, &mut regs, 0x520), Outcome::default());
        assert_eq!(regs, frame(pc));
        assert_eq!(rt.thread.task.remaining, 64);
        assert_eq!(h.charges.len(), i + 1);
        assert_eq!(h.charges[i], frame(pc));
        let pair = bytes(&mut h, TARGETS).unwrap();
        assert_eq!(&pair[..8], &target.to_le_bytes());
        assert_eq!(
            &pair[8..16],
            &(BASE + u64::from(offset + CODE + 8)).to_le_bytes()
        );
        let c = h.resume(&mut rt, &mut regs, entry(1));
        assert_eq!((regs.pc, c.remaining), (IMAGE + RESUME, 64));
        rt.interrupt(&mut h, &mut regs);
    }
    assert_eq!(resident32(&h, bucket(PC)), Some(head));
    assert_eq!(resident32(&h, bucket(alias)), Some(second));
    assert_eq!(h.pages.len(), before);
    assert!(h.events.is_empty());
}

#[test]
fn refresh_only_reuses_resident_targets_and_preserves_their_guard() {
    let (mut rt, mut h) = system(8);
    let m = Mapping {
        writable: 1,
        ..text(1)
    };
    let (off, b) = compile(&mut rt, &mut h, PC, &[RET], m);
    assert_ne!(b.guard, 0);
    let saved = *resident(&h, TARGETS).unwrap().first_chunk::<16>().unwrap();
    let alias = PC + u64::from(FAST_SLOTS) * 4;
    compile(&mut rt, &mut h, alias, &[RET], text(1));
    assert_ne!(resident(&h, TARGETS).unwrap()[..16], saved);

    let at = Location::new(off, h.length).unwrap();
    let page = h.pages.remove(&at.slot).unwrap();
    assert_eq!(rt.shared.cache.refresh_target(&mut h, PC), None);
    assert!(!h.pages.contains_key(&at.slot));
    assert_eq!(resident32(&h, TARGETS), Some(alias as u32));
    h.pages.insert(at.slot, page);
    rt.shared.cache.refresh_target(&mut h, PC).unwrap();
    assert_eq!(resident(&h, TARGETS).unwrap()[..16], saved);

    rt.shared.cache.reset(&mut h);
    rt.shared.cache.refresh_target(&mut h, PC).unwrap();
    assert_eq!(resident(&h, TARGETS).unwrap()[..16], [0; 16]);
    let slot = Location::new(TARGETS, h.length).unwrap();
    h.pages.remove(&slot.slot);
    assert_eq!(rt.shared.cache.refresh_target(&mut h, PC), None);
    assert!(!h.pages.contains_key(&slot.slot));
}

#[test]
fn the_inline_indirect_probe_reaches_the_last_fast_slot_after_an_alias() {
    let (mut rt, mut h) = system(4);
    let (_, probe) = compile(&mut rt, &mut h, PC, &[0xd61f_0000], text(1)); // br x0
    let code = &probe.code[..probe.emitted as usize];
    let i = code
        .iter()
        .position(|&w| w == crate::policy::SAVE_PAIR)
        .unwrap();
    // Decode the probe's mask and shifted ADD independently of install().
    let [mask, add, scale] = *code[i + 1..].first_chunk::<3>().unwrap();
    assert_eq!(mask & 0xffc0_03ff, 0x9240_022e);
    let bits = ((mask >> 10) & 63) + 1;
    let mask = ((1u64 << bits) - 1).rotate_right((mask >> 16) & 63);
    assert_eq!(add & 0xffc0_03ff, 0x9140_020f);
    let start = ((add >> 10) & 0xfff) << 12;
    assert_eq!(scale, 0x8b0e_09ee); // add x14,x15,x14,lsl #2
    let a = PC + 0x3fffc;
    let b = a + 0x4_0000;
    let (old, _) = compile(&mut rt, &mut h, a, &[RET], text(1));
    let (new, target) = compile(&mut rt, &mut h, b, &[RET], text(1));
    assert_eq!(resident32(&h, bucket(a)), Some(old));
    assert_eq!(resident32(&h, bucket(b)), Some(new));
    assert_eq!(a & mask, b & mask);
    let slot = start + 4 * (b & mask) as u32;
    assert_eq!(slot + 16, ARENA);
    let entry = pack((&target).into(), &target.steps).unwrap().entry;
    assert_ne!(entry, 0);
    let pair = bytes(&mut h, slot).unwrap();
    assert_eq!(&pair[..8], &b.to_le_bytes());
    assert_eq!(
        &pair[8..16],
        &(BASE + u64::from(new) + 4 * u64::from(entry)).to_le_bytes()
    );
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
    assert_eq!(resident32(&h, bucket(PC)), Some(0));
    assert_eq!(
        resident32(&h, TARGETS + 16 * ((PC as u32 >> 2) & (FAST_SLOTS - 1))),
        Some(0)
    );
    assert_eq!(rt.shared.cache.stats.resets, 1);
    let mut info = entry(2);
    info.text_generation = 1;
    let mut regs = frame(PC);
    h.resume(&mut rt, &mut regs, info);
    assert_eq!(resident32(&h, bucket(PC + 64)), Some(0));
    assert_eq!(rt.shared.cache.stats.resets, 2);
    h.resume(&mut rt, &mut regs, info);
    assert_eq!(rt.shared.cache.stats.resets, 2);
}

#[test]
fn a_full_arena_can_refresh_a_version_until_a_new_publication_needs_space() {
    let (mut rt, mut h) = system(0);
    let mutable = |generation| Mapping {
        shared: 1,
        ..text(generation)
    };
    let (first, _) = compile(&mut rt, &mut h, PC, &[RET], mutable(1));
    // Skip to the last page. Only the first and final pages need backing.
    rt.shared.cache.cursor = h.length - PAGE_BYTES;
    for i in 1..=PAGE_BYTES / CODE {
        if rt.shared.cache.destination() == ARENA {
            break;
        }
        let (off, _) = compile(&mut rt, &mut h, PC + 4 * u64::from(i), &[RET], mutable(1));
        assert!(off >= h.length - PAGE_BYTES);
    }
    assert_eq!(rt.shared.cache.cursor, h.length);
    assert!(rt.shared.cache.used < rt.shared.cache.capacity);
    assert_eq!(h.pages.keys().filter(|&&k| k >= INDEX_PAGES).count(), 2);

    let (_, hit) = fetch(&mut rt, &mut h, PC, &[RET], mutable(2));
    assert_eq!(hit, Fetch::Hit);
    assert_eq!(rt.thread.task.ready, first);
    assert_eq!(rt.shared.cache.stats.resets, 0);
    assert_eq!(rt.shared.cache.stats.refreshes, 1);
    let mut regs = frame(PC);
    h.resume(&mut rt, &mut regs, entry(2));
    assert_eq!(regs.pc, BASE + u64::from(first + CODE));

    let (new, _) = compile(&mut rt, &mut h, PC, &[0x9100_0400, RET], mutable(2));
    assert_eq!(new, ARENA);
    assert_eq!(rt.shared.cache.stats.resets, 1);
    assert_eq!(resident32(&h, new + NEXT), Some(0));
    assert_eq!(rt.shared.cache.stats.charges, 0);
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
        let expected = if i == 0 { PERIOD } else { 7 };
        let (off, b) = compile_with_credit(&mut rt, &mut h, pc, &words[..count], text(1), expected);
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
    assert_eq!(rt.shared.cache.stats.resets, 0);
    assert_eq!(rt.shared.cache.stats.compilations, 96);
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
    assert_eq!(rt.thread.task.ready, offsets[1]);
    assert_eq!(resident32(&h, bucket(PC)), Some(offsets[1]));
    assert_eq!(resident32(&h, offsets[1] + NEXT), Some(offsets[CHAIN]));
    assert_eq!(resident32(&h, offsets[2] + NEXT), Some(offsets[0]));
    let before = rt.shared.cache.stats.collisions;
    let (_, result) = fetch(&mut rt, &mut h, PC, &[RET], text(1));
    assert_eq!(result, Fetch::Compile);
    assert_eq!(rt.shared.cache.stats.collisions - before, CHAIN as u64);
}

#[test]
fn late_forward_edges_link_only_their_matching_logical_targets() {
    let (mut rt, mut h) = system(64);
    let mut sites = Vec::new();
    for i in 0..16 {
        // Four distinct buckets, each with four colliding targets.
        let from = PC + i * PENDING as u64;
        let (off, b) = compile(&mut rt, &mut h, from, &[0x1400_4000], text(1));
        let site = off + CODE + 4 * (u32::from(b.links[0].site) - 2);
        sites.push((from + 65536, site, resident32(&h, site).unwrap()));
    }
    let (lost, cold, original) = sites.remove(0);
    let younger = lost + (PENDING * CALLERS * 4) as u64;
    let (new_off, newer) = compile(&mut rt, &mut h, younger - 4, &[0x1400_0001], text(1));
    let new_site = new_off + CODE + 4 * (u32::from(newer.links[0].site) - 2);
    compile(&mut rt, &mut h, lost, &[RET], text(1));
    assert_eq!(resident32(&h, cold), Some(original));
    sites.push((younger, new_site, resident32(&h, new_site).unwrap()));
    for (pc, site, before) in sites.into_iter().rev() {
        assert_eq!(resident32(&h, site), Some(before));
        let (dest, _) = compile(&mut rt, &mut h, pc, &[RET], text(1));
        let jump = resident32(&h, site).unwrap();
        assert_eq!(
            decode(u64::from(site), &jump.to_le_bytes()).unwrap().op,
            Op::Relative(Relative::Jump, u64::from(dest + CODE + 16))
        );
    }
    assert_eq!(resident32(&h, cold), Some(original));
}

#[test]
fn publication_links_multiple_callers_to_one_target() {
    let (mut rt, mut h) = system(8);
    let mut sites = Vec::new();
    for i in 1..=4 {
        let (off, b) = compile(
            &mut rt,
            &mut h,
            PC - i * 4,
            &[0x1400_0000 | i as u32],
            text(1),
        );
        let site = off + CODE + 4 * (u32::from(b.links[0].site) - 2);
        sites.push((site, resident32(&h, site).unwrap()));
    }
    let (dest, _) = compile(&mut rt, &mut h, PC, &[RET], text(1));
    for (site, before) in sites {
        let jump = resident32(&h, site).unwrap();
        assert_ne!(jump, before);
        assert_eq!(
            decode(u64::from(site), &jump.to_le_bytes()).unwrap().op,
            Op::Relative(Relative::Jump, u64::from(dest + CODE + 16))
        );
    }
    assert!(rt.shared.cache.pending(PC).iter().all(|p| p.source == 0));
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
            BASE + u64::from(rt.shared.cache.destination() + CODE),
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
        h.now = entry(7);
        assert_eq!(rt.publish(&mut h, to, 0, &b).reason, Reason::InvalidBlock);
        assert!(h.events.is_empty(), "change {i}");
        assert_eq!(rt.shared.cache.stats.resets, 0);
        assert_eq!(resident32(&h, bucket(PC)), Some(first));
        assert_eq!(rt.shared.cache.pending(to)[0].pc, to);
    }
}

#[test]
fn returns_remember_both_known_and_future_targets_only_in_fixed_text() {
    use crate::policy::{RETURN_PROBE, RETURN_TRAP, RETURN_TRAP2, SAVE_PAIR};
    for (early, fixed) in [(true, true), (false, true), (true, false), (false, false)] {
        let (mut rt, mut h) = system(16);
        let target = PC + 64;
        let target2 = PC + 128;
        let publish_target = |rt: &mut Runtime, h: &mut Host, addr: u64, credit: u32| {
            let m = Mapping {
                shared: u8::from(!fixed),
                ..text(2)
            };
            compile_with_credit(rt, h, addr, &[0xd400_0001], m, credit).0
        };
        let dest = early.then(|| publish_target(&mut rt, &mut h, target, PERIOD));
        let dest2 = early.then(|| publish_target(&mut rt, &mut h, target2, PERIOD));
        let (at, b) = compile(&mut rt, &mut h, PC, &[0x9100_0400, RET], text(2));
        let i = b
            .code
            .windows(RETURN_PROBE.len())
            .position(|a| a == RETURN_PROBE)
            .unwrap();
        let first = at + CODE + i as u32 * 4;
        let second = first + 12;
        let trap = first + 28;
        assert_eq!(resident32(&h, trap), Some(0xd420_0000 | (RETURN_TRAP << 5)));
        let control = Control {
            regs: frame(PC).regs,
            ..Control::default()
        };
        let mut regs = frame(BASE + u64::from(trap));
        regs.regs[17] = target;
        regs.regs[18] = 17;
        regs.regs[30] = target;
        assert_eq!(
            rt.trap(&h, &regs, RETURN_TRAP),
            Some(Trap::Linked(trap, false))
        );
        rt.shared.cache.learn(&mut h, trap, target, false).unwrap();
        assert_eq!(
            resident32(&h, trap),
            Some(0xd420_0000 | (RETURN_TRAP2 << 5))
        );
        // Second distinct caller populates the second slot and restores SAVE_PAIR.
        let mut regs2 = frame(BASE + u64::from(trap));
        regs2.regs[17] = target2;
        regs2.regs[18] = 17;
        regs2.regs[30] = target2;
        assert_eq!(
            rt.trap(&h, &regs2, RETURN_TRAP2),
            Some(Trap::Linked(trap, true))
        );
        rt.shared.cache.learn(&mut h, trap, target2, true).unwrap();
        assert_eq!(resident32(&h, trap), Some(SAVE_PAIR));
        let branch = resident32(&h, trap + 4).unwrap();
        let from = BASE + u64::from(trap + 4);
        assert_eq!(
            decode(from, &branch.to_le_bytes()).unwrap().op,
            Op::Relative(Relative::Jump, IMAGE + ENTER + 4)
        );
        assert!(rt.interrupted(&mut regs));
        let restored = rt.recover(&h, &mut regs, &control);
        assert_eq!(
            (restored.pc, restored.remaining, restored.credits),
            (target, 0, 17)
        );
        assert_eq!(regs.regs[17], control.regs[17]);
        assert_eq!(regs.regs[30], target);
        let dest = dest.unwrap_or_else(|| publish_target(&mut rt, &mut h, target, 17));
        let dest2 = dest2.unwrap_or_else(|| publish_target(&mut rt, &mut h, target2, 17));
        // Either side of the branch owns the same spill and the next debit.
        for ip in [from, IMAGE + ENTER + 4] {
            let mut regs = frame(ip);
            regs.regs[14..16].fill(0);
            regs.regs[17] = target + 4;
            regs.regs[18] = 7;
            regs.regs[30] = target + 4;
            let r = rt.recover(&h, &mut regs, &control);
            assert_eq!((r.pc, r.remaining, r.credits), (target + 4, 0, 7));
            assert_eq!(regs.regs[14..19], control.regs[14..19]);
            assert_eq!(regs.regs[30], target + 4);
        }
        if !fixed {
            assert_eq!(resident32(&h, first), Some(RETURN_PROBE[0]));
            assert_eq!(resident32(&h, second), Some(RETURN_PROBE[3]));
            continue;
        }
        for (site, op, addr) in [
            (first, Relative::Literal, dest),
            (first + 8, Relative::Compare, dest + CODE + 12),
            (second, Relative::Literal, dest2),
            (second + 8, Relative::Compare, dest2 + CODE + 12),
        ] {
            let w = resident32(&h, site).unwrap();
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

#[test]
fn compiler_failure_is_private_and_cannot_publish_or_charge() {
    let (mut rt, mut h) = system(1);
    let (_, action) = fetch(&mut rt, &mut h, PC, &[RET], text(1));
    assert_eq!(action, Fetch::Compile);
    let mut regs = frame(PC);
    h.resume(&mut rt, &mut regs, entry(1));
    assert_eq!(regs.pc, BASE + u64::from(COMPILER));
    regs.pc += 16;
    let failure = rt.breakpoint(&mut h, &mut regs, 0x52f);
    assert_eq!(
        failure,
        Outcome {
            pc: PC,
            word: 0x52f,
            reason: Reason::CompilerFault
        }
    );
    assert_eq!(regs, frame(PC));
    assert!(h.events.is_empty() && h.charges.is_empty());
    h.resume(&mut rt, &mut regs, entry(1));
    assert_eq!(
        rt.breakpoint(&mut h, &mut regs, 0x52f).reason,
        Reason::Application
    );
}

#[test]
fn missing_storage_fails_before_publication() {
    let (mut rt, mut h) = system(1);
    let (mut block, action) = fetch(&mut rt, &mut h, PC, &[RET], text(1));
    assert_eq!(action, Fetch::Compile);
    translate(&mut block, BASE + u64::from(ARENA + CODE), IMAGE).unwrap();
    h.unavailable = true;
    h.now = entry(1);
    assert_eq!(
        rt.publish(&mut h, PC, 0, &block).reason,
        Reason::InvalidBlock
    );
    assert_eq!(rt.thread.task.ready, 0);
    assert!(h.events.is_empty());
    assert_eq!(head(&h, bucket(PC)), 0);
}

#[test]
fn a_link_through_linux_pays_the_last_credit_before_executing_the_successor() {
    let (mut rt, mut h) = system(8);
    assert!(rt.shared.cache.continuation(&h, PC).is_none());
    let (off, b) = compile(&mut rt, &mut h, PC, &[RET], text(1));
    let mut regs = frame(PC - 4);
    h.resume(&mut rt, &mut regs, entry(1));
    regs.pc = IMAGE + SYSCALL + 4;
    regs.regs[17] = PC;
    regs.regs[18] = 1;
    assert!(rt.syscall(&mut regs, &h.control));
    let logical = regs;
    let mut c = h.control;
    rt.resume(&mut h, &mut regs, &mut c, entry(1));
    assert_eq!(regs.pc, BASE + u64::from(off + CODE + 16));
    assert_eq!(regs.regs[18], 1);
    let cbz = b.code[5];
    assert_eq!(cbz & 0xff00_001f, 0x3400_0012);
    regs.regs[18] -= 1;
    regs.pc += 4 + 4 * u64::from((cbz >> 5) & 0x7ffff);
    h.control = c;
    assert_eq!(rt.breakpoint(&mut h, &mut regs, 0x524), Outcome::default());
    assert_eq!(regs, logical);
    assert_eq!(h.charges, [logical]);
    assert_eq!(rt.thread.task.remaining, 64);
}

#[test]
fn only_an_immutable_syscall_successor_can_link_to_a_fresh_debit() {
    for (fixed, revoke, restart, other) in [
        (true, false, false, false),
        (false, false, false, false),
        (true, true, false, false),
        (true, false, true, false),
        (true, false, false, true),
    ] {
        let (mut rt, mut h) = system(8);
        assert_eq!(rt.shared.cache.continuation(&h, PC), None);
        let mut m = text(1);
        m.writable = u8::from(!fixed);
        let (off, b) = compile(&mut rt, &mut h, PC, &[RET], m);
        assert_eq!(b.fixed != 0, fixed);
        let mut regs = frame(PC);
        h.resume(&mut rt, &mut regs, entry(1));
        regs.pc = IMAGE + SYSCALL + 4;
        let next = PC + if other { 8 } else { 0 };
        regs.regs[17] = next;
        regs.regs[18] = 3;
        assert!(rt.syscall(&mut regs, &h.control));
        if restart {
            regs.pc -= 4;
        }
        let logical = regs;
        let info = Return {
            text_generation: u64::from(revoke),
            ..entry(2)
        };
        let mut c = h.control;
        rt.resume(&mut h, &mut regs, &mut c, info);
        h.control = c;
        if fixed && !revoke && !restart && !other {
            assert_eq!(regs.pc, BASE + u64::from(off + CODE + 16));
            assert_eq!(regs.regs[17], logical.regs[17]);
            rt.interrupt(&mut h, &mut regs);
            assert_eq!(regs, logical);
            assert_eq!(rt.thread.task.remaining, 0);
            rt.shared.cache.reset(&mut h);
            assert_eq!(rt.shared.cache.continuation(&h, PC), None);
        } else {
            assert_eq!(regs.pc, IMAGE + if restart { RESUME } else { ENTER });
            assert_eq!(regs.regs[17], logical.pc);
        }
    }
}

#[test]
fn alternating_syscall_sites_keep_direct_continuations() {
    let (mut rt, mut h) = system(8);
    let (off_a, _) = compile(&mut rt, &mut h, PC, &[RET], text(1));
    let (off_b, _) = compile(&mut rt, &mut h, PC + 16, &[RET], text(1));
    assert_eq!(
        rt.shared.cache.continuation(&h, PC),
        Some(off_a + CODE + 16)
    );
    assert_eq!(
        rt.shared.cache.continuation(&h, PC + 16),
        Some(off_b + CODE + 16)
    );
    // Both entries answer from the direct-mapped cache alone: storage with
    // no resident page can satisfy neither lookup through the index.
    let cold = Host {
        length: h.length,
        ..Host::default()
    };
    assert_eq!(
        rt.shared.cache.continuation(&cold, PC),
        Some(off_a + CODE + 16)
    );
    assert_eq!(
        rt.shared.cache.continuation(&cold, PC + 16),
        Some(off_b + CODE + 16)
    );
    assert_eq!(rt.shared.cache.continuation(&cold, PC + 32), None);
}

#[test]
fn shared_cache_reused_across_threads_and_revoked_once() {
    let cfg = configure(PERIOD.into(), 4096, 32).unwrap();
    let mut shared = Shared::default();
    let mut t1 = ThreadState::default();
    let mut t2 = ThreadState::default();
    let mut control = Control::default();
    shared.init(BASE, cfg, u64::MAX, &mut control);
    t1.init(cfg);
    t2.init(cfg);
    let mut h = Host {
        length: cfg.length,
        control,
        mapping: text(1),
        source: std::vec![RET; WORDS],
        now: entry(1),
        ..Host::default()
    };

    // Thread 1 misses and publishes a fixed block at PC.
    let now = h.now;
    let mut r1 = frame(PC);
    t1.task.remaining = WORDS as u32;
    let mut c = h.control;
    t1.resume(&mut shared, &mut h, &mut r1, &mut c, now);
    h.control = c;
    r1.pc = IMAGE + super::super::MISS_GATE;
    r1.regs[17] = PC;
    assert_eq!(
        t1.breakpoint(&mut shared, &mut h, &mut r1, 0x521),
        Outcome::default()
    );
    let mut block = h.compiled();
    translate(&mut block, BASE + u64::from(ARENA + CODE), IMAGE).unwrap();
    h.stage(&block);
    c = h.control;
    t1.resume(&mut shared, &mut h, &mut r1, &mut c, now);
    h.control = c;
    r1.pc = IMAGE + super::super::PUBLISH_GATE;
    r1.regs[0] = 0;
    assert_eq!(
        t1.breakpoint(&mut shared, &mut h, &mut r1, 0x522),
        Outcome::default()
    );
    assert_eq!(shared.cache.stats.compilations, 1);
    assert_eq!(shared.cache.has_fixed, 1);
    let off = t1.task.ready;
    assert_ne!(off, 0);

    // Thread 2 immediately sees the compiled block in the shared index and continuation cache.
    assert_eq!(resident32(&h, bucket(PC)), Some(off));
    assert_eq!(shared.cache.continuation(&h, PC), Some(off + CODE + 16));

    // A text revocation observed by Thread 2 resets the shared cache once;
    // Thread 1 returning next sees the updated text_generation and does not double-reset.
    let revoked = Return {
        text_generation: 2,
        ..entry(1)
    };
    let mut r2 = frame(PC);
    c = h.control;
    t2.resume(&mut shared, &mut h, &mut r2, &mut c, revoked);
    h.control = c;
    assert_eq!(shared.cache.stats.resets, 1);
    assert_eq!(shared.cache.has_fixed, 0);
    assert_eq!(resident32(&h, bucket(PC)), Some(0));

    let mut r1_again = frame(PC);
    c = h.control;
    t1.resume(&mut shared, &mut h, &mut r1_again, &mut c, revoked);
    h.control = c;
    assert_eq!(shared.cache.stats.resets, 1);
}

// A cold index page proves nothing is published in its buckets, so reads
// below take the resident path. Pinning one sleeps, and a sibling thread
// of the same address space would then run on a half-written cache.
#[test]
fn a_learned_return_is_patched_only_after_leaving_dispatch_mode() {
    use crate::policy::{RETURN_PROBE, RETURN_TRAP, RETURN_TRAP2};
    let (mut rt, mut h) = system(16);
    let target = PC + 64;
    let (at, b) = compile(&mut rt, &mut h, PC, &[0x9100_0400, RET], text(2));
    let i = b
        .code
        .windows(RETURN_PROBE.len())
        .position(|a| a == RETURN_PROBE)
        .unwrap();
    let trap = at + CODE + i as u32 * 4 + 28;
    let mut regs = frame(BASE + u64::from(trap));
    regs.regs[17] = target;
    regs.regs[18] = 17;
    // Classification leaves the cache and the executing block untouched.
    assert_eq!(
        rt.trap(&h, &regs, RETURN_TRAP),
        Some(Trap::Linked(trap, false))
    );
    assert_eq!(resident32(&h, trap), Some(0xd420_0000 | (RETURN_TRAP << 5)));
    assert_eq!(rt.shared.cache.pending(target)[0].pc, 0);
    // The full trap recovers out of dispatch mode and patches afterwards.
    assert_eq!(
        rt.breakpoint(&mut h, &mut regs, RETURN_TRAP),
        Outcome::default()
    );
    assert_eq!(regs.pc, target);
    assert_eq!(regs.regs[17], h.control.regs[17]);
    assert_eq!(
        resident32(&h, trap),
        Some(0xd420_0000 | (RETURN_TRAP2 << 5))
    );
    assert_eq!(rt.shared.cache.pending(target)[0].pc, target);
}

#[test]
fn a_return_trap_links_a_target_whose_bucket_page_is_cold() {
    use crate::policy::{RETURN_PROBE, RETURN_TRAP};
    let (mut rt, mut h) = system(16);
    let target = PC + (1 << 12);
    assert_ne!(
        Location::new(bucket(target), h.length).unwrap().slot(),
        Location::new(bucket(PC), h.length).unwrap().slot()
    );
    let (at, b) = compile(&mut rt, &mut h, PC, &[0x9100_0400, RET], text(2));
    let i = b
        .code
        .windows(RETURN_PROBE.len())
        .position(|a| a == RETURN_PROBE)
        .unwrap();
    let trap = at + CODE + i as u32 * 4 + 28;
    let mut regs = frame(BASE + u64::from(trap));
    regs.regs[17] = target;
    regs.regs[18] = 17;
    // No further page may be pinned: the learned return must not allocate.
    h.unavailable = true;
    assert_eq!(
        rt.trap(&h, &regs, RETURN_TRAP),
        Some(Trap::Linked(trap, false))
    );
    rt.shared.cache.learn(&mut h, trap, target, false).unwrap();
    assert_eq!(rt.shared.cache.pending(target)[0].pc, target);
}

#[test]
fn publication_links_a_cold_target_without_pinning_an_index_page() {
    let (mut rt, mut h) = system(16);
    let target = PC + 4 + (1 << 12);
    let (first, _) = compile(&mut rt, &mut h, PC, &[RET], text(1));
    let (mut block, action) = fetch(&mut rt, &mut h, PC + 4, &[0x1400_0400], text(1));
    assert_eq!(action, Fetch::Compile);
    let dest = rt.shared.cache.destination();
    translate(&mut block, BASE + u64::from(dest + CODE), IMAGE).unwrap();
    h.now = entry(1);
    // A sibling publishing its own block at the same unadvanced destination
    // runs only if this publication pins a page after mutating the cache.
    h.sibling = Some(Sibling {
        reset: true,
        publish_at: dest,
        pc: 0xdead_beef,
    });
    assert_eq!(rt.publish(&mut h, PC + 4, 0, &block), Outcome::default());
    assert!(h.sibling.is_some(), "publication pinned a cold index page");
    assert_eq!(h.now.switches, 0);
    assert_eq!(resident32(&h, dest), Some((PC + 4) as u32));
    assert_eq!(resident32(&h, bucket(PC + 4)), Some(dest));
    assert_eq!(resident32(&h, bucket(PC)), Some(first));
    assert_eq!(rt.shared.cache.pending(target)[0].pc, target);
}

#[test]
fn no_borrow_of_the_shared_cache_spans_a_call_that_can_sleep() {
    let cfg = configure(PERIOD.into(), 4096, 32).unwrap();
    let log: Log = Log::default();
    let mut shared = Shared::default();
    let mut thread = ThreadState::default();
    let mut control = Control::default();
    shared.init(BASE, cfg, u64::MAX, &mut control);
    thread.init(cfg);
    let mut h = Host {
        length: cfg.length,
        control,
        mapping: text(1),
        source: std::vec![RET; WORDS],
        now: entry(1),
        log: log.clone(),
        ..Host::default()
    };
    let mut regs = frame(PC);
    thread.task.remaining = WORDS as u32;
    let now = h.now;
    let mut c = h.control;
    thread.resume(&mut shared, &mut h, &mut regs, &mut c, now);
    h.control = c;

    // A miss reads the mapping and the source, a publication pins pages and
    // a payment charges guest progress: every one of them can schedule.
    fn run(
        shared: &mut Shared,
        log: &Log,
        thread: &mut ThreadState,
        h: &mut Host,
        regs: &mut Frame,
        immediate: u32,
    ) {
        let mut process = Process {
            shared,
            log: log.clone(),
        };
        assert_eq!(
            thread.breakpoint(&mut process, h, regs, immediate),
            Outcome::default()
        );
    }
    regs.pc = IMAGE + super::super::MISS_GATE;
    regs.regs[17] = PC;
    run(&mut shared, &log, &mut thread, &mut h, &mut regs, 0x521);
    let mut block = h.compiled();
    translate(&mut block, BASE + u64::from(ARENA + CODE), IMAGE).unwrap();
    h.stage(&block);
    c = h.control;
    thread.resume(&mut shared, &mut h, &mut regs, &mut c, now);
    h.control = c;
    regs.pc = IMAGE + super::super::PUBLISH_GATE;
    regs.regs[0] = 0;
    run(&mut shared, &log, &mut thread, &mut h, &mut regs, 0x522);
    c = h.control;
    thread.resume(&mut shared, &mut h, &mut regs, &mut c, now);
    h.control = c;
    regs.pc = IMAGE + super::super::PAY_GATE;
    regs.regs[18] = 1;
    run(&mut shared, &log, &mut thread, &mut h, &mut regs, 0x520);

    let steps = log.borrow();
    let mut depth = 0i32;
    let mut slept = 0;
    for &step in steps.iter() {
        match step {
            Step::Borrow => depth += 1,
            Step::Release => depth -= 1,
            Step::Sleeps(name) => {
                slept += 1;
                assert_eq!(depth, 0, "{name} runs inside a borrow: {steps:?}");
            }
        }
    }
    assert_eq!(depth, 0);
    // The mapping lookup, the source read, three pinned pages and the charge.
    assert_eq!(slept, 6, "{steps:?}");
}

#[test]
fn a_fresh_sibling_reports_shared_counters_without_wrapping_or_writing_them() {
    let cfg = configure(PERIOD.into(), 4096, 32).unwrap();
    let mut shared = Shared::default();
    let mut thread = ThreadState::default();
    let mut control = Control::default();
    shared.init(BASE, cfg, u64::MAX, &mut control);
    thread.init(cfg);
    // Another thread of the same address space took every cold lookup so far.
    shared.cache.stats.misses = 40;
    let reported = *thread.snapshot(&shared, 7, 0);
    assert_eq!(
        (reported.misses, reported.debits, reported.hits),
        (40, 0, 0)
    );
    assert_eq!(reported.pages, 7);
    // Reporting leaves the shared counters alone: Linux copies the private
    // result out and a fault there must not expose shared, changing storage.
    assert_eq!(shared.cache.stats.pages, 0);
    assert_eq!(shared.cache.stats.debits, 0);
    assert_eq!(shared.cache.stats.hits, 0);
}

#[test]
fn shared_cache_abandons_publish_if_page_alloc_switches_threads() {
    let (mut rt, mut h) = system(16);
    let (mut block, action) = fetch(&mut rt, &mut h, PC, &[RET], text(1));
    assert_eq!(action, Fetch::Compile);
    translate(&mut block, BASE + u64::from(ARENA + CODE), IMAGE).unwrap();
    h.now = entry(1);
    h.switch_on_alloc = true;
    assert_eq!(rt.publish(&mut h, PC, 0, &block), Outcome::default());
    assert_eq!(rt.shared.cache.stats.abandoned, 1);
    assert_eq!(rt.shared.cache.stats.compilations, 0);
    assert_eq!(rt.shared.cache.destination(), ARENA);
    assert_eq!(resident32(&h, bucket(PC)), Some(0));
}
