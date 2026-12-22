use super::super::{
    memory::GRANULE, State, Stop, BOUND, EVENT_MMIO, HOST_BOUND, HOST_WAKE, IRQ_DEFERRED, LAST,
    NOW, SYSCALL_COST, TIMER_DEADLINE, TIMER_ENABLE, TRANSMIT_LOG_CAPACITY, TRANSMIT_LOG_COUNT,
    TRANSMIT_LOG_ENTRIES, TRANSMIT_LOG_ENTRY, WAKE,
};
use super::*;
use std::{
    collections::{BTreeMap, VecDeque},
    rc::Rc,
};
struct Scripted {
    core: [u64; 34],
    system: BTreeMap<u16, u64>,
    exits: VecDeque<Exit>,
    /// What the guest does once `exits` is empty, between its exits.
    program: VecDeque<Step>,
    /// The size of the NIC transmit queue the program sends on.
    transmit: u16,
    ram: Rc<Memory>,
    page: Rc<Memory>,
    entries: usize,
    irqs: Vec<(u32, bool)>,
}
/// One step of a scripted guest's program.
#[derive(Clone, Debug)]
enum Step {
    /// Read the clock at this time, as `seedbox_read` does: past the
    /// published bound it yields, and reads again when next entered.
    Clock(u64),
    /// Make one frame with this tag available on the NIC's transmit queue
    /// ([`transmitting`]) and notify the queue: log the notify, as the guest
    /// kernel does, if nothing would interrupt or stop the guest there and
    /// the log has room, or else trap.
    Send(u8),
    /// Ask for transmit interrupts, or suppress them.
    Interrupts(bool),
    /// Charge up to this time, as `seedbox_charge` does: up to the published
    /// bound, then yield there, and charge on when next entered.
    Charge(u64),
    /// Mask interrupts, or unmask them.
    Mask(bool),
    /// Arm the timer at this deadline as the guest kernel's clockevent does
    /// (`__efistub_seedbox_next_event`): in the page if the host enables it,
    /// interrupts are masked and none waits, or else by a trapped write.
    Arm(u64),
    /// Exit so.
    Exit(Exit),
}
impl Scripted {
    /// The next exit of the guest's program, having done what comes before it.
    fn run_program(&mut self) -> Result<Exit> {
        while let Some(step) = self.program.pop_front() {
            match step {
                Step::Clock(time) => {
                    if time > self.page.word(BOUND) {
                        self.program.push_front(step);
                        return Ok(clock_yield());
                    }
                    self.page.set_word(LAST, time.max(self.page.word(LAST)));
                }
                Step::Send(tag) => {
                    offer_frame(&self.ram, self.transmit, tag);
                    if !self.log_transmit() {
                        return Ok(transmit_notify());
                    }
                }
                Step::Interrupts(on) => {
                    let flags = RINGS[1][1];
                    let value = if on { 0 } else { 1u16 };
                    unsafe {
                        self.ram.modify(|ram| {
                            ram[flags..flags + 2].copy_from_slice(&value.to_le_bytes())
                        })
                    };
                }
                Step::Charge(time) => {
                    let (last, bound) = (self.page.word(LAST), self.page.word(BOUND));
                    if last < time {
                        self.page.set_word(LAST, time.min(bound.max(last)));
                        if time > bound {
                            self.program.push_front(step);
                            return Ok(clock_yield());
                        }
                    }
                }
                Step::Mask(on) => {
                    let pstate = &mut self.core[PSTATE as usize];
                    *pstate = if on {
                        *pstate | PSTATE_I
                    } else {
                        *pstate & !PSTATE_I
                    };
                }
                Step::Arm(deadline) => {
                    if !self.arm_in_page(deadline) {
                        return Ok(arm(deadline));
                    }
                }
                Step::Exit(exit) => return Ok(exit),
            }
        }
        Err("unexpected scripted entry".into())
    }
}
impl Scripted {
    /// The guest kernel's transmit notify (`__efistub_seedbox_vm_notify` and
    /// `__efistub_seedbox_log_transmit`): log it if transmit interrupts are
    /// suppressed, fewer than 64 chains are outstanding, the clock is before
    /// the bound, no interrupt waits and the log has room.
    fn log_transmit(&self) -> bool {
        let ram = unsafe { self.ram.bytes() };
        let word = |at: usize| u16::from_le_bytes([ram[at], ram[at + 1]]);
        let [_, available, used] = RINGS[1];
        let page = &self.page;
        let count = page.word(TRANSMIT_LOG_COUNT);
        let avail = word(available + 2);
        if word(available) & 1 == 0
            || avail.wrapping_sub(word(used + 2)) >= 64
            || page.word(LAST) >= page.word(BOUND)
            || page.word(IRQ_DEFERRED) != 0
            || count >= page.word(TRANSMIT_LOG_CAPACITY)
        {
            return false;
        }
        let at = TRANSMIT_LOG_ENTRIES + count as usize * TRANSMIT_LOG_ENTRY;
        page.set_word(at, page.word(LAST));
        page.set_word(at + 8, avail.into());
        page.set_word(TRANSMIT_LOG_COUNT, count + 1);
        true
    }
}
impl Scripted {
    /// The guest kernel's page arm (`__efistub_seedbox_next_event`): with the
    /// host's enable, interrupts masked and none waiting, store the deadline
    /// and make it the guest's own limit, the earlier of it and the host's
    /// bound and wake without it.
    fn arm_in_page(&self, deadline: u64) -> bool {
        let page = &self.page;
        if page.word(TIMER_ENABLE) == 0
            || self.core[PSTATE as usize] & PSTATE_I == 0
            || page.word(IRQ_DEFERRED) != 0
        {
            return false;
        }
        page.set_word(TIMER_DEADLINE, deadline);
        page.set_word(BOUND, page.word(HOST_BOUND).min(deadline));
        page.set_word(WAKE, page.word(HOST_WAKE).min(deadline));
        true
    }
}
impl Backend for Scripted {
    fn create(ram: Rc<Memory>, page: Rc<Memory>) -> Result<Self> {
        Ok(Self {
            core: [0; 34],
            system: BTreeMap::new(),
            exits: VecDeque::new(),
            program: VecDeque::new(),
            transmit: 0,
            ram,
            page,
            entries: 0,
            irqs: Vec::new(),
        })
    }
    fn core(&self, r: u32) -> Result<u64> {
        Ok(self.core[r as usize])
    }
    fn set_core(&mut self, r: u32, v: u64) -> Result<()> {
        self.core[r as usize] = v;
        Ok(())
    }
    fn system(&self, r: u16) -> Result<u64> {
        Ok(*self.system.get(&r).unwrap_or(&0))
    }
    fn set_system(&mut self, r: u16, v: u64) -> Result<()> {
        self.system.insert(r, v);
        Ok(())
    }
    fn enter(&mut self) -> Result<Exit> {
        self.entries += 1;
        match self.exits.pop_front() {
            Some(exit) => Ok(exit),
            None => self.run_program(),
        }
    }
    fn complete(&mut self, _: Option<u64>) -> Result<()> {
        Ok(())
    }
    fn irq(&mut self, n: u32, v: bool) -> Result<()> {
        self.irqs.push((n, v));
        Ok(())
    }
    fn canonical_pending_io(&self) -> Result<Vec<u8>> {
        Ok(vec![0])
    }
    fn stopped_parts(&mut self) -> Result<Vec<(String, String)>> {
        // The scripted register file, not a native register projection.
        Ok(vec![super::super::evidence::part(
            "cpu",
            &(&self.core[..], &self.system),
        )?])
    }
    // Retained snapshots keep no native state of the script, and no test
    // snapshots a machine whose program writes guest RAM, so there is
    // nothing to track, collect or reset.
    fn capture(&self) -> Result<Architecture> {
        Ok(Architecture {
            core: Vec::new(),
            system: BTreeMap::new(),
            simd: Vec::new(),
            icc: BTreeMap::new(),
            gic: Vec::new(),
        })
    }
    fn restore(&mut self, _: &Architecture) -> Result<()> {
        Ok(())
    }
    fn track(&mut self) -> Result<()> {
        Ok(())
    }
    fn collect(&mut self) -> Result<()> {
        Ok(())
    }
    fn reset(&mut self) -> Result<()> {
        Ok(())
    }
}
fn machine() -> Machine<Scripted> {
    let mut image = vec![0; 64];
    image[16..24].copy_from_slice(&4096u64.to_le_bytes());
    image[56..60].copy_from_slice(b"ARM\x64");
    Machine::boot(&image, b"initrd", 7, "", None, None).unwrap()
}
fn ready() -> Exit {
    Exit::Mmio {
        address: 0x0a01_0020,
        width: 8,
        write: true,
        value: 4,
    }
}
fn idle() -> Exit {
    Exit::Mmio {
        address: 0x0a01_0010,
        width: 8,
        write: true,
        value: 0,
    }
}
#[test]
fn pending_cross_channel_writes_capture_ties_and_drain_once() {
    use seedbox_machine::pv::transport::{GuestWrite, LifecycleWrite};
    let mut vm = machine();
    vm.state.now = 3;
    vm.uart(0, 4, true, b'A' as u64).unwrap();
    vm.state.console.output.push(3, b"SBX_READY1\n".to_vec());
    vm.collect_lifecycle();
    vm.uart(0, 4, true, b'B' as u64).unwrap();
    vm.state.now = 10;
    let image = serde_json::to_vec(&vm.state).unwrap();
    let mut restored: State = serde_json::from_slice(&image).unwrap();
    assert_eq!(
        std::mem::take(&mut restored.writes),
        [
            GuestWrite::Console(LifecycleWrite {
                time: 3,
                bytes: b"A".to_vec()
            }),
            GuestWrite::Lifecycle(LifecycleWrite {
                time: 3,
                bytes: b"SBX_READY1\n".to_vec()
            }),
            GuestWrite::Console(LifecycleWrite {
                time: 3,
                bytes: b"B".to_vec()
            }),
        ]
    );
    assert!(restored.writes.is_empty());
    assert!(restored.console.output.drain().is_empty());
    assert_eq!(vm.output, b"AB");
}

