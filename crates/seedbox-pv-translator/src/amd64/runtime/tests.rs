extern crate std;

use super::*;
use core::cell::{Cell, RefCell};
use std::{rc::Rc, vec::Vec};

const PC: u64 = 0x400000;
const BASE: u64 = 0x7f00_0000_0000;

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
struct Spans<'a> {
    shared: &'a mut Shared,
    log: Log,
}

impl Mm for Spans<'_> {
    fn with<R>(&mut self, act: impl FnOnce(&mut Shared) -> R) -> R {
        self.log.borrow_mut().push(Step::Borrow);
        let result = act(self.shared);
        self.log.borrow_mut().push(Step::Release);
        result
    }
}

struct Linux {
    log: Log,
    text: [u8; 2 * PAGE],
    slots: [Slot; 4],
    pinned: [bool; 4],
    immutable: bool,
    stamp: Stamp,
    switch_on_read: bool,
    switch_on_alloc: bool,
    reads: usize,
    charges: usize,
    clock_reads: core::cell::Cell<u64>,
    pages: usize,
    executable: bool,
    readable: bool,
    truncated: bool,
}

impl Guest for Linux {
    fn slot(&self, id: u16) -> Option<&Slot> {
        self.slots.get(usize::from(id))
    }
    fn writable(&mut self, id: u16) -> Option<&mut Slot> {
        // Only a cold page allocates, and only allocation can sleep and run
        // a sibling thread of the same address space.
        if let Some(pinned) = self.pinned.get_mut(usize::from(id)) {
            if !*pinned {
                *pinned = true;
                self.log.borrow_mut().push(Step::Sleeps("pin"));
                if self.switch_on_alloc {
                    self.stamp.switches += 1;
                    self.switch_on_alloc = false;
                }
            }
        }
        self.slots.get_mut(usize::from(id))
    }
    fn observe(&self) -> Stamp {
        self.stamp
    }
    fn mapping(&self, pc: u64) -> Mapping {
        // Linux takes the mapping lock, which it can sleep on.
        self.log.borrow_mut().push(Step::Sleeps("mapping"));
        Mapping {
            present: u8::from(pc.wrapping_sub(PC) < (self.pages * PAGE) as u64),
            executable: self.executable.into(),
            readable: self.readable.into(),
            boot_file: self.immutable.into(),
            ..Mapping::default()
        }
    }
    fn read(&mut self, pc: u64, out: &mut [u8]) -> bool {
        // Reading application text can fault.
        self.log.borrow_mut().push(Step::Sleeps("read"));
        self.reads += 1;
        assert!(pc as usize % PAGE + out.len() <= PAGE);
        if self.switch_on_read {
            self.stamp.switches += 1;
            self.switch_on_read = false;
        }
        let start = (pc - PC) as usize;
        out.copy_from_slice(&self.text[start..start + out.len()]);
        !self.truncated
    }
    fn charge(&mut self) {
        // A progress charge can yield the CPU to a sibling thread.
        self.log.borrow_mut().push(Step::Sleeps("charge"));
        self.charges += 1;
    }
    fn clock(&self) -> u64 {
        let n = self.clock_reads.get();
        self.clock_reads.set(n + 1);
        0x1234_5678_9012_3456 + n
    }
}

struct Task {
    state: State,
    linux: Linux,
    ctl: Cell<Control>,
    frame: Frame,
}

fn zero_shared() -> Shared {
    Shared {
        compilations: 0,
        hits: 0,
        links: 0,
        resets: 0,
        base: 0,
        text: 0,
        capacity: 0,
        used: 0,
        vma: VmaCache::default(),
        buckets: [0; BUCKETS],
    }
}

fn zero_thread() -> ThreadState {
    ThreadState {
        snapshot: Stats::default(),
        charges: 0,
        draws: 0,
        pieces: 0,
        seed: 0,
        restart: 0,
        original_count: 0,
        tail: 0,
        piece: 0,
        pending_reset: 0,
        period: 0,
        credits: 0,
        pending: 0,
        at: 0,
        remaining: 0,
        restart_left: 0,
        extra: 0,
        refused: Refused::No,
    }
}