#[test]
fn host_interruptions_neither_consume_time_nor_invalidate_exclusives() {
    let mut vm = machine();
    vm.native
        .exits
        .extend([Exit::Interrupted, Exit::Interrupted, ready(), idle()]);
    assert!(matches!(
        vm.run(0, 10, 1000, false, &[], Vec::new(), &[]).unwrap(),
        Stop::Blocked(None)
    ));
    assert_eq!(vm.state.now, 0);
    assert_eq!(vm.page.word(EXCLUSIVE_EPOCH), 2);
    assert_eq!(vm.native.entries, 4);
    let entries = vm.native.entries;
    assert!(matches!(
        vm.run(25, 25, 1000, false, &[], Vec::new(), &[]).unwrap(),
        Stop::Blocked(None)
    ));
    assert_eq!(vm.page.word(EXCLUSIVE_EPOCH), 2);
    assert_eq!(vm.native.entries, entries);
    assert_eq!(vm.page.word(NOW), 25);
}
/// The limit is zero here, so an interruption that finds the clock where the
/// one before it did reaches it.
#[cfg(target_os = "macos")]
#[test]
fn a_run_fails_once_the_guests_clock_stands_still_for_the_limit() {
    use Step::{Clock, Exit as Leave};
    // A clock that has moved between interruptions, however little, is no
    // stall, and nor is one at the same time in the next run.
    let mut vm = machine();
    vm.stall.limit_ns = 0;
    vm.native.exits.push_back(ready());
    vm.native.program.extend([
        Leave(Exit::Interrupted),
        Clock(1),
        Leave(Exit::Interrupted),
        Clock(2),
        Leave(Exit::Interrupted),
        Leave(idle()),
    ]);
    let run = |vm: &mut Machine<Scripted>, now| vm.run(now, 10, 1000, false, &[], Vec::new(), &[]);
    assert!(matches!(run(&mut vm, 0).unwrap(), Stop::Blocked(None)));
    vm.native
        .program
        .extend([Leave(Exit::Interrupted), Leave(idle())]);
    vm.state.idle = false;
    assert!(matches!(run(&mut vm, 2).unwrap(), Stop::Blocked(None)));

    vm.native
        .program
        .extend([Leave(Exit::Interrupted), Leave(Exit::Interrupted)]);
    vm.native.core[PSTATE as usize] = 0x3c5;
    vm.native.core[32] = 0x4000_1234;
    vm.state.idle = false;
    let error = run(&mut vm, 2).unwrap_err();
    assert_eq!(
        error,
        "PV guest stopped advancing its clock: 0 ms of CPU time at 2 ns, \
         now at EL1 pc 0x40001234 lr 0x0"
    );
    assert_eq!((vm.state.now, vm.page.word(LAST)), (2, 2));
}
fn clock_yield() -> Exit {
    Exit::Mmio {
        address: EVENT_MMIO + 24,
        width: 8,
        write: true,
        value: 1,
    }
}
/// C3: a yield only for the run's bound leaves no trace: no witness record,
/// no reservation epoch, and the stopped page holds the machine's own wake as
/// its bound, not the run's. The next run adopts nothing and enters the guest
/// where it stopped, and the two runs record what one run would.
#[test]
fn a_yield_only_for_the_runs_bound_leaves_no_trace() {
    use seedbox_machine::machine::execution_evidence::chain;
    for wake in [None, Some(30)] {
        let start = |vm: &mut Machine<Scripted>| {
            vm.state.ready = true;
            vm.set_deadline(wake);
            // The guest has read up to the bound, 10, and reads past it.
            vm.page.set_word(LAST, 10);
        };
        let mut vm = machine();
        start(&mut vm);
        vm.native.exits.push_back(clock_yield());
        assert_eq!(
            vm.run(0, 10, 1000, false, &[], Vec::new(), &[]).unwrap(),
            Stop::Horizon
        );
        assert_eq!(vm.page.word(EXCLUSIVE_EPOCH), 0);
        assert_eq!(vm.state.witness, chain::initial());
        assert_eq!(vm.page.word(BOUND), wake.unwrap_or(u64::MAX));
        assert_eq!(vm.state.now, 10);
        vm.native.exits.push_back(idle());
        let entries = vm.native.entries;
        assert_eq!(
            vm.run(10, 20, 1000, false, &[], Vec::new(), &[]).unwrap(),
            Stop::Blocked(wake)
        );
        assert_eq!(vm.native.entries, entries + 1);
        let mut alone = machine();
        start(&mut alone);
        alone.native.exits.push_back(idle());
        alone.run(0, 20, 1000, false, &[], Vec::new(), &[]).unwrap();
        assert_eq!(vm.state.witness, alone.state.witness);
        assert_eq!(vm.page.word(EXCLUSIVE_EPOCH), 1);
        assert_eq!(alone.page.word(EXCLUSIVE_EPOCH), 1);
    }
}
/// C3: a guest that goes idle exactly at the run's bound blocks there, as it
/// does when the run would go on. Stopping at the horizon instead would have
/// the next run enter it again, for an idle exit no other schedule has.
#[test]
fn a_guest_idle_at_the_runs_bound_blocks_there() {
    let start = |vm: &mut Machine<Scripted>| {
        vm.state.ready = true;
        vm.set_deadline(Some(30));
        // The guest has read up to 5 and goes idle there.
        vm.page.set_word(LAST, 5);
        vm.native.exits.push_back(idle());
    };
    let mut vm = machine();
    start(&mut vm);
    assert_eq!(
        vm.run(0, 5, 1000, false, &[], Vec::new(), &[]).unwrap(),
        Stop::Blocked(Some(30))
    );
    // A later run that delivers nothing does not enter the idle guest.
    let entries = vm.native.entries;
    assert_eq!(
        vm.run(5, 20, 1000, false, &[], Vec::new(), &[]).unwrap(),
        Stop::Blocked(Some(30))
    );
    assert_eq!(vm.native.entries, entries);
    let mut alone = machine();
    start(&mut alone);
    assert_eq!(
        alone.run(0, 20, 1000, false, &[], Vec::new(), &[]).unwrap(),
        Stop::Blocked(Some(30))
    );
    assert_eq!(vm.state.witness, alone.state.witness);
    assert_eq!(
        vm.page.word(EXCLUSIVE_EPOCH),
        alone.page.word(EXCLUSIVE_EPOCH)
    );
}
/// A yield for the machine's own wake, or to take a deferred interrupt, is
/// recorded and advances the reservation epoch, without the run's bound.
#[test]
fn a_yield_for_the_wake_or_an_interrupt_is_recorded_without_the_bound() {
    use seedbox_machine::machine::execution_evidence::chain;
    let yielded = |at| {
        let h = chain::record(&chain::initial(), b'w', 8, at, EVENT_MMIO + 24, 1);
        chain::record(&h, b'Y', 0, at, 0, 0)
    };
    // For the wake at 30, which is also the run's bound.
    let mut vm = machine();
    vm.state.ready = true;
    vm.set_deadline(Some(30));
    vm.page.set_word(LAST, 30);
    vm.native.exits.push_back(clock_yield());
    assert_eq!(
        vm.run(0, 30, 1000, false, &[], Vec::new(), &[]).unwrap(),
        Stop::Horizon
    );
    assert_eq!(vm.page.word(EXCLUSIVE_EPOCH), 1);
    assert_eq!(vm.state.witness, yielded(30));
    assert!(vm.state.timer);
    // To take a deferred timer interrupt, with interrupts unmasked, before
    // the bound: it is pulsed there, and the guest's next exit, idle,
    // acknowledges it (its handler writes nothing).
    let mut vm = machine();
    vm.state.ready = true;
    vm.state.timer = true;
    vm.state.devices.deferred.insert(TIMER);
    vm.native.core[33] = 0;
    vm.native.exits.extend([clock_yield(), idle()]);
    assert_eq!(
        vm.run(0, 10, 1000, false, &[], Vec::new(), &[]).unwrap(),
        Stop::Blocked(None)
    );
    assert_eq!(vm.native.irqs, [(TIMER, true), (TIMER, false)]);
    assert!(!vm.state.timer);
    assert_eq!(vm.page.word(EXCLUSIVE_EPOCH), 2);
    let h = chain::record(&yielded(0), b'I', 0, 0, TIMER.into(), 0);
    assert_eq!(
        vm.state.witness,
        chain::record(&h, b'w', 8, 0, EVENT_MMIO + 16, 0)
    );
}
/// Ready a machine's disk queue in guest RAM as a driver does, with writes
/// delayed by `latency`, and submit one write at time 0. Returns when it is
/// due.
fn submit_delayed_write(vm: &mut Machine<Scripted>, latency: u64) -> u64 {
    use super::super::virtio::*;
    use seedbox_machine::pv::{DeviceFault, DiskOp};
    // The ring and its buffers, in RAM past the loaded boot.
    const RING: u64 = 64 << 20;
    let (descriptors, available, used, buffers) =
        (RING, RING + 0x1000, RING + 0x2000, RING + 0x4000);
    let base = super::super::boot::RAM_BASE;
    let ram = vm.ram.clone();
    let block = vm.block.as_mut().unwrap();
    block
        .faults_mut()
        .install(
            1,
            3,
            DeviceFault::DiskLatency {
                op: DiskOp::Write,
                latency_ns: latency,
                jitter_ns: 0,
            },
        )
        .unwrap();
    // One write of sector 1: its header, its data and its status byte.
    let mut header = 1u32.to_le_bytes().to_vec();
    header.extend([0; 4]);
    header.extend(1u64.to_le_bytes());
    let spans = [
        (buffers, 16, 0),
        (buffers + 0x100, 512, 0),
        (buffers + 0x400, 1, DESCRIPTOR_WRITE),
    ];
    unsafe {
        ram.modify(|ram| {
            let at = |offset: u64| offset as usize;
            ram[at(buffers)..at(buffers) + 16].copy_from_slice(&header);
            ram[at(buffers + 0x100)..at(buffers + 0x100) + 512].fill(7);
            for (index, &(address, length, flags)) in spans.iter().enumerate() {
                let next = index as u16 + 1;
                let flags = flags
                    | if index + 1 < spans.len() {
                        DESCRIPTOR_NEXT
                    } else {
                        0
                    };
                let entry = at(descriptors) + index * 16;
                ram[entry..entry + 8].copy_from_slice(&(base + address).to_le_bytes());
                ram[entry + 8..entry + 12].copy_from_slice(&(length as u32).to_le_bytes());
                ram[entry + 12..entry + 14].copy_from_slice(&flags.to_le_bytes());
                ram[entry + 14..entry + 16].copy_from_slice(&next.to_le_bytes());
            }
            // The chain at head 0 is the first available entry.
            ram[at(available) + 2..at(available) + 4].copy_from_slice(&1u16.to_le_bytes());
        })
    };
    let write = |block: &mut super::super::block::Block, offset, value| unsafe {
        ram.guest(|ram| block.write_traced(ram, offset, value, 0, &mut |_, _, _| {}))
            .unwrap()
    };
    write(block, STATUS, 1 | 2);
    for selector in 0..2 {
        write(block, DEVICE_FEATURES_SEL, selector);
        let offered = block.read(DEVICE_FEATURES).unwrap();
        write(block, DRIVER_FEATURES_SEL, selector);
        write(block, DRIVER_FEATURES, offered);
    }
    write(block, STATUS, 1 | 2 | STATUS_FEATURES_OK);
    write(block, QUEUE_SEL, 0);
    write(block, QUEUE_NUM, 16);
    for (low, high, address) in [
        (QUEUE_DESC_LOW, QUEUE_DESC_HIGH, descriptors),
        (QUEUE_AVAIL_LOW, QUEUE_AVAIL_HIGH, available),
        (QUEUE_USED_LOW, QUEUE_USED_HIGH, used),
    ] {
        write(block, low, (base + address) as u32);
        write(block, high, ((base + address) >> 32) as u32);
    }
    write(block, QUEUE_READY, 1);
    write(block, STATUS, 1 | 2 | STATUS_FEATURES_OK | STATUS_DRIVER_OK);
    assert_eq!(write(block, QUEUE_NOTIFY, 0), None);
    let due = block.next_due().unwrap();
    assert_eq!(due, latency);
    due
}
/// C3: a guest that yields for a disk request due now takes the request's
/// interrupt now, wherever the run ends. The yield must not complete the
/// request first and then run on to the next wake, the timer, or to the run's
/// horizon: that put the interrupt wherever the run happened to end, and
/// replays with Driver stops diverged.
#[test]
fn a_yield_for_a_due_disk_request_takes_its_interrupt_then_whatever_the_horizon() {
    use seedbox_machine::machine::disk::Store;
    let acknowledge = Exit::Mmio {
        address: super::super::DISK_MMIO + super::super::virtio::INTERRUPT_ACK,
        width: 4,
        write: true,
        value: 1,
    };
    let mut seen = Vec::new();
    let mut due = 0;
    // A horizon before the timer, at it, and past it.
    for upto in [105, 150, 400] {
        let mut store = Store::zeroed(16).unwrap();
        store.flush();
        let mut vm: Machine<Scripted> = Machine::boot(
            &{
                let mut image = vec![0; 64];
                image[16..24].copy_from_slice(&4096u64.to_le_bytes());
                image[56..60].copy_from_slice(b"ARM\x64");
                image
            },
            b"initrd",
            7,
            "",
            Some(store),
            None,
        )
        .unwrap();
        due = submit_delayed_write(&mut vm, 100);
        vm.state.ready = true;
        vm.set_deadline(Some(150));
        // Interrupts unmasked; the guest has read up to its bound, the
        // request's completion, and yields there.
        vm.native.core[33] = 0;
        vm.page.set_word(LAST, due);
        vm.native
            .exits
            .extend([clock_yield(), acknowledge.clone(), idle()]);
        let stop = vm.run(0, upto, 1000, false, &[], Vec::new(), &[]);
        seen.push((stop, vm.state.now, vm.state.witness));
    }
    assert_eq!(seen[0].0, Ok(Stop::Blocked(Some(150))));
    assert_eq!(seen[0].1, due);
    assert!(seen.iter().all(|s| *s == seen[0]), "{seen:?}");
}
#[test]
fn zero_budget_adoption_coalesces_due_timer_without_guest_entry() {
    let mut vm = machine();
    vm.state.ready = true;
    vm.state.idle = true;
    vm.set_deadline(Some(5));
    assert!(matches!(
        vm.run(20, 20, 1000, false, &[], Vec::new(), &[]).unwrap(),
        Stop::Horizon
    ));
    assert_eq!(vm.native.entries, 0);
    assert_eq!(vm.page.word(EXCLUSIVE_EPOCH), 0);
    assert_eq!(vm.state.now, 20);
    assert_eq!(vm.state.deadline, None);
    assert!(vm.state.timer);
    assert!(vm.state.devices.deferred.contains(&TIMER));
    assert_eq!(vm.page.word(IRQ_DEFERRED), 1);
}
#[test]
fn early_shutdown_buffers_once_and_does_not_invent_wakeup() {
    let mut vm = machine();
    vm.state.ready = true;
    vm.state.idle = true;
    assert!(matches!(
        vm.run(10, 10, 1000, true, &[], Vec::new(), &[]).unwrap(),
        Stop::Blocked(None)
    ));
    let state = serde_json::to_vec(&vm.state).unwrap();
    let epoch = vm.page.word(EXCLUSIVE_EPOCH);
    assert!(matches!(
        vm.run(10, 11, 1000, true, &[], Vec::new(), &[]).unwrap(),
        Stop::Blocked(None)
    ));
    assert_eq!(vm.native.entries, 0);
    assert_eq!(vm.page.word(EXCLUSIVE_EPOCH), epoch);
    assert_eq!(serde_json::to_vec(&vm.state).unwrap(), state);
}
#[test]
fn zero_budget_republishes_next_price_without_guest_entry_or_progress() {
    let mut vm = machine();
    vm.page.set_word(SYSCALL_COST, 4000);
    assert!(matches!(
        vm.run(0, 0, 1001, false, &[], Vec::new(), &[]).unwrap(),
        Stop::Horizon
    ));
    assert_eq!(vm.page.word(SYSCALL_COST), 1001);
    assert_eq!(vm.page.word(LAST), 0);
    assert_eq!(vm.page.word(EXCLUSIVE_EPOCH), 0);
    assert_eq!(vm.native.entries, 0);
    assert_eq!(vm.state.now, 0);
    vm.state.idle = true;
    vm.set_deadline(Some(500));
    assert!(matches!(
        vm.run(100, 100, 1_000_000, false, &[], Vec::new(), &[])
            .unwrap(),
        Stop::Blocked(Some(500))
    ));
    assert_eq!(vm.page.word(SYSCALL_COST), 1_000_000);
    assert_eq!(vm.state.deadline, Some(500));
    assert_eq!(vm.state.now, 100);
    assert_eq!(vm.page.word(LAST), 100);
    assert_eq!(vm.native.entries, 0);
}
#[test]
fn psci_system_off_and_reset_end_the_boot_only_after_handshake() {
    for (function, expected) in [
        (0x8400_0008u64, Stop::PoweredOff),
        (0x8400_0009, Stop::Reset),
    ] {
        let mut vm = machine();
        vm.native.core[0] = function;
        vm.native.exits.extend([Exit::Call]);
        assert!(
            vm.run(0, 10, 1000, false, &[], Vec::new(), &[]).is_err(),
            "{function:#x} before handshake"
        );
        let mut vm = machine();
        vm.native.core[0] = function;
        vm.native.exits.extend([ready(), Exit::Call]);
        assert_eq!(
            vm.run(0, 10, 1000, false, &[], Vec::new(), &[]).unwrap(),
            expected
        );
        use seedbox_machine::machine::execution_evidence::chain;
        let h = chain::record(
            &chain::initial(),
            b'w',
            8,
            0,
            super::super::EVENT_MMIO + 32,
            4,
        );
        assert_eq!(vm.state.witness, chain::record(&h, b'k', 0, 0, function, 0));
        assert_eq!(vm.native.entries, 2);
        // The ended boot is never entered or captured again.
        assert!(vm.run(0, 10, 1000, false, &[], Vec::new(), &[]).is_err());
        assert_eq!(vm.native.entries, 2);
        let directory = tempfile::tempdir().unwrap();
        assert!(vm.capture(&directory.path().join("capture")).is_err());
    }
}
#[test]
fn unknown_psci_call_returns_not_supported_and_wfi_stays_blocked() {
    let mut vm = machine();
    vm.native.core[0] = 0x8400_000a;
    vm.native
        .exits
        .extend([ready(), Exit::Call, Exit::Wait { event: false }]);
    assert_eq!(
        vm.run(0, 10, 1000, false, &[], Vec::new(), &[]).unwrap(),
        Stop::Blocked(None)
    );
    assert_eq!(vm.native.core[0], u64::MAX);
    assert!(!vm.ended);
}

/// One-component mutations of a stopped machine against each comparison
/// field. The execution chain records native interactions only; pending
/// output belongs to the pending-IO witness; the stopped state parts project
/// CPU, clock, interrupt controller and PL011 registers, devices and RAM with
/// the PV page; the disk is compared through its own digests, now and after a
/// power loss. The matrix states what each mutation must change and what it
/// must leave alone.
#[test]
fn each_component_mutation_changes_exactly_its_comparison_fields() {
    use super::super::block::Block;
    use seedbox_machine::machine::{combined_digest, disk::Store, hex};
    use sha2::{Digest, Sha256};
    let root = tempfile::tempdir().unwrap();
    let fresh = || {
        let mut image = vec![0; 64];
        image[16..24].copy_from_slice(&4096u64.to_le_bytes());
        image[56..60].copy_from_slice(b"ARM\x64");
        let mut store = Store::zeroed(16).unwrap();
        store.write(1, &[3; 512]).unwrap();
        store.flush();
        store.write(2, &[5; 512]).unwrap();
        // Small RAM keeps the per-field RAM digests cheap.
        let mut vm: Machine<Scripted> = Machine::boot_with_memory(
            &image,
            b"initrd",
            7,
            "",
            Some(store),
            Some([2, 0, 0, 0, 0, 1]),
            16 << 20,
        )
        .unwrap();
        let policy = super::super::super::policy::Named::new(
            "node",
            &seedbox_machine::definition::BackendPolicy::default(),
        )
        .unwrap()
        .setup(0);
        vm.configure_policy(Some(&policy)).unwrap();
        vm.state.now = 10;
        vm.uart(0, 4, true, b'r' as u64).unwrap();
        vm.record_native(b'w', 4, 0x0900_0000, 1);
        unsafe {
            vm.ram
                .modify(|ram| ram[0x2000..0x200a].copy_from_slice(b"guest data"))
        };
        vm
    };
    fn edit_disk(vm: &mut Machine<Scripted>, edit: impl FnOnce(&mut Store)) {
        let block = vm.block.as_ref().unwrap();
        let mut store = block.store().clone();
        edit(&mut store);
        vm.block = Some(Block::restore(
            block.transport().clone(),
            store,
            block.faults().clone(),
        ));
    }
    let mut taken = 0;
    let mut fields = |vm: &mut Machine<Scripted>| -> BTreeMap<String, String> {
        taken += 1;
        let evidence = vm
            .stopped_evidence(&root.path().join(taken.to_string()))
            .unwrap();
        let execution = vm.native_execution().unwrap();
        let store = vm.block.as_ref().unwrap().store();
        let mut fields: BTreeMap<String, String> = evidence.parts.iter().cloned().collect();
        fields.insert("state".into(), combined_digest(&evidence.parts));
        fields.insert("chain".into(), hex(&execution.chain));
        fields.insert("pending".into(), hex(&Sha256::digest(&execution.pending)));
        fields.insert("disk".into(), store.state_digest(false).unwrap());
        let (lost, _) = store.crash(None, 0).unwrap();
        fields.insert("disk_after_loss".into(), lost.state_digest(false).unwrap());
        fields
    };
    let original = fields(&mut fresh());
    assert_eq!(
        fields(&mut fresh()),
        original,
        "evidence is not reproducible"
    );
    type Mutation = fn(&mut Machine<Scripted>);
    let matrix: [(&str, Mutation, &[&str]); 9] = [
        (
            "console byte",
            |vm| {
                let seedbox_machine::pv::transport::GuestWrite::Console(write) =
                    &mut vm.state.writes[0]
                else {
                    panic!("console write");
                };
                write.bytes[0] ^= 1;
            },
            &["pending", "pending_writes", "state"],
        ),
        ("exit record", |vm| vm.state.witness[0] ^= 1, &["chain"]),
        (
            "timer delivery",
            |vm| {
                vm.set_deadline(Some(vm.state.now));
                vm.interrupts().unwrap();
            },
            &["clock", "devices", "state"],
        ),
        (
            "PL011 register",
            |vm| {
                vm.uart(0x38, 4, true, 0x20).unwrap();
            },
            &["devices", "state"],
        ),
        (
            "unflushed sector",
            |vm| edit_disk(vm, |s| s.write(2, &[6; 512]).unwrap()),
            &["disk"],
        ),
        (
            "durable sector",
            |vm| {
                edit_disk(vm, |s| {
                    s.write(1, &[4; 512]).unwrap();
                    s.flush();
                })
            },
            &["disk", "disk_after_loss"],
        ),
        (
            "guest RAM byte",
            |vm| unsafe { vm.ram.modify(|ram| ram[0x2000] = b'G') },
            &["ram", "ram_pages", "state"],
        ),
        (
            "exclusive epoch",
            |vm| vm.boundary().unwrap(),
            &["ram", "ram_pages", "state"],
        ),
        (
            "CPU register",
            |vm| vm.native.set_core(3, 7).unwrap(),
            &["cpu", "state"],
        ),
    ];
    for (name, mutate, expected) in matrix {
        let mut vm = fresh();
        mutate(&mut vm);
        let changed: Vec<String> = fields(&mut vm)
            .into_iter()
            .filter(|(field, value)| original[field] != *value)
            .map(|(field, _)| field)
            .collect();
        let mut expected = expected.to_vec();
        expected.sort_unstable();
        assert_eq!(changed, expected, "{name}");
    }
}