impl Task {
    fn new(bytes: &[u8], period: u32) -> Self {
        let mut task = Self {
            linux: Linux {
                log: Log::default(),
                text: [0xcc; 2 * PAGE],
                slots: [const { Slot::EMPTY }; 4],
                pinned: [false; 4],
                stamp: Stamp::default(),
                immutable: true,
                switch_on_read: false,
                switch_on_alloc: false,
                reads: 0,
                charges: 0,
                clock_reads: core::cell::Cell::new(0),
                pages: 2,
                executable: true,
                readable: true,
                truncated: false,
            },
            frame: Frame {
                ip: PC,
                ..Frame::default()
            },
            ctl: Cell::new(Control::default()),
            state: State {
                thread: zero_thread(),
                shared: zero_shared(),
            },
        };
        task.linux.text[..bytes.len()].copy_from_slice(bytes);
        task.state.init(&task.ctl, BASE, period, 4, 42);
        task
    }
    fn dispatch(&mut self) -> Outcome {
        for _ in 0..5 {
            let outcome = self
                .state
                .dispatch(&mut self.linux, &self.ctl, &mut self.frame);
            if outcome.reason != Reason::Retry {
                return outcome;
            }
        }
        panic!("failed to reach an application operation")
    }
    fn enter(&mut self) -> usize {
        assert_eq!(self.dispatch().reason, Reason::Ready);
        ((self.frame.ip - BASE - PAGE as u64) as usize) / emit::SIZE
    }
    fn recover(&mut self, slot: usize, offset: u8, entry: Entry) -> bool {
        let after = match entry {
            Entry::Interrupt => 0,
            Entry::Break => 1,
            Entry::Syscall => 2,
        };
        self.frame.ip =
            self.state.shared.address(slot as u16) + emit::ENTRY as u64 + u64::from(offset) + after;
        self.state
            .recover(&self.linux, &self.ctl, &mut self.frame, entry)
            .unwrap()
    }
    fn stop(&mut self, id: usize, how: u8, entry: Entry) -> bool {
        let slot = &self.linux.slots[id];
        let offset = (0..slot.length)
            .find(|&n| slot.row(n).unwrap().how == how)
            .unwrap();
        self.recover(id, offset, entry)
    }
}

#[test]
fn debit_once_through_eviction_splits_and_fetch_retries() {
    for capacity in [1, 4] {
        for period in [1, 2, 5] {
            let mut t = Task::new(&[0x90; 128], period);
            t.state.shared.capacity = capacity;
            t.linux.switch_on_read = true;
            while t.frame.ip < PC + 128 {
                let id = t.enter();
                t.stop(id, emit::FIRST, Entry::Break);
            }
            assert_eq!(t.frame.ip, PC + 128);
            assert_eq!(t.state.stats().debits, 2);
            assert_eq!(t.linux.charges, 2 / period as usize);
        }
    }
}

#[test]
fn first_fetch_fault_and_a_real_straddling_instruction_keep_their_address() {
    let mut t = Task::new(&[], 1);
    t.linux.pages = 1;
    t.frame.ip += PAGE as u64 - 2;
    t.linux.text[PAGE - 2..PAGE + 1].copy_from_slice(&[0x90, 0x0f, 0x05]);
    let id = t.enter();
    assert_eq!(t.linux.reads, 1);
    t.stop(id, emit::FIRST, Entry::Break);
    assert_eq!(t.frame.ip, PC + PAGE as u64 - 1);
    let fault = t.dispatch();
    assert_eq!(fault.reason, Reason::Unmapped);
    assert_eq!(fault.address, PC + PAGE as u64);
    assert_eq!(t.linux.charges, 1);
    t.linux.pages = 2;
    let id = t.enter();
    t.stop(id, emit::SYSCALL, Entry::Syscall);
    assert_eq!(t.frame.ip, PC + PAGE as u64 + 1);
    assert_eq!(t.frame.cx, t.frame.ip);
    assert_eq!(t.linux.charges, 1);
    t.frame.ip -= 2; // kernel restart
    t.enter();
    assert_eq!(t.linux.charges, 1);
}