#[test]
fn only_raised_lines_are_lowered() {
    let mut vm = machine();
    vm.interrupts().unwrap();
    vm.lower(TIMER).unwrap();
    // Raised while masked: deferred, never reaches the native GIC.
    vm.irq(DISK, true).unwrap();
    assert!(vm.state.devices.deferred.contains(&DISK));
    vm.irq(DISK, false).unwrap();
    assert!(vm.state.devices.deferred.is_empty());
    assert!(vm.native.irqs.is_empty());
    vm.native.core[PSTATE as usize] &= !PSTATE_I;
    vm.irq(UART, true).unwrap();
    vm.irq(UART, false).unwrap();
    vm.irq(UART, false).unwrap();
    assert_eq!(vm.native.irqs, [(UART, true), (UART, false)]);
}

/// Write a byte to each of these RAM pages behind tracking's back, as a write
/// that escaped it would.
fn escape(vm: &Machine<Scripted>, pages: &[usize]) {
    for &page in pages {
        unsafe { *vm.ram.ptr().add(page * GRANULE + 1) ^= 0xa5 };
    }
}

#[test]
fn a_snapshot_that_finds_a_missed_write_loses_no_tracked_one() {
    let mut vm = machine();
    vm.snapshot(u64::MAX, true).unwrap().unwrap();
    vm.ram.set_word(300 * GRANULE, 1);
    escape(&vm, &[100, 200]);
    let error = vm.snapshot(u64::MAX, true).err().expect("a missed write");
    assert!(error.contains("missed a write to RAM page 100"), "{error}");
    // Nothing was written since: the next snapshot takes every change,
    // tracked or not, and verifies.
    vm.snapshot(u64::MAX, true).unwrap().unwrap();
}

#[test]
fn a_rewind_that_finds_a_missed_write_can_be_rewound_again() {
    let mut vm = machine();
    let version = vm.snapshot(u64::MAX, true).unwrap().unwrap().id;
    let saved = unsafe { vm.ram.bytes() }.to_vec();
    vm.ram.set_word(300 * GRANULE, 1);
    vm.rewind(version, false).unwrap();
    escape(&vm, &[100, 200]);
    let error = vm.rewind(version, true).expect_err("a missed write");
    assert!(error.contains("left RAM page 100 differing"), "{error}");
    // The failed rewind already made the version current; the next one must
    // still rewrite what differs from it.
    vm.rewind(version, false).unwrap();
    assert!(unsafe { vm.ram.bytes() } == &saved[..]);
}
fn networked() -> Machine<Scripted> {
    let mut image = vec![0; 64];
    image[16..24].copy_from_slice(&4096u64.to_le_bytes());
    image[56..60].copy_from_slice(b"ARM\x64");
    let mut vm = Machine::boot(&image, b"initrd", 7, "", None, Some([2, 0, 0, 0, 0, 1])).unwrap();
    vm.state.ready = true;
    vm
}
fn acknowledge() -> Exit {
    Exit::Mmio {
        address: EVENT_MMIO + 8,
        width: 8,
        write: true,
        value: 1,
    }
}
/// What a stopped machine shows, for comparing two schedules of it.
fn look(vm: &Machine<Scripted>) -> (String, [u64; 4], usize) {
    (
        serde_json::to_string(&vm.state).unwrap(),
        [
            vm.page.word(NOW),
            vm.page.word(LAST),
            vm.page.word(BOUND),
            vm.page.word(EXCLUSIVE_EPOCH),
        ],
        vm.native.entries,
    )
}
/// A timed run delivers each frame at its time and goes on across blocks
/// whose wake comes first, making exactly the runs the client would make
/// with one run per input: the stopped machine is the same.
#[test]
fn a_timed_run_makes_the_runs_one_run_per_input_would() {
    let frame = |tag: u8| {
        let mut frame = vec![0xff; 6];
        frame.extend([2, 0, 0, 0, 0, 2, 0x88, 0xb5, tag]);
        frame.resize(60, 0);
        frame
    };
    // Idle from the start with a timer at 30: frames at 15 and 50, the
    // timer taken between them. Then busy up to the first frame, which the
    // guest reaches by a yield at the bound, and the timer after it.
    for busy in [false, true] {
        let make = || {
            let mut vm = networked();
            vm.set_deadline(Some(30));
            if busy {
                vm.page.set_word(LAST, 15);
                vm.native
                    .exits
                    .extend([clock_yield(), idle(), acknowledge(), idle()]);
            } else {
                vm.native.exits.extend([idle(), acknowledge(), idle()]);
            }
            vm
        };
        // Busy, only the first frame is given.
        let frames: &[_] = if busy {
            &[(15, frame(1))]
        } else {
            &[(15, frame(1)), (50, frame(2))]
        };
        let (stop, delivered) = super::super::timed_tests::a_timed_run_matches_one_run_per_input(
            make, frames, 100, look,
        );
        assert_eq!((stop, delivered), (Stop::Blocked(None), frames.len()));
    }
}
/// A timed run that ends before a frame, here at the guest's power-off,
/// leaves it undelivered.
#[test]
fn a_timed_run_leaves_the_frames_it_does_not_reach() {
    // Idle with a timer at 15, which wakes it after the first frame; it
    // powers off there, before the second.
    let mut vm = networked();
    vm.set_deadline(Some(15));
    vm.native.core[0] = 0x8400_0008;
    vm.native.exits.extend([idle(), Exit::Call]);
    let frame = vec![0xff; 60];
    assert_eq!(
        vm.run_timed(
            0,
            100,
            1000,
            false,
            &[],
            Vec::new(),
            vec![(10, frame.clone()), (20, frame.clone())],
            &[]
        )
        .unwrap(),
        (Stop::PoweredOff, 1)
    );
    // Frames must lie inside the run, in order.
    super::super::timed_tests::a_timed_run_refuses_frames_outside_it(networked);
}
/// A live disk is digested in the worker exactly as the client digested its
/// exported overlays rebuilt over the base, for both torn-write settings, and
/// digesting leaves both layers as they were.
#[test]
fn live_disk_digests_like_its_exported_overlays_over_its_base() {
    use seedbox_machine::machine::disk::Store;
    let mut kernel = vec![0; 64];
    kernel[16..24].copy_from_slice(&4096u64.to_le_bytes());
    kernel[56..60].copy_from_slice(b"ARM\x64");
    let base =
        Store::from_image((0..16 * 512).map(|i| (i % 251) as u8).collect::<Vec<_>>()).unwrap();
    let mut store = base.clone();
    store.write(1, &[3; 512]).unwrap();
    store.flush();
    store.write(2, &[5; 512]).unwrap();
    store.write(1, &[7; 512]).unwrap();
    let vm: Machine<Scripted> =
        Machine::boot(&kernel, b"initrd", 7, "", Some(store), None).unwrap();
    let digests = [false, true].map(|torn| vm.disk_digest(torn).unwrap());
    assert_ne!(digests[0], digests[1]);
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("export");
    vm.export_disk(&path).unwrap();
    let exported = std::fs::read(&path).unwrap();
    let mut rebuilt = base.clone();
    rebuilt.replace_overlays(&exported).unwrap();
    for (torn, digest) in [false, true].into_iter().zip(&digests) {
        assert_eq!(&rebuilt.state_digest(torn).unwrap(), digest);
    }
    assert_eq!(
        vm.block.as_ref().unwrap().store().encode_overlays(),
        exported
    );
    assert_eq!(
        machine().disk_digest(false).unwrap_err(),
        "PV disk digest without a disk"
    );
}

/// Where the NIC's two split rings and its receive buffers sit in guest RAM.
const RINGS: [[usize; 3]; 2] = [
    [0x100_0000, 0x100_1000, 0x100_2000],
    [0x100_3000, 0x100_4000, 0x100_5000],
];
const BUFFERS: usize = 0x101_0000;
/// Where [`offer_frame`] puts each transmit descriptor's frame.
const TRANSMIT_BUFFERS: usize = 0x102_0000;
/// A networked guest that negotiated its NIC as Linux does and posted four
/// receive buffers, with interrupts unmasked: each frame delivered fills one
/// and sets the NIC's used-ring status.
fn receiving() -> Machine<Scripted> {
    negotiated(4)
}
/// [`receiving`], with a transmit queue of `transmit` descriptors.
fn negotiated(transmit: u16) -> Machine<Scripted> {
    use super::super::boot::RAM_BASE;
    use super::super::virtio::*;
    let mut vm = networked();
    vm.native.core[PSTATE as usize] &= !PSTATE_I;
    let net = vm.state.net.as_mut().unwrap();
    let mut registers = vec![(STATUS, 3), (DRIVER_FEATURES_SEL, 0)];
    registers.extend([
        (DRIVER_FEATURES, (1 << 3) | (1 << 5)),
        (DRIVER_FEATURES_SEL, 1),
    ]);
    registers.extend([(DRIVER_FEATURES, 1), (STATUS, 3 | STATUS_FEATURES_OK)]);
    for (queue, rings) in RINGS.iter().enumerate() {
        let size = if queue == 0 { 4 } else { transmit.into() };
        registers.extend([(QUEUE_SEL, queue as u32), (QUEUE_NUM, size)]);
        for (&ring, (low, high)) in rings.iter().zip([
            (QUEUE_DESC_LOW, QUEUE_DESC_HIGH),
            (QUEUE_AVAIL_LOW, QUEUE_AVAIL_HIGH),
            (QUEUE_USED_LOW, QUEUE_USED_HIGH),
        ]) {
            let address = RAM_BASE + ring as u64;
            registers.extend([(low, address as u32), (high, (address >> 32) as u32)]);
        }
        registers.push((QUEUE_READY, 1));
    }
    registers.push((STATUS, 3 | STATUS_FEATURES_OK | STATUS_DRIVER_OK));
    for (offset, value) in registers {
        unsafe { vm.ram.guest(|ram| net.write(ram, offset, 4, value, 0)) }.unwrap();
    }
    unsafe {
        vm.ram.modify(|ram| {
            let [descriptors, available, _] = RINGS[0];
            for index in 0..4u16 {
                let at = descriptors + 16 * index as usize;
                let buffer = RAM_BASE + (BUFFERS + 2048 * index as usize) as u64;
                ram[at..at + 8].copy_from_slice(&buffer.to_le_bytes());
                ram[at + 8..at + 12].copy_from_slice(&2048u32.to_le_bytes());
                ram[at + 12..at + 14].copy_from_slice(&DESCRIPTOR_WRITE.to_le_bytes());
                let slot = available + 4 + 2 * index as usize;
                ram[slot..slot + 2].copy_from_slice(&index.to_le_bytes());
            }
            ram[available + 2..available + 4].copy_from_slice(&4u16.to_le_bytes());
        })
    };
    vm.native.transmit = transmit;
    vm
}
/// Make one frame tagged `tag` available on a transmit queue of `size`
/// descriptors, as the guest driver does: one descriptor per frame, in slot
/// order, holding the virtio-net header and the frame.
fn offer_frame(ram: &Memory, size: u16, tag: u8) {
    use super::super::boot::RAM_BASE;
    unsafe {
        ram.modify(|ram| {
            let [descriptors, available, _] = RINGS[1];
            let index = u16::from_le_bytes([ram[available + 2], ram[available + 3]]);
            let slot = index % size;
            let buffer = TRANSMIT_BUFFERS + 128 * slot as usize;
            let mut packet = vec![0; 12];
            packet.extend(broadcast(tag));
            ram[buffer..buffer + packet.len()].copy_from_slice(&packet);
            let at = descriptors + 16 * slot as usize;
            ram[at..at + 8].copy_from_slice(&(RAM_BASE + buffer as u64).to_le_bytes());
            ram[at + 8..at + 12].copy_from_slice(&(packet.len() as u32).to_le_bytes());
            ram[at + 12..at + 16].fill(0);
            let entry = available + 4 + 2 * slot as usize;
            ram[entry..entry + 2].copy_from_slice(&slot.to_le_bytes());
            ram[available + 2..available + 4].copy_from_slice(&index.wrapping_add(1).to_le_bytes());
        })
    }
}
/// The guest's notify of the NIC's transmit queue.
fn transmit_notify() -> Exit {
    Exit::Mmio {
        address: super::super::NET_MMIO + super::super::virtio::QUEUE_NOTIFY,
        width: 4,
        write: true,
        value: 1,
    }
}
fn broadcast(tag: u8) -> Vec<u8> {
    let mut frame = vec![0xff; 6];
    frame.extend([2, 0, 0, 0, 0, 2, 0x88, 0xb5, tag]);
    frame.resize(60, 0);
    frame
}
/// The receive buffers the NIC has filled.
fn received(vm: &Machine<Scripted>) -> u16 {
    let used = RINGS[0][2];
    let ram = unsafe { vm.ram.bytes() };
    u16::from_le_bytes([ram[used + 2], ram[used + 3]])
}
fn nic_status(vm: &Machine<Scripted>) -> bool {
    vm.state.net.as_ref().unwrap().irq()
}
/// Any guest exit that is not about interrupts: a PL011 flag read.
fn uart_flags() -> Exit {
    Exit::Mmio {
        address: UART_MMIO + 0x18,
        width: 4,
        write: false,
        value: 0,
    }
}
const PULSE: [(u32, bool); 2] = [(NET, true), (NET, false)];

/// A virtio interrupt is one pulse of its edge-triggered line. The device's
/// status stays set while the guest has not run, even across the end of a
/// run, and the guest's next exit acknowledges it, where the guest's own
/// acknowledge write used to arrive.
#[test]
fn a_virtio_interrupt_is_a_pulse_acknowledged_at_the_guests_next_exit() {
    let mut vm = receiving();
    // A run that ends before the guest runs: the frame arrives at its end.
    assert_eq!(
        vm.run(5, 5, 1000, false, &[], vec![broadcast(1)], &[])
            .unwrap(),
        Stop::Horizon
    );
    assert_eq!(vm.native.irqs, PULSE);
    assert_eq!(received(&vm), 1);
    assert!(nic_status(&vm));
    assert!(vm.state.devices.pulsed.contains(&NET));
    assert!(!vm.state.devices.quiet());
    vm.native.exits.extend([uart_flags(), idle()]);
    assert_eq!(
        vm.run(5, 10, 1000, false, &[], Vec::new(), &[]).unwrap(),
        Stop::Blocked(None)
    );
    assert!(!nic_status(&vm));
    assert!(vm.state.devices.quiet());
    assert_eq!(vm.native.irqs, PULSE);
    assert_eq!(vm.native.entries, 2);
}

/// A frame that arrives after a pulse, before the guest has run, is covered
/// by that pulse's pending edge: the line is neither pulsed again nor
/// deferred for another interrupt. Acknowledging at the pulse would have
/// cleared the status and raised a second interrupt here, which the level
/// line never did.
#[test]
fn a_frame_before_the_guest_takes_a_pulse_raises_no_second_interrupt() {
    let mut vm = receiving();
    vm.run(5, 5, 1000, false, &[], vec![broadcast(1)], &[])
        .unwrap();
    vm.run(7, 7, 1000, false, &[], vec![broadcast(2)], &[])
        .unwrap();
    assert_eq!(received(&vm), 2);
    assert_eq!(vm.native.irqs, PULSE);
    assert!(!vm.state.devices.deferred());
    assert_eq!(vm.page.word(IRQ_DEFERRED), 0);
    vm.native.exits.extend([uart_flags(), idle()]);
    assert_eq!(
        vm.run(7, 10, 1000, false, &[], Vec::new(), &[]).unwrap(),
        Stop::Blocked(None)
    );
    assert_eq!(vm.native.irqs, PULSE);
    assert!(!nic_status(&vm));
    // After the acknowledging exit, the next frame is a new interrupt.
    vm.native.exits.extend([uart_flags(), idle()]);
    vm.run(12, 20, 1000, false, &[], vec![broadcast(3)], &[])
        .unwrap();
    assert_eq!(vm.native.irqs, [PULSE, PULSE].concat());
}