#[test]
fn mutable_alias_and_permission_changes_always_revalidate() {
    let mut t = Task::new(&[0xeb, 0xfe], 9);
    t.linux.immutable = false;
    let first = t.enter();
    t.stop(first, emit::FIRST, Entry::Break);
    t.linux.text[1] = 0;
    let next = t.enter();
    assert_ne!(first, next);
    assert_eq!(t.state.shared.links, 0);
    t.stop(next, emit::FIRST, Entry::Break);
    assert_eq!(t.frame.ip, PC + 2);
    t.frame.ip = PC;
    t.linux.executable = false;
    assert_eq!(t.dispatch().reason, Reason::Denied);
    t.linux.executable = true;
    t.linux.truncated = true;
    assert_eq!(t.dispatch().reason, Reason::Truncated);
}

#[test]
fn inaccessible_and_nonexecutable_fetches_have_distinct_page_faults() {
    let mut t = Task::new(&[], 1);
    t.linux.executable = false;
    t.linux.readable = false;
    assert_eq!(t.dispatch().reason, Reason::Inaccessible);
    assert_eq!(t.linux.reads, 0);

    t.linux.readable = true;
    assert_eq!(t.dispatch().reason, Reason::Denied);
    assert_eq!(t.linux.reads, 1);
    t.linux.truncated = true;
    assert_eq!(t.dispatch().reason, Reason::Truncated);
    assert_eq!(t.linux.reads, 2);
    assert_eq!(t.linux.charges, 1);
}

#[test]
fn links_enter_before_debit_and_invalidating_text_retires_incoming_edges() {
    let mut t = Task::new(&[0xeb, 0xfe], 4);
    let id = t.enter();
    t.stop(id, emit::FIRST, Entry::Break);
    assert_eq!(id, t.enter());
    let slot = &t.linux.slots[id];
    assert_eq!(slot.code[slot.body as usize], 0xe9);
    assert_eq!(t.state.shared.links, 1);
    assert_eq!(t.linux.reads, 1);
    t.recover(id, 0, Entry::Interrupt);
    t.linux.stamp.text += 1;
    t.linux.text[1] = 0;
    let next = t.enter();
    t.stop(next, emit::FIRST, Entry::Break);
    assert_eq!(t.frame.ip, PC + 2);
    assert_eq!(t.state.shared.resets, 1);
}

#[test]
fn meter_uses_stored_credit_as_the_commit_point() {
    for (at, left, stored) in [
        (0, 0, 1),
        (7, 0, 1),
        (16, 0, 1),
        (22, 64, 0),
        (26, 64, 0),
        (27, 64, 1),
    ] {
        let mut t = Task::new(&[0xeb, 0xfe], 3);
        let id = t.enter();
        t.frame.cx = if at == 0 { 123 } else { 0 };
        t.ctl.set(Control {
            saved: 123,
            credits: stored,
            ..t.ctl.get()
        });
        t.recover(id, at, Entry::Interrupt);
        assert_eq!(t.frame.cx, 123);
        assert_eq!(t.state.thread.remaining, left);
        t.enter();
        assert_eq!(t.linux.charges, usize::from(at != 27));
    }
}

#[test]
fn partial_rep_restores_full_counter_and_only_charges_new_pieces() {
    let mut t = Task::new(&[0xf3, 0xa4], 1);
    t.frame.cx = 600;
    t.frame.flags = 1 << 10;
    let first = t.enter();
    assert_eq!(t.frame.cx, 256);
    t.frame.cx -= 111;
    t.stop(first, emit::STRING, Entry::Interrupt);
    assert_eq!(t.frame.cx, 489);
    let id = t.enter();
    assert_eq!(t.frame.cx, 145);
    for expected in [344, 88, 0] {
        t.frame.cx = 0;
        t.stop(id, emit::STRING_DONE, Entry::Break);
        assert_eq!(t.frame.cx, expected);
        if expected != 0 {
            assert_eq!(t.enter(), id);
            assert_eq!(t.frame.cx, expected.min(256));
        }
    }
    assert_eq!(t.frame.ip, PC + 2);
    assert_eq!(t.frame.flags, 1 << 10);
    assert_eq!(t.state.thread.remaining, 63);
    assert_eq!(t.linux.charges, 3);
}

#[test]
fn zero_count_addr32_rep_preserves_the_native_counter_result() {
    // An address-size override selects ECX. With zero iterations we did
    // not replace RCX, so recovery must leave the hardware result alone.
    let original = 0x1234_5678_0000_0000;
    for completed in [original, 0] {
        let mut t = Task::new(&[0x67, 0xf3, 0xa4], 1);
        t.frame.cx = original;
        let id = t.enter();
        assert_eq!(t.frame.cx, original);
        t.frame.cx = completed;
        t.stop(id, emit::STRING_DONE, Entry::Break);
        assert_eq!(t.frame.cx, completed);
        assert_eq!(t.frame.ip, PC + 3);
        assert_eq!(t.linux.charges, 1);
    }
}

#[test]
fn rep_compare_can_stop_exactly_at_a_piece_boundary() {
    for (prefix, flags) in [(0xf2, ZF), (0xf3, 0)] {
        let mut t = Task::new(&[prefix, 0xa6], 1);
        t.frame.cx = 1024;
        let id = t.enter();
        t.frame.cx = 0;
        t.frame.flags = flags;
        t.stop(id, emit::STRING_DONE, Entry::Break);
        assert_eq!(t.frame.ip, PC + 2);
        assert_eq!(t.frame.cx, 768);
        assert_eq!(t.linux.charges, 1);
    }
}

#[test]
fn interrupted_clock_reads_advance_time_once_without_splitting_a_logical_block() {
    // RDTSC, RDTSCP, SYSCALL. Keep only one slot so resuming at a new
    // instruction also exercises cache turnover between clock reads.
    let mut t = Task::new(&[0x0f, 0x31, 0x0f, 0x01, 0xf9, 0x0f, 0x05], 1);
    t.state.shared.capacity = 1;
    t.frame.cx = 77;
    for (reads, how, offset) in [(0, emit::RDTSC, 2), (1, emit::RDTSCP, 5)] {
        let before = t.frame;
        let id = t.enter();
        t.stop(id, how, Entry::Interrupt);
        assert_eq!(t.frame, before);
        assert_eq!(t.linux.clock_reads.get(), reads);

        let id = t.enter();
        t.stop(id, how, Entry::Break);
        assert_eq!(t.linux.clock_reads.get(), reads + 1);
        assert_eq!(t.frame.ip, PC + offset);
        assert_eq!(t.frame.ax, 0x9012_3456 + reads);
        assert_eq!(t.frame.dx, 0x1234_5678);
        assert_eq!(t.frame.cx, if how == emit::RDTSCP { 0 } else { 77 });
    }
    let id = t.enter();
    t.stop(id, emit::SYSCALL, Entry::Syscall);
    assert_eq!(t.linux.charges, 1);
    assert_eq!(t.state.stats().debits, 1);
}

/// A task stopped in the IRETQ at PC, with its stack words already popped.
fn returning(popped: [u64; 5], flags: u64) -> (Task, usize, Frame) {
    let mut t = Task::new(&[0x48, 0xcf], 1);
    t.frame.cs = 0x33;
    t.frame.ss = 0x2b;
    t.frame.sp = 0x7000;
    t.frame.flags = flags;
    t.frame.ax = 77;
    let before = t.frame;
    let id = t.enter();
    t.ctl.set(Control {
        saved: before.sp,
        popped,
        ..t.ctl.get()
    });
    t.frame.sp += 40;
    (t, id, before)
}