/// An idle guest with a pulse pending is entered to take it: the pending
/// edge counts as an interrupt the guest has not taken, as an asserted line
/// does, so the machine is not blocked with it.
#[test]
fn an_idle_guest_is_entered_to_take_a_pulse() {
    let mut vm = receiving();
    vm.state.idle = true;
    vm.native.exits.extend([uart_flags(), idle()]);
    assert_eq!(
        vm.run(5, 10, 1000, false, &[], vec![broadcast(1)], &[])
            .unwrap(),
        Stop::Blocked(None)
    );
    assert_eq!(vm.native.entries, 2);
    assert_eq!(vm.native.irqs, PULSE);
}

/// A virtio interrupt that arrives while the guest masks interrupts waits in
/// the deferred set, which the page publishes; the guest yields to take it
/// and is pulsed at that yield.
#[test]
fn a_masked_virtio_interrupt_is_deferred_and_pulsed_at_the_guests_yield() {
    let mut vm = receiving();
    vm.native.core[PSTATE as usize] |= PSTATE_I;
    vm.run(5, 5, 1000, false, &[], vec![broadcast(1)], &[])
        .unwrap();
    assert!(vm.native.irqs.is_empty());
    assert!(vm.state.devices.deferred.contains(&NET));
    assert_eq!(vm.page.word(IRQ_DEFERRED), 1);
    vm.native.core[PSTATE as usize] &= !PSTATE_I;
    vm.native
        .exits
        .extend([clock_yield(), uart_flags(), idle()]);
    assert_eq!(
        vm.run(5, 10, 1000, false, &[], Vec::new(), &[]).unwrap(),
        Stop::Blocked(None)
    );
    assert_eq!(vm.native.irqs, PULSE);
    assert!(!vm.state.devices.deferred());
    assert_eq!(vm.page.word(IRQ_DEFERRED), 0);
    assert!(!nic_status(&vm));
}

/// One source is admitted per rendezvous, whichever comes first: a pulse
/// waits for an asserted timer to be lowered, and a due timer waits for the
/// exit that takes a pulse.
#[test]
fn a_pulse_and_the_timer_are_admitted_one_per_rendezvous() {
    let timer = [(TIMER, true), (TIMER, false)];
    // The timer first: it is due when the frame arrives.
    let mut vm = receiving();
    vm.set_deadline(Some(5));
    vm.native
        .exits
        .extend([acknowledge(), uart_flags(), idle()]);
    assert_eq!(
        vm.run(5, 10, 1000, false, &[], vec![broadcast(1)], &[])
            .unwrap(),
        Stop::Blocked(None)
    );
    assert_eq!(vm.native.irqs, [timer, PULSE].concat());
    // The pulse first: the timer falls due before the guest has taken it.
    let mut vm = receiving();
    vm.run(3, 3, 1000, false, &[], vec![broadcast(1)], &[])
        .unwrap();
    vm.set_deadline(Some(5));
    vm.native
        .exits
        .extend([uart_flags(), acknowledge(), idle()]);
    assert_eq!(
        vm.run(5, 10, 1000, false, &[], Vec::new(), &[]).unwrap(),
        Stop::Blocked(None)
    );
    assert_eq!(vm.native.irqs, [PULSE, timer].concat());
}

/// A snapshot taken between a pulse and the guest's next exit keeps the
/// pulse: its closed record carries the pulsed line, and the machine rewound
/// to it goes on exactly as the one that was never stopped there.
#[test]
fn a_snapshot_between_a_pulse_and_the_next_exit_keeps_the_pulse() {
    use seedbox_machine::snapshot::{DecodeLimits, Reader, Record, Writer};
    let mut vm = receiving();
    vm.run(5, 5, 1000, false, &[], vec![broadcast(1)], &[])
        .unwrap();
    let mut bytes = Vec::new();
    vm.state
        .devices
        .encode(&mut Writer::new(&mut bytes))
        .unwrap();
    let limits = DecodeLimits {
        encoded_bytes: 1 << 20,
        allocation_bytes: 1 << 20,
        collection_items: 1000,
        total_items: 1000,
        string_bytes: 1000,
        blob_bytes: 10000,
    };
    let mut input = &bytes[..];
    let mut r = Reader::new(&mut input, bytes.len() as u64, 0, &limits).unwrap();
    let decoded = Devices::decode(&mut r).unwrap();
    assert_eq!(decoded.pulsed, [NET].into());
    assert_eq!(
        serde_json::to_value(&decoded).unwrap(),
        serde_json::to_value(&vm.state.devices).unwrap()
    );
    let version = vm.snapshot(u64::MAX, true).unwrap().unwrap().id;
    let go_on = |vm: &mut Machine<Scripted>| {
        let irqs = vm.native.irqs.len();
        vm.native.exits.extend([uart_flags(), idle()]);
        let stop = vm
            .run(7, 10, 1000, false, &[], vec![broadcast(2)], &[])
            .unwrap();
        (
            stop,
            vm.native.irqs[irqs..].to_vec(),
            received(vm),
            look(vm).0,
        )
    };
    let straight = go_on(&mut vm);
    assert!(straight.1.is_empty());
    vm.rewind(version, true).unwrap();
    assert!(nic_status(&vm));
    assert_eq!(go_on(&mut vm), straight);
}

/// A guest that has negotiated a transmit queue of 128 descriptors and will
/// run `program`, with transmit interrupts on or suppressed and a transmit
/// log of `log` entries (zero: it traps every notify).
fn transmitting(program: &[Step], interrupts: bool, log: u64) -> Machine<Scripted> {
    use super::super::virtio::AVAILABLE_NO_INTERRUPT;
    let mut vm = negotiated(128);
    if !interrupts {
        let flags = RINGS[1][1];
        unsafe {
            vm.ram.modify(|ram| {
                ram[flags..flags + 2].copy_from_slice(&AVAILABLE_NO_INTERRUPT.to_le_bytes())
            })
        };
    }
    vm.page.set_word(TRANSMIT_LOG_CAPACITY, log);
    vm.native.program = program.iter().cloned().collect();
    vm
}
/// The frames a machine has transmitted, as (time, tag), and the transmit
/// chains in its used ring.
fn transmitted(vm: &Machine<Scripted>) -> (Vec<(u64, u8)>, u16) {
    use seedbox_machine::pv::transport::GuestWrite;
    let frames = vm
        .state
        .writes
        .iter()
        .filter_map(|write| match write {
            GuestWrite::Frame(frame) => Some((frame.time, frame.bytes[14])),
            _ => None,
        })
        .collect();
    let used = RINGS[1][2];
    let ram = unsafe { vm.ram.bytes() };
    (frames, u16::from_le_bytes([ram[used + 2], ram[used + 3]]))
}
/// What a stopped machine shows, entries left out: a run that ends at a
/// bound yield enters the guest once more, and a logged notify once less.
fn shown(vm: &Machine<Scripted>) -> (String, [u64; 4], Vec<(u32, bool)>) {
    let (state, page, _) = look(vm);
    (state, page, vm.native.irqs.clone())
}
/// Run from time 0 to `end`, with the run ending at each of `stops` first.
/// Returns the last run's stop.
fn run_stopping(vm: &mut Machine<Scripted>, stops: &[u64], end: u64) -> Stop {
    let mut now = 0;
    for &stop in stops.iter().chain([&end]) {
        let result = vm
            .run(now, stop, 1000, false, &[], Vec::new(), &[])
            .unwrap();
        if result != Stop::Horizon || stop == end {
            return result;
        }
        now = stop;
    }
    unreachable!()
}
fn flag_read() -> Step {
    Step::Exit(Exit::Mmio {
        address: UART_MMIO + 0x18,
        width: 4,
        write: false,
        value: 0,
    })
}
fn go_idle() -> Step {
    Step::Exit(idle())
}
/// The guest sends between clock reads and other exits; its timer, due at
/// 13, interrupts it at a send.
fn sends() -> Vec<Step> {
    use Step::*;
    vec![
        Clock(3),
        Send(1),
        Clock(5),
        Send(2),
        Send(3),
        Clock(9),
        flag_read(),
        Clock(12),
        Send(4),
        Clock(13),
        Send(5),
        Exit(acknowledge()),
        Clock(15),
        Send(6),
        Interrupts(true),
        Clock(17),
        Send(7),
        Interrupts(false),
        Send(8),
        Clock(19),
        go_idle(),
    ]
}
/// The guest sends 70 frames between two clock reads, with no other exit.
fn burst() -> Vec<Step> {
    let mut program = vec![Step::Clock(2)];
    program.extend((1..=70).map(Step::Send));
    program.extend([Step::Clock(4), flag_read(), Step::Clock(6), go_idle()]);
    program
}

/// C3 for transmission, with the guest's transmit log. Wherever runs end,
/// before, at or after any exit, clock read or send, and whether the guest
/// logs its notifies, its log fills up, or it traps every one, the frames
/// carry the same times, their chains reach the used ring at the same exits
/// with the same interrupts, and the stopped machine (state, witness, page,
/// interrupt lines) is the one that ran straight through.
#[test]
fn transmission_is_the_same_wherever_runs_end_and_whatever_the_guest_logs() {
    for (program, end, deadline) in [(sends(), 22, Some(13)), (burst(), 8, None)] {
        for interrupts in [false, true] {
            let make = |log| {
                let mut vm = transmitting(&program, interrupts, log);
                vm.set_deadline(deadline);
                vm
            };
            let mut straight = make(64);
            assert_eq!(run_stopping(&mut straight, &[], end), Stop::Blocked(None));
            let expected = shown(&straight);
            let mut entries = Vec::new();
            for log in [64, 2, 0] {
                let mut schedules: Vec<Vec<u64>> = (0..end).map(|stop| vec![stop]).collect();
                schedules.push((1..end).collect());
                for stops in schedules {
                    let mut vm = make(log);
                    assert_eq!(
                        run_stopping(&mut vm, &stops, end),
                        Stop::Blocked(None),
                        "log {log} stops {stops:?}"
                    );
                    assert_eq!(shown(&vm), expected, "log {log} stops {stops:?}");
                    assert_eq!(vm.page.word(TRANSMIT_LOG_COUNT), 0);
                    if stops.is_empty() || stops == [0] {
                        entries.push(vm.native.entries);
                    }
                }
            }
            // The log saves exits while transmit interrupts are off.
            if !interrupts {
                assert!(entries[0] < entries[2], "{entries:?}");
            }
        }
    }
}