#[test]
fn iretq_commits_five_words_once_and_only_at_its_trap() {
    let popped = [PC + 2, !0xffff | 0x33, u64::MAX, 0x1234_5678_9abc, 0x2b];
    for (at, entry) in [
        (5, Entry::Interrupt), // a fault or interrupt between two pops
        (emit::INTERRUPT_RETURN, Entry::Interrupt),
    ] {
        let (mut t, id, before) = returning(popped, 0x202);
        assert!(t.stop(id, at, entry));
        assert_eq!(t.frame, before);
        // The retried IRETQ is already paid for.
        t.enter();
        assert_eq!(t.linux.charges, 1);
    }
    // IF, IOPL, VM, VIF, VIP and the reserved bits keep their values.
    for (before_flags, flags, after) in [
        (0x202, u64::MAX, 0x25_4fd7),
        (0x24_0ed7, 0, 0x202),
        (0x202, 0x100, 0x302),
    ] {
        let mut popped = popped;
        popped[2] = flags;
        let (mut t, id, before) = returning(popped, before_flags);
        assert!(t.stop(id, emit::INTERRUPT_RETURN, Entry::Break));
        let expected = Frame {
            ip: PC + 2,
            sp: 0x1234_5678_9abc,
            flags: after,
            ..before
        };
        assert_eq!(t.frame, expected);
        // The target starts a new logical block, as after any transfer.
        t.enter();
        assert_eq!(t.linux.charges, 2);
        assert_eq!(t.state.shared.links, 0);
    }
}

#[test]
fn iretq_reports_what_the_processor_refuses_and_changes_nothing() {
    let good = [PC + 1, 0x33, 0x202, 0x8000, 0x2b];
    let with = |word: usize, value| {
        let mut popped = good;
        popped[word] = value;
        popped
    };
    for (popped, flags, reason, bytes) in [
        (with(1, 0x23), 0x202, Reason::Unsupported, 0xcf48),
        (with(1, 0x03), 0x202, Reason::Protection, 0),
        (with(1, 0x30), 0x202, Reason::Protection, 0x30),
        (with(1, 0x0f), 0x202, Reason::Unsupported, 0xcf48),
        (with(4, 0x07), 0x202, Reason::Unsupported, 0xcf48),
        (with(4, 0x00), 0x202, Reason::Protection, 0),
        (with(4, 0x33), 0x202, Reason::Protection, 0x30),
        (with(0, 1 << 47), 0x202, Reason::Protection, 0),
        (with(0, !0 << 48), 0x202, Reason::Protection, 0),
        (good, 0x202 | NT, Reason::Protection, 0),
    ] {
        let (mut t, id, before) = returning(popped, flags);
        assert!(t.stop(id, emit::INTERRUPT_RETURN, Entry::Break));
        assert_eq!(t.frame, before);
        let out = t.dispatch();
        assert_eq!((out.reason, out.address, out.bytes), (reason, PC, bytes));
        assert_eq!(t.linux.charges, 1);
        // Handled without moving the PC, it is tried again.
        t.enter();
        assert_eq!(t.linux.charges, 1);
        // A signal that arrives first drops the report with the attempt.
        t.stop(id, emit::INTERRUPT_RETURN, Entry::Break);
        t.state.transfer();
        t.enter();
    }
}

#[test]
fn entropy_commits_only_at_the_trap_and_preserves_other_flags() {
    for (bytes, mask) in [
        (&[0x66, 0x0f, 0xc7, 0xf0][..], 0xffffu64),
        (&[0x0f, 0xc7, 0xf8], 0xffff_ffff),
        (&[0x48, 0x0f, 0xc7, 0xf0], u64::MAX),
    ] {
        let mut t = Task::new(bytes, 1);
        t.frame.ax = u64::MAX;
        t.frame.flags = 0xcd7;
        let id = t.enter();
        t.stop(id, emit::RANDOM, Entry::Interrupt);
        assert_eq!(t.frame.ax, u64::MAX);
        assert_eq!(t.state.thread.draws, 0);
        t.enter();
        t.stop(id, emit::RANDOM, Entry::Break);
        assert_eq!(t.frame.flags, 0x403);
        let high = if mask == 0xffff { !mask } else { 0 };
        assert_eq!(t.frame.ax, high | (0xbdd7_3226_2feb_6e95 & mask));
        assert_eq!(t.state.thread.draws, 1);
        assert_eq!(t.linux.charges, 1);
    }
}

#[test]
fn serializing_fallthrough_refetches_mutable_text_without_a_new_debit() {
    for opcode in [&[0x0f, 0xa2][..], &[0x0f, 0x01, 0xe8]] {
        let mut t = Task::new(opcode, 1);
        t.linux.immutable = false;
        let end = opcode.len();
        t.linux.text[end..end + 3].copy_from_slice(&[0xb0, 42, 0xc3]);
        let first = t.enter();
        assert_eq!(usize::from(t.linux.slots[first].source_len), end);
        t.linux.text[end + 1] = 83;
        t.stop(first, emit::FIRST, Entry::Break);
        assert_eq!(t.frame.ip, PC + end as u64);
        let next = t.enter();
        assert_eq!(t.state.thread.remaining, 63);
        assert_eq!(t.linux.slots[next].source[..3], [0xb0, 83, 0xc3]);
        assert_eq!(t.linux.charges, 1);
        assert_eq!(t.state.shared.links, 0);
    }
}

struct Process {
    linux: Linux,
    shared: Shared,
    ctl: Cell<Control>,
}

impl Process {
    fn new(bytes: &[u8], capacity: u16) -> Self {
        let mut p = Self {
            linux: Linux {
                log: Log::default(),
                text: [0xcc; 2 * PAGE],
                slots: [const { Slot::EMPTY }; 4],
                pinned: [false; 4],
                stamp: Stamp::default(),
                immutable: true,
                switch_on_read: false,
                switch_on_alloc: false,
                reads: 0,
                charges: 0,
                clock_reads: core::cell::Cell::new(0),
                pages: 2,
                executable: true,
                readable: true,
                truncated: false,
            },
            shared: zero_shared(),
            ctl: Cell::new(Control::default()),
        };
        p.linux.text[..bytes.len()].copy_from_slice(bytes);
        p.shared.init(BASE, capacity);
        p
    }

    fn enter(&mut self, thread: &mut ThreadState, frame: &mut Frame) -> usize {
        for _ in 0..5 {
            let out = thread.dispatch(&mut self.shared, &mut self.linux, &self.ctl, frame);
            if out.reason != Reason::Retry {
                assert_eq!(out.reason, Reason::Ready);
                return ((frame.ip - BASE - PAGE as u64) as usize) / emit::SIZE;
            }
        }
        panic!("failed to reach an application operation")
    }

    fn stop(
        &self,
        thread: &mut ThreadState,
        frame: &mut Frame,
        id: usize,
        how: u8,
        entry: Entry,
    ) -> bool {
        let slot = &self.linux.slots[id];
        let offset = (0..slot.length)
            .find(|&n| slot.row(n).unwrap().how == how)
            .unwrap();
        let after = match entry {
            Entry::Interrupt => 0,
            Entry::Break => 1,
            Entry::Syscall => 2,
        };
        frame.ip = self.shared.address(id as u16) + emit::ENTRY as u64 + u64::from(offset) + after;
        thread
            .recover(&self.shared, &self.linux, &self.ctl, frame, entry)
            .unwrap()
    }
}

#[test]
fn sibling_threads_share_cache_and_isolate_credits_and_entropy() {
    // PC+0: 48 0f c7 f0 (rdrand rax); eb fa (jmp PC+0)
    let mut proc = Process::new(&[0x48, 0x0f, 0xc7, 0xf0, 0xeb, 0xfa], 4);
    let mut t1 = zero_thread();
    let mut t2 = zero_thread();
    t1.init(5, 111);
    t2.init(5, 222);
    let mut f1 = Frame {
        ip: PC,
        ..Frame::default()
    };
    let mut f2 = Frame {
        ip: PC,
        ..Frame::default()
    };

    // Thread 1 compiles slot 0 and uses 1 credit (credits: 5 -> 4).
    let id1 = proc.enter(&mut t1, &mut f1);
    assert_eq!(proc.ctl.get().credits, 4);
    assert_eq!(proc.linux.reads, 1);
    // Simulate translated inline link spending 2 more credits on thread 1 before trapping.
    proc.ctl.set(Control {
        credits: 2,
        ..proc.ctl.get()
    });
    proc.stop(&mut t1, &mut f1, id1, emit::RANDOM, Entry::Break);
    let draw1 = f1.ax;

    // Thread 2 enters the same PC: gets an immediate shared cache hit and its own credits (5 -> 4).
    let id2 = proc.enter(&mut t2, &mut f2);
    assert_eq!(id1, id2);
    assert_eq!(proc.shared.compilations, 1);
    assert_eq!(proc.shared.hits, 1);
    assert_eq!(proc.linux.reads, 1);
    assert_eq!(proc.ctl.get().credits, 4);
    proc.stop(&mut t2, &mut f2, id2, emit::RANDOM, Entry::Break);
    assert_ne!(f2.ax, draw1);

    // Thread 1 resumes with its saved credits (2) restored into shared Control.
    proc.enter(&mut t1, &mut f1);
    assert_eq!(proc.ctl.get().credits, 2);
    assert_eq!(t1.stats(&proc.shared).debits, 3);
    assert_eq!(t2.stats(&proc.shared).debits, 1);
    assert_eq!(t1.stats(&proc.shared).draws, 1);
    assert_eq!(t2.stats(&proc.shared).draws, 1);
}