/// With transmit interrupts suppressed, a logged notify's frames are read at
/// the guest's next exit, a bound yield included, and its chains complete at
/// the next semantic exit. A notify made with interrupts on completes every
/// chain before it and interrupts the guest there; one that would leave 64
/// chains outstanding completes them all.
#[test]
fn logged_transmissions_are_read_at_the_next_exit_and_complete_at_a_semantic_one() {
    let mut vm = transmitting(&sends(), false, 64);
    vm.set_deadline(Some(13));
    // Ends at the bound yield of the read at 9, before the flag read.
    assert_eq!(run_stopping(&mut vm, &[], 8), Stop::Horizon);
    assert_eq!(transmitted(&vm), (vec![(3, 1), (5, 2), (5, 3)], 0));
    assert_eq!(vm.native.entries, 1);
    assert_eq!(vm.state.net.as_ref().unwrap().unfinished().len(), 3);
    // The flag read completes them, raising nothing.
    vm.native.program.truncate(2);
    vm.native.program.push_back(go_idle());
    vm.run(8, 22, 1000, false, &[], Vec::new(), &[]).unwrap();
    assert_eq!(transmitted(&vm).1, 3);
    assert!(vm.native.irqs.is_empty());

    // Interrupts on at the seventh send: it completes the sixth and itself.
    let mut vm = transmitting(&sends(), false, 64);
    vm.set_deadline(Some(13));
    run_stopping(&mut vm, &[], 16);
    let (frames, used) = transmitted(&vm);
    assert_eq!((frames.len(), used), (6, 5));
    let irqs = vm.native.irqs.len();
    vm.run(16, 18, 1000, false, &[], Vec::new(), &[]).unwrap();
    assert_eq!(
        transmitted(&vm),
        (
            (1..=8)
                .zip([3, 5, 5, 12, 13, 15, 17, 17])
                .map(|(tag, time)| (time, tag))
                .collect(),
            7
        )
    );
    assert_eq!(vm.native.irqs[irqs..], PULSE);

    // The 64th of a burst traps and completes all 64.
    let mut vm = transmitting(&burst(), false, 64);
    run_stopping(&mut vm, &[], 3);
    let (frames, used) = transmitted(&vm);
    assert_eq!((frames.len(), used), (70, 64));
    assert_eq!(vm.native.entries, 2, "one trap, then the bound yield");
}

/// A capture between a logged notify's read and its completion keeps the
/// chains read, and the machine rewound to it goes on as the one that was
/// never stopped there. The log itself is always empty at a capture.
#[test]
fn a_snapshot_with_logged_transmissions_unfinished_keeps_them() {
    let mut vm = transmitting(&sends(), false, 64);
    vm.set_deadline(Some(13));
    assert_eq!(run_stopping(&mut vm, &[], 8), Stop::Horizon);
    assert_eq!(vm.state.net.as_ref().unwrap().unfinished().len(), 3);
    let version = vm.snapshot(u64::MAX, true).unwrap().unwrap().id;
    let program = vm.native.program.clone();
    let go_on = |vm: &mut Machine<Scripted>| {
        // A rewind resets the scripted registers, which captures leave out.
        vm.native.core[PSTATE as usize] &= !PSTATE_I;
        vm.native.program = program.clone();
        vm.native.irqs.clear();
        let stop = vm.run(8, 22, 1000, false, &[], Vec::new(), &[]).unwrap();
        (stop, shown(vm), transmitted(vm))
    };
    let straight = go_on(&mut vm);
    assert_eq!(straight.2 .1, 8);
    vm.rewind(version, true).unwrap();
    assert_eq!(vm.state.net.as_ref().unwrap().unfinished().len(), 3);
    assert_eq!(go_on(&mut vm), straight);

    vm.page.set_word(TRANSMIT_LOG_COUNT, 1);
    assert_eq!(
        vm.snapshot(u64::MAX, true).err().unwrap(),
        "PV capture with unread logged transmit notifies"
    );
}

/// The worker checks what it can of each logged notify: in order, before
/// the bound, with no interrupt waiting, fewer than 64 chains outstanding,
/// within the available ring and the log's capacity.
#[test]
fn a_log_entry_the_guest_had_to_trap_is_refused() {
    const TRAP: &str = "PV guest logged a transmit notify it had to trap";
    /// The error, the entries as (clock, available index), the count, and
    /// whether an interrupt waits.
    type Case = (&'static str, &'static [(u64, u64)], u64, bool);
    let cases: [Case; 6] = [
        (TRAP, &[(5, 1), (4, 2)], 2, false),
        (TRAP, &[(10, 1)], 1, false),
        (TRAP, &[(5, 1)], 1, true),
        (TRAP, &[(5, 64)], 1, false),
        (
            "virtio net TX index beyond the available ring",
            &[(5, 3)],
            1,
            false,
        ),
        ("PV transmit log overflow", &[], 65, false),
    ];
    for (error, entries, count, waiting) in cases {
        // One frame available, and a flag read at the guest's clock, 5.
        let mut vm = transmitting(&[], false, 64);
        offer_frame(&vm.ram, 128, 9);
        vm.page.set_word(LAST, 5);
        for (slot, &(last, avail)) in entries.iter().enumerate() {
            let at = TRANSMIT_LOG_ENTRIES + slot * TRANSMIT_LOG_ENTRY;
            vm.page.set_word(at, last);
            vm.page.set_word(at + 8, avail);
        }
        vm.page.set_word(TRANSMIT_LOG_COUNT, count);
        if waiting {
            vm.state.devices.deferred.insert(NET);
        }
        vm.native.exits.push_back(flag_read_exit());
        assert_eq!(
            vm.run(0, 10, 1000, false, &[], Vec::new(), &[])
                .unwrap_err(),
            error
        );
    }
}
fn flag_read_exit() -> Exit {
    match flag_read() {
        Step::Exit(exit) => exit,
        _ => unreachable!(),
    }
}

/// The guest's trapped timer arm.
fn arm(deadline: u64) -> Exit {
    Exit::Mmio {
        address: EVENT_MMIO,
        width: 8,
        write: true,
        value: deadline,
    }
}
/// A guest that will run `program`, arming its timer in the page or not.
fn arming(program: &[Step], page: bool) -> Machine<Scripted> {
    let mut vm = machine();
    vm.state.ready = true;
    vm.page.set_word(TIMER_ENABLE, page.into());
    vm.native.program = program.iter().cloned().collect();
    vm
}
/// The guest arms its timer between clock reads, in the page where it may:
/// it takes it, re-arms it in the handler, re-arms it earlier and then later
/// (the later one stands), arms once with interrupts unmasked (a trap), and
/// arms once while the tick it masked waits (a trap that drops the tick).
fn arms() -> Vec<Step> {
    use Step::*;
    vec![
        Mask(true),
        Charge(2),
        Arm(10),
        Mask(false),
        Charge(4),
        // Yields at 10: the timer is pulsed. Its handler re-arms it.
        Charge(12),
        Mask(true),
        Charge(13),
        Arm(20),
        Mask(false),
        Charge(15),
        flag_read(),
        Mask(true),
        Arm(17),
        Arm(24),
        Mask(false),
        // Passes 17 and 20; yields at 24.
        Charge(18),
        Charge(21),
        Charge(26),
        Mask(true),
        Charge(27),
        Arm(29),
        Mask(false),
        Arm(32),
        // Passes 29; yields at 32.
        Charge(30),
        Charge(33),
        // Masked across 36: the tick waits, and the arm at 40 drops it.
        Mask(true),
        Charge(34),
        Arm(36),
        Charge(37),
        Arm(40),
        Charge(38),
        Mask(false),
        Charge(39),
        go_idle(),
    ]
}

/// C3 for the timer, with the guest's page arm. Wherever runs end, before,
/// at or after any arm, clock read or exit, the stopped machine (state,
/// witness, page, interrupt lines) is the one that ran straight through. A
/// guest that arms in the page takes its timer at the same times as one that
/// traps every arm, with fewer exits.
#[test]
fn timer_arms_are_the_same_wherever_runs_end_and_whether_the_guest_arms_in_the_page() {
    let end = 45;
    let mut seen = Vec::new();
    for page in [true, false] {
        let mut straight = arming(&arms(), page);
        assert_eq!(
            run_stopping(&mut straight, &[], end),
            Stop::Blocked(Some(40))
        );
        let expected = shown(&straight);
        let mut schedules: Vec<Vec<u64>> = (0..end).map(|stop| vec![stop]).collect();
        schedules.push((1..end).collect());
        for stops in schedules {
            let mut vm = arming(&arms(), page);
            assert_eq!(
                run_stopping(&mut vm, &stops, end),
                Stop::Blocked(Some(40)),
                "page {page} stops {stops:?}"
            );
            assert_eq!(shown(&vm), expected, "page {page} stops {stops:?}");
        }
        let state = &straight.state;
        seen.push((
            (state.now, state.deadline, state.timer),
            serde_json::to_string(&state.devices).unwrap(),
            straight.native.irqs.clone(),
            straight.page.word(LAST),
            straight.native.entries,
        ));
    }
    // Three timer pulses, at 10, 24 and 32; the tick at 36 is dropped.
    assert_eq!(seen[0].2, [(TIMER, true), (TIMER, false)].repeat(3));
    assert_eq!(seen[0].0, seen[1].0);
    assert_eq!(seen[0].1, seen[1].1);
    assert_eq!(seen[0].2, seen[1].2);
    assert_eq!(seen[0].3, seen[1].3);
    assert!(seen[0].4 < seen[1].4, "{seen:?}");
}