#[test]
fn a_sibling_that_links_an_exit_first_is_not_counted_twice() {
    // PC+0: jmp PC+0 (eb fe)
    let mut proc = Process::new(&[0xeb, 0xfe], 4);
    let mut t1 = zero_thread();
    let mut t2 = zero_thread();
    t1.init(5, 1);
    t2.init(5, 2);
    let mut f1 = Frame {
        ip: PC,
        ..Frame::default()
    };
    let mut f2 = Frame {
        ip: PC,
        ..Frame::default()
    };

    // Thread 1 traps on the unlinked exit of slot 0 and is preempted.
    let id = proc.enter(&mut t1, &mut f1);
    proc.stop(&mut t1, &mut f1, id, emit::FIRST, Entry::Break);

    // Thread 2 runs the same slot and links that exit to its own entry.
    let id2 = proc.enter(&mut t2, &mut f2);
    proc.stop(&mut t2, &mut f2, id2, emit::FIRST, Entry::Break);
    proc.enter(&mut t2, &mut f2);
    assert_eq!(proc.shared.links, 1);
    let code = proc.linux.slots[id].code;

    // Thread 1 resumes and must not rewrite or recount the same edge.
    proc.enter(&mut t1, &mut f1);
    assert_eq!(proc.shared.links, 1);
    assert_eq!(proc.linux.slots[id].code, code);
}

#[test]
fn sibling_reset_prevents_stale_pending_link() {
    // PC+0: jmp PC+0 (eb fe); PC+2: jmp PC+2 (eb fe)
    let mut proc = Process::new(&[0xeb, 0xfe, 0xeb, 0xfe], 1);
    let mut t1 = zero_thread();
    let mut t2 = zero_thread();
    t1.init(5, 1);
    t2.init(5, 2);
    let mut f1 = Frame {
        ip: PC,
        ..Frame::default()
    };
    let mut f2 = Frame {
        ip: PC + 2,
        ..Frame::default()
    };

    // Thread 1 compiles slot 0 (PC+0) and traps on FIRST, leaving pending=1 at reset 0.
    let id1 = proc.enter(&mut t1, &mut f1);
    assert_eq!(id1, 0);
    proc.stop(&mut t1, &mut f1, id1, emit::FIRST, Entry::Break);

    // Thread 2 overflows the 1-slot cache (resets=1), recycling slot 0 for PC+2.
    let id2 = proc.enter(&mut t2, &mut f2);
    assert_eq!(id2, 0);
    assert_eq!(proc.shared.resets, 1);

    // Thread 1 resumes at PC+0: must not patch recycled slot 0 with a stale link.
    let id1_again = proc.enter(&mut t1, &mut f1);
    assert_eq!(id1_again, 0);
    assert_eq!(proc.shared.resets, 2);
    assert_eq!(proc.shared.links, 0);
}

#[test]
fn a_full_cache_survives_a_sibling_lookup_that_sleeps() {
    // One slot, so the next compilation must recycle it: PC+0 and PC+2 both
    // jmp to themselves (eb fe).
    let mut proc = Process::new(&[0xeb, 0xfe, 0xeb, 0xfe], 1);
    let mut t1 = zero_thread();
    let mut t2 = zero_thread();
    t1.init(5, 1);
    t2.init(5, 2);
    let mut f1 = Frame {
        ip: PC,
        ..Frame::default()
    };
    let mut f2 = Frame {
        ip: PC + 2,
        ..Frame::default()
    };

    // Thread 1 fills the only slot.
    assert_eq!(proc.enter(&mut t1, &mut f1), 0);
    assert_eq!(proc.shared.used, 1);
    assert_eq!(proc.shared.capacity, 1);

    // Thread 2 sleeps reading the source of a cold PC. The full cache must
    // still hold thread 1's block when it retries.
    proc.linux.switch_on_read = true;
    let out = t2.dispatch(&mut proc.shared, &mut proc.linux, &proc.ctl, &mut f2);
    assert_eq!(out.reason, Reason::Retry);
    assert_eq!(proc.shared.resets, 0);
    assert_eq!(proc.shared.used, 1);
    assert_eq!(proc.linux.slots[0].pc, PC);

    // The retry then recycles the slot, exactly once.
    assert_eq!(proc.enter(&mut t2, &mut f2), 0);
    assert_eq!(proc.shared.resets, 1);
    assert_eq!(proc.linux.slots[0].pc, PC + 2);
}

#[test]
fn sleeping_alloc_or_read_retries_without_wiping_sibling_cache() {
    let mut proc = Process::new(&[0xeb, 0xfe, 0xeb, 0xfe, 0xeb, 0xfe], 4);
    let mut t1 = zero_thread();
    let mut t2 = zero_thread();
    t1.init(5, 1);
    t2.init(5, 2);
    let mut f1 = Frame {
        ip: PC,
        ..Frame::default()
    };
    let mut f2 = Frame {
        ip: PC + 2,
        ..Frame::default()
    };

    // Thread 1 populates slot 0.
    let id1 = proc.enter(&mut t1, &mut f1);
    assert_eq!(id1, 0);
    assert_eq!(proc.shared.compilations, 1);

    // Thread 2 sleeps on source read: must retry without resetting slot 0.
    proc.linux.switch_on_read = true;
    let out = t2.dispatch(&mut proc.shared, &mut proc.linux, &proc.ctl, &mut f2);
    assert_eq!(out.reason, Reason::Retry);
    assert_eq!(proc.shared.resets, 0);
    assert_eq!(proc.shared.compilations, 1);

    // Thread 2 sleeps on slot allocation: must retry without resetting slot 0 or double-debiting.
    proc.linux.switch_on_alloc = true;
    let out = t2.dispatch(&mut proc.shared, &mut proc.linux, &proc.ctl, &mut f2);
    assert_eq!(out.reason, Reason::Retry);
    assert_eq!(proc.shared.resets, 0);
    assert_eq!(proc.shared.compilations, 1);

    // Next retry succeeds, placing thread 2 in slot 1 while preserving slot 0.
    let id2 = proc.enter(&mut t2, &mut f2);
    assert_eq!(id2, 1);
    assert_eq!(proc.shared.resets, 0);
    assert_eq!(proc.shared.compilations, 2);
    assert_eq!(t2.stats(&proc.shared).debits, 1);
}

#[test]
fn no_borrow_of_the_shared_cache_spans_a_call_that_can_sleep() {
    // PC+0: 48 0f c7 f0 (rdrand rax); eb fa (jmp PC+0)
    let mut proc = Process::new(&[0x48, 0x0f, 0xc7, 0xf0, 0xeb, 0xfa], 4);
    let log = proc.linux.log.clone();
    let mut thread = zero_thread();
    thread.init(1, 7);
    let mut frame = Frame {
        ip: PC,
        ..Frame::default()
    };
    // One credit per period charges guest progress on the first entry, and
    // the cold lookup reads the mapping, the source bytes and a slot page.
    for _ in 0..2 {
        let mut spans = Spans {
            shared: &mut proc.shared,
            log: log.clone(),
        };
        thread.dispatch(&mut spans, &mut proc.linux, &proc.ctl, &mut frame);
    }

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
    assert!(slept >= 4, "{steps:?}");
}