/// A page arm is the machine's deadline from the guest's next exit, which
/// publishes it in the bound. A later page arm replaces an earlier deadline
/// the worker holds. The timer is pulsed when due, the page word cleared,
/// and the pulse acknowledged at the guest's next exit.
#[test]
fn a_page_arm_is_taken_at_the_next_exit_and_fires_as_a_pulse() {
    use Step::*;
    let program = [
        Mask(true),
        Charge(2),
        Arm(10),
        flag_read(),
        Arm(15),
        Charge(6),
        Mask(false),
        Charge(12),
        Charge(16),
        flag_read(),
        go_idle(),
    ];
    let mut vm = arming(&program, true);
    // The flag read takes the arm at 10; the bound yield at 5 the one at 15.
    assert_eq!(run_stopping(&mut vm, &[], 5), Stop::Horizon);
    assert_eq!(vm.native.entries, 2);
    assert_eq!(vm.state.deadline, Some(15));
    assert_eq!(vm.page.word(TIMER_DEADLINE), 15);
    assert_eq!(vm.page.word(BOUND), 15);
    // The read at 12 passes 10; the one at 16 yields at 15 for the timer.
    assert_eq!(
        vm.run(5, 30, 1000, false, &[], Vec::new(), &[]).unwrap(),
        Stop::Blocked(None)
    );
    assert_eq!(vm.native.irqs, [(TIMER, true), (TIMER, false)]);
    assert_eq!(vm.state.now, 16);
    assert_eq!(vm.state.deadline, None);
    assert_eq!(vm.page.word(TIMER_DEADLINE), 0);
    assert!(!vm.state.timer);
    assert!(vm.state.devices.pulsed.is_empty());
}

/// A page arm the guest could not have made is refused at its next exit: a
/// cleared word, a deadline not after the machine's time, or any arm while
/// the host has not enabled it.
#[test]
fn a_page_arm_the_guest_had_to_trap_is_refused() {
    for (deadline, enable) in [(0, 1), (5, 1), (20, 0)] {
        let mut vm = arming(&[Step::Exit(uart_flags()), Step::Charge(6)], true);
        vm.set_deadline(Some(30));
        vm.run(0, 5, 1000, false, &[], Vec::new(), &[]).unwrap();
        vm.page.set_word(TIMER_DEADLINE, deadline);
        vm.page.set_word(TIMER_ENABLE, enable);
        vm.native.exits.push_back(uart_flags());
        assert_eq!(
            vm.run(5, 10, 1000, false, &[], Vec::new(), &[]),
            Err("PV guest armed its timer in the page where it had to trap".into()),
            "{deadline} {enable}"
        );
    }
}

/// A capture holds the deadline the guest armed in the page, read at its
/// last exit: one the guest stored since is refused, and a machine rewound
/// to a capture with a page-armed deadline goes on as the one never stopped.
#[test]
fn a_snapshot_holds_a_page_armed_deadline() {
    use Step::*;
    let program = [
        Mask(true),
        Charge(2),
        Arm(10),
        flag_read(),
        Mask(false),
        Charge(12),
        go_idle(),
    ];
    let mut vm = arming(&program, true);
    vm.run(0, 3, 1000, false, &[], Vec::new(), &[]).unwrap();
    assert_eq!(vm.state.deadline, Some(10));
    let version = vm.snapshot(u64::MAX, true).unwrap().unwrap().id;
    let go_on = |vm: &mut Machine<Scripted>| {
        vm.native.program = program[4..].iter().cloned().collect();
        let stop = vm.run(3, 20, 1000, false, &[], Vec::new(), &[]).unwrap();
        (stop, look(vm).0, vm.native.irqs.clone())
    };
    let straight = go_on(&mut vm);
    assert_eq!(straight.0, Stop::Blocked(None));
    vm.native.irqs.clear();
    vm.rewind(version, true).unwrap();
    assert_eq!(go_on(&mut vm), straight);
    vm.page.set_word(TIMER_DEADLINE, 18);
    assert_eq!(
        vm.snapshot(u64::MAX, true).err(),
        Some("PV capture with an unread timer deadline".into())
    );
}

/// A timer policy that draws for every arm keeps every arm trapped: it
/// clears the page arm's enable.
#[test]
fn a_timer_policy_keeps_every_arm_trapped() {
    let mut vm = machine();
    assert_eq!(vm.page.word(TIMER_ENABLE), 1);
    let jitter = seedbox_machine::definition::BackendPolicy {
        timer_jitter_ns: 17,
        ..Default::default()
    };
    let policy = super::super::super::policy::Named::new("node", &jitter)
        .unwrap()
        .setup(0);
    vm.configure_policy(Some(&policy)).unwrap();
    assert_eq!(vm.page.word(TIMER_ENABLE), 0);
    let mut vm = arming(&[Step::Mask(true), Step::Arm(10), go_idle()], false);
    vm.state.policy = Some(super::super::super::policy::Runtime::new(&policy).unwrap());
    vm.run(0, 5, 1000, false, &[], Vec::new(), &[]).unwrap();
    let deadline = vm.state.deadline.unwrap();
    assert!((10..=27).contains(&deadline), "{deadline}");
    assert_eq!(vm.page.word(TIMER_DEADLINE), deadline);
}

/// A newc entry whose data starts at `data` bytes into `out` (the name padded
/// with NULs up to there), or right after a plain name when `data` is `None`.
fn newc_entry(
    out: &mut Vec<u8>,
    magic: &[u8; 6],
    mode: u32,
    name: &str,
    data: Option<usize>,
    size: usize,
) {
    let plain = out.len() + 110 + name.len() + 1;
    let field = data.map_or(name.len() + 1, |data| data - out.len() - 110);
    assert!(field > name.len() && data.is_none_or(|data| data >= plain));
    out.extend_from_slice(magic);
    for value in [
        1,
        mode,
        0,
        0,
        1,
        0,
        size as u32,
        0,
        0,
        0,
        0,
        field as u32,
        0,
    ] {
        out.extend_from_slice(format!("{value:08x}").as_bytes());
    }
    out.extend_from_slice(name.as_bytes());
    out.resize(out.len() + field - name.len(), 0);
    out.resize(out.len().next_multiple_of(4), 0);
    out.extend((0..size).map(|i| i as u8 | 1));
    out.resize(out.len().next_multiple_of(4), 0);
}
#[test]
fn the_pages_the_kernel_takes_are_aligned_regular_files_whole_pages() {
    let mut archive = vec![];
    newc_entry(&mut archive, b"070701", 0o40755, "dir", None, 0);
    // Aligned at 4096: three whole pages and a tail; only the pages are taken.
    newc_entry(
        &mut archive,
        b"070701",
        0o100644,
        "big",
        Some(4096),
        3 * 4096 + 10,
    );
    // Unaligned file, and an aligned symlink: neither is taken.
    newc_entry(&mut archive, b"070701", 0o100644, "small", None, 5000);
    let at = archive.len().next_multiple_of(4096) + 4096;
    newc_entry(&mut archive, b"070701", 0o120777, "link", Some(at), 4096);
    // NULs between archives are skipped.
    archive.resize(archive.len() + 64, 0);
    let at = archive.len().next_multiple_of(4096) + 4096;
    newc_entry(
        &mut archive,
        b"070701",
        0o100755,
        "next",
        Some(at),
        2 * 4096,
    );
    let next = at / 4096;
    // A checksummed archive ends the scan: its aligned file stays untaken.
    let at = archive.len().next_multiple_of(4096) + 4096;
    newc_entry(&mut archive, b"070702", 0o100644, "summed", Some(at), 4096);
    let taken = taken_pages(&archive);
    assert_eq!(taken.len(), archive.len().div_ceil(4096));
    let expected: Vec<usize> = [1, 2, 3, next, next + 1].into();
    let found: Vec<usize> = (0..taken.len()).filter(|&page| taken[page]).collect();
    assert_eq!(found, expected);
    // Anything that is not an archive takes nothing.
    assert!(!taken_pages(&vec![7; 3 * 4096]).contains(&true));
    assert!(!taken_pages(&archive[..200]).contains(&true));
}
#[test]
fn segments_map_at_their_places_and_read_as_their_concatenation() {
    let mut image = vec![0; 64];
    image[16..24].copy_from_slice(&4096u64.to_le_bytes());
    image[56..60].copy_from_slice(b"ARM\x64");
    // Whole host pages holding an aligned file; a segment of partial pages
    // holding another; and a third, which so starts off a host page.
    let mut first = vec![];
    newc_entry(
        &mut first,
        b"070701",
        0o100644,
        "big",
        Some(4096),
        3 * 4096 + 10,
    );
    first.resize(first.len().next_multiple_of(GRANULE), 0);
    let mut second = vec![];
    newc_entry(
        &mut second,
        b"070701",
        0o100644,
        "next",
        Some(4096),
        2 * 4096,
    );
    second.resize(second.len() + 100, 0);
    let third: Vec<u8> = (0..5000).map(|i| i as u8 | 1).collect();
    let directory = tempfile::tempdir().unwrap();
    let parts = [first.as_slice(), &second, &third];
    let mut paths = vec![];
    for (index, bytes) in parts.iter().enumerate() {
        let path = directory.path().join(format!("segment-{index}"));
        std::fs::write(&path, bytes).unwrap();
        paths.push(path);
    }
    let files: Vec<_> = paths
        .iter()
        .zip(parts)
        .map(|(path, bytes)| {
            (
                path.as_path(),
                std::fs::File::open(path).unwrap(),
                bytes.len(),
            )
        })
        .collect();
    let layout = boot::RamLayout::native(128 << 20).unwrap();
    let mut ram = Memory::ram(layout.clone()).unwrap();
    // SAFETY: nothing writes the files while the mapping lives.
    let (images, written) = ram.recording(|ram| unsafe { map_images(ram, &image, &files) });
    let images = images.unwrap();
    let composed = parts.concat();
    assert_eq!(images.initrd_length, composed.len());
    let offset = layout
        .offset(images.initrd_address, composed.len())
        .unwrap();
    assert_eq!(offset % GRANULE, 0);
    // SAFETY: no other borrow of RAM.
    assert_eq!(
        &unsafe { ram.bytes() }[offset..offset + composed.len()],
        &composed[..]
    );
    // Every page the initrd lies on counts as loaded, mapped or copied, so a
    // restore writes a capture's zero units there.
    for page in offset / GRANULE..(offset + composed.len()).div_ceil(GRANULE) {
        assert!(written.contains(&(page as u32)), "page {page}");
    }
    // A write to RAM stays in RAM.
    ram.write(offset + first.len(), b"guest").unwrap();
    assert_eq!(std::fs::read(&paths[1]).unwrap(), second);
}
