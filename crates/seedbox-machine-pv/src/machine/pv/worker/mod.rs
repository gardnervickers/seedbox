//! Private stopped native machine. The calling Driver alone advances shared
//! time. Device service and timer delivery happen at deterministic guest exits.
//!
//! This module owns the architecture-neutral PV time page, event registers,
//! lifecycle console, the optional block and network devices and snapshot files. The private `arch` module supplies
//! boot, interrupt controller, platform devices and the native backend.
#[cfg(target_arch = "aarch64")]
mod aarch64;
#[cfg(target_arch = "aarch64")]
use aarch64 as arch;
#[cfg(target_arch = "x86_64")]
mod x86_64;
#[cfg(target_arch = "x86_64")]
use x86_64 as arch;
mod block;
mod console;
mod evidence;
mod image;
mod memory;
mod net;
pub(super) mod snapshot;
#[cfg(target_os = "macos")]
mod stall;
mod versions;
mod virtio;
mod witness;
use super::{
    boot,
    protocol::{self, BootDisk, Request, Response, Stop},
};
use arch::{Architecture, Backend, Devices, Exit, Native};
use memory::Memory;
use seedbox_machine::machine::disk::Store;
use serde::{Deserialize, Serialize};
use std::{
    fs::File,
    io::{Read, Seek, SeekFrom, Write},
    path::Path,
    rc::Rc,
};
#[cfg(test)]
mod disk_tests;
#[cfg(test)]
mod resource_tests;
#[cfg(test)]
mod timed_tests;

type Result<T> = std::result::Result<T, String>;
// Seedbox PV v4 shared-page ABI (v4: an ARM deadline write also deasserts the timer). Guest advances LAST while executing; a stopped
// forward adoption aligns it to canonical time without consuming pending work.
// Guest may also advance the exclusive epoch on exception return; all other
// publication words are host-owned. x86 word 56 is a pending PIC transaction;
// words 64/72/80 publish virtio status (low u32) and guest ACKs (high u32).
const ABI: u64 = 4;
const PAGE_BYTES: usize = 16384;
const NOW: usize = 0;
const LAST: usize = 8;
const BOUND: usize = 16;
const VERSION: usize = 24;
const IRQ_DEFERRED: usize = 32;
// Word 40 is the ARM exclusive-reservation epoch (see aarch64.rs).
const SYSCALL_COST: usize = 48;
// The preempt fault's rate (parts per million) and seed, which the guest
// kernel's syscall hook reads; zero is off. See docs/faults.md.
const PREEMPT_PPM: usize = 88;
const PREEMPT_SEED: usize = 96;
// The machine's own next wake (timer deadline or disk completion), or MAX. The
// bound is the earlier of it and the run's end; the ARM guest's EL0 clock fast
// path yields past only the run's end and leaves a read past the wake to the
// syscall.
const WAKE: usize = 104;
// The ARM guest's clockevent (guest/kernel/arm64/seedbox.c). Word 112 is its
// deadline, zero for none. While word 120 is set (host-owned) the guest arms
// with interrupts masked and none waiting without a trap: it stores the
// deadline here and makes it its own limit, the earlier of it and words 1232
// and 1240, the bound and the wake without the timer, which the worker
// publishes beside BOUND and WAKE. The worker reads the deadline at the
// guest's next exit (`adopt_deadline`), writes it at a trapped arm and clears
// it when it fires. Word 120 is zero on x86, which traps every arm, and while
// a timer policy draws for every arm.
const TIMER_DEADLINE: usize = 112;
const TIMER_ENABLE: usize = 120;
const HOST_BOUND: usize = 1232;
const HOST_WAKE: usize = 1240;
/// Whether the guest may arm its timer without a trap: the ARM guest.
const TIMER_WORD: bool = cfg!(target_arch = "aarch64");
// Bytes 128..192 hold the name of a breakpoint write; the event register at
// BREAK_EVENT carries its length (guest/kernel/*/seedbox.c).
const BREAK_NAME: usize = 128;
const BREAK_EVENT: u64 = 48;
// The ARM guest's transmit notify log (guest/kernel/arm64/seedbox.c): word 192
// is its capacity in entries (host-owned; zero, as on x86, means no log), word
// 200 the guest's count, and from byte 208 each entry is the guest's clock
// (LAST) and the TX available index of one notify that it logged instead of
// trapping. The worker empties it at every guest exit (`read_transmit_log`).
const TRANSMIT_LOG_CAPACITY: usize = 192;
const TRANSMIT_LOG_COUNT: usize = 200;
const TRANSMIT_LOG_ENTRIES: usize = 208;
const TRANSMIT_LOG_ENTRY: usize = 16;
/// Whether the guest logs transmit notifies: the ARM guest does, and every
/// NIC transmit notify there completes its chains later
/// ([`net::Net::transmit_later`]). The x86 guest traps each, and completes
/// its chains at it.
const TRANSMIT_LOG: bool = cfg!(target_arch = "aarch64");
/// Entries in the transmit log: at most [`net::UNFINISHED_LIMIT`] chains are
/// outstanding at a logged notify, so it fills only with notifies that make
/// no new chain available.
const TRANSMIT_LOG_ENTRIES_MAX: u64 = net::UNFINISHED_LIMIT as u64;
const EVENT_MMIO: u64 = 0x0a01_0000;
const EVENT_END: u64 = EVENT_MMIO + PAGE_BYTES as u64 - 1;
const LIFECYCLE_MMIO: u64 = 0x0b01_0000;
const LIFECYCLE_END: u64 = LIFECYCLE_MMIO + PAGE_BYTES as u64 - 1;
/// The block device window, mapped only when the boot has a disk; the guest
/// learns of it only then, so diskless boots are unchanged.
const DISK_MMIO: u64 = 0x0b02_0000;
const DISK_END: u64 = DISK_MMIO + PAGE_BYTES as u64 - 1;
/// The NIC window, mapped and announced only when the boot has a NIC.
const NET_MMIO: u64 = 0x0b03_0000;
const NET_END: u64 = NET_MMIO + 0xfff;
#[derive(Clone, Default, Serialize, Deserialize)]
struct State {
    /// Persistable native interaction chain, not serialized hasher internals.
    witness: [u8; 32],
    witness_boot: u64,
    witness_origin: [u8; 32],
    now: u64,
    deadline: Option<u64>,
    timer: bool,
    ready: bool,
    shutdown: bool,
    idle: bool,
    devices: Devices,
    console: console::Console,
    /// The boot's NIC, including its backlog and untaken transmissions.
    net: Option<net::Net>,
    writes: Vec<seedbox_machine::pv::transport::GuestWrite>,
    #[serde(default)]
    policy: Option<super::policy::Runtime>,
    /// The installed preempt fault: its identity and the boot it draws for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    preempt: Option<(u64, u64)>,
}
/// Snapshot header. With a disk, the file ends with the store's encoded
/// overlays after RAM; its base stays with the boot inputs.
#[derive(Clone, Serialize, Deserialize)]
struct Capture {
    memory_bytes: u64,
    layout_version: u32,
    page_bytes: u64,
    segments: Vec<(u64, u64)>,
    state: State,
    architecture: Architecture,
    block: Option<block::Transport>,
    /// The disk's faults and holds, with the disk.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    disk_faults: Option<seedbox_machine::machine::disk::fault::DiskFaults>,
}
/// Result of one architecture-specific exit handled at a stopped rendezvous.
#[derive(Default)]
struct Effect {
    response: Option<u64>,
    idle: bool,
    /// A guest terminal request: [`Stop::PoweredOff`] or [`Stop::Reset`].
    terminal: Option<Stop>,
    /// A write of a declared breakpoint name: [`Stop::Break`].
    hit: Option<String>,
    /// A disk notify that reached a hold: [`Stop::Held`].
    held: Option<seedbox_machine::machine::disk::fault::Hold>,
}
/// Strictly observational PV translator basic-block PC collector.
/// Lives outside [`State`], snapshots, evidence, and witness chains.
#[derive(Default)]
pub(super) struct CoverageCollector {
    modules: std::collections::BTreeMap<u64, seedbox_machine::machine::CoverageModule>,
    blocks: std::collections::BTreeMap<(u64, u64), (u32, u16)>,
}

impl CoverageCollector {
    #[cfg(any(test, target_arch = "aarch64"))]
    pub(super) fn record_module(&mut self, hash: u64, flags: u32, name: String) {
        self.modules
            .entry(hash)
            .or_insert_with(|| seedbox_machine::machine::CoverageModule {
                hash,
                name,
                exec_file: flags & 1 != 0,
                vdso: flags & 2 != 0,
                boot_file: flags & 4 != 0,
            });
    }

    #[cfg(any(test, target_arch = "aarch64"))]
    pub(super) fn record_block(
        &mut self,
        module_hash: u64,
        file_offset: u64,
        flags: u32,
        count: u16,
    ) {
        self.blocks
            .entry((module_hash, file_offset))
            .or_insert((flags, count));
    }

    pub(super) fn clear_blocks(&mut self) {
        self.blocks.clear();
    }

    pub(super) fn take(&mut self) -> seedbox_machine::machine::BlockCoverage {
        let taken = std::mem::take(&mut self.blocks);
        let mut needed = std::collections::BTreeSet::new();
        let mut blocks = Vec::with_capacity(taken.len());
        for ((module_hash, file_offset), (flags, count)) in taken {
            needed.insert(module_hash);
            blocks.push(seedbox_machine::machine::CoverageBlock {
                module_hash,
                file_offset,
                flags,
                count,
            });
        }
        let mut modules = Vec::with_capacity(needed.len());
        for hash in needed {
            if let Some(m) = self.modules.get(&hash) {
                modules.push(m.clone());
            } else if hash == 1 {
                modules.push(seedbox_machine::machine::CoverageModule {
                    hash,
                    name: "[vdso]".into(),
                    exec_file: false,
                    vdso: true,
                    boot_file: false,
                });
            } else if hash == 2 {
                modules.push(seedbox_machine::machine::CoverageModule {
                    hash,
                    name: "[anon]".into(),
                    exec_file: false,
                    vdso: false,
                    boot_file: false,
                });
            }
        }
        seedbox_machine::machine::BlockCoverage { modules, blocks }
    }
}

fn write_coverage_file(path: &Path, cov: &seedbox_machine::machine::BlockCoverage) -> Result<()> {
    let mut buf = Vec::with_capacity(8 + cov.blocks.len() * 22);
    buf.extend_from_slice(&(cov.modules.len() as u32).to_le_bytes());
    for m in &cov.modules {
        let flags = u8::from(m.exec_file) | (u8::from(m.vdso) << 1) | (u8::from(m.boot_file) << 2);
        buf.extend_from_slice(&m.hash.to_le_bytes());
        buf.push(flags);
        let name = m.name.as_bytes();
        buf.extend_from_slice(&(name.len() as u32).to_le_bytes());
        buf.extend_from_slice(name);
    }
    buf.extend_from_slice(&(cov.blocks.len() as u32).to_le_bytes());
    for b in &cov.blocks {
        buf.extend_from_slice(&b.module_hash.to_le_bytes());
        buf.extend_from_slice(&b.file_offset.to_le_bytes());
        buf.extend_from_slice(&b.flags.to_le_bytes());
        buf.extend_from_slice(&b.count.to_le_bytes());
    }
    let mut file = File::options()
        .write(true)
        .create_new(true)
        .open(path)
        .map_err(|e| format!("PV coverage open {}: {e}", path.display()))?;
    file.write_all(&buf)
        .map_err(|e| format!("PV coverage write {}: {e}", path.display()))
}

struct Machine<B: Backend = Native> {
    native: B,
    /// Where the loaded boot starts: a rewind resets the vCPU to it before
    /// restoring a version, as a restore into a new machine does.
    entry: arch::Entry,
    ram: Rc<Memory>,
    page: Rc<Memory>,
    state: State,
    /// The boot's block device; the worker owns its store until the client
    /// exports it at boot end.
    block: Option<block::Block>,
    output: Vec<u8>,
    /// The guest ended this boot; it must never be entered again.
    ended: bool,
    /// The client released the machine from a hold: the next run continues
    /// a held disk request before anything else, even with no budget.
    resume: bool,
    /// Whether the guest's clock still moves. Only HVF's vCPU is interrupted
    /// to look.
    #[cfg(target_os = "macos")]
    stall: stall::Stall,
    /// The retained snapshots of this machine.
    versions: versions::Versions,
    /// The page the guest reads the NIC's registers from, if the backend
    /// maps one (`Machine::map_views`).
    #[cfg(target_arch = "aarch64")]
    net_view: Option<Rc<Memory>>,
    /// The same for the disk's registers.
    #[cfg(target_arch = "aarch64")]
    disk_view: Option<Rc<Memory>>,
    /// Strictly observational PV translator PC coverage; never part of state or snapshots.
    coverage: CoverageCollector,
}
impl<B: Backend> Machine<B> {
    #[cfg(test)]
    fn boot(
        kernel: &[u8],
        initrd: &[u8],
        seed: u64,
        command_line: &str,
        disk: Option<Store>,
        network: Option<[u8; 6]>,
    ) -> Result<Self> {
        Self::boot_with_memory(
            kernel,
            initrd,
            seed,
            command_line,
            disk,
            network,
            boot::RAM_BYTES as u64,
        )
    }
    #[cfg(test)]
    fn boot_with_memory(
        kernel: &[u8],
        initrd: &[u8],
        seed: u64,
        command_line: &str,
        disk: Option<Store>,
        network: Option<[u8; 6]>,
        memory_bytes: u64,
    ) -> Result<Self> {
        Self::boot_loaded(
            Loaded::new(kernel.to_vec(), initrd, memory_bytes)?,
            seed,
            command_line,
            disk,
            network,
        )
        .map(|(machine, _)| machine)
    }
    /// Boot the images `loaded` placed in RAM with this seed, command line
    /// and devices: write what depends on them and create the VM. Returns
    /// also the RAM pages the load and this boot wrote.
    ///
    /// A restore relies on those pages being every RAM byte the boot wrote:
    /// `image::restore` zeroes a capture's zero units only there and leaves
    /// the rest of RAM untouched, so it must still be zero. Recording covers
    /// the Load ([`Loaded`]: `arch::load_images` or `arch::map_images`) and
    /// `arch::load_boot` here, which write RAM through `Memory::write`, map a
    /// file with `Memory::map_file` or touch it with `Memory::privatize`, all
    /// of which record their pages; a raw `ptr()` write there would escape
    /// it. `B::create` and `arch::reset` run after recording ends and must
    /// not write RAM at all. A RAM write that escapes would leave boot bytes
    /// where the capture had zero, and the restored machine would silently
    /// differ from its source.
    fn boot_loaded(
        loaded: Loaded,
        seed: u64,
        command_line: &str,
        disk: Option<Store>,
        network: Option<[u8; 6]>,
    ) -> Result<(Self, Vec<u32>)> {
        boot::arguments(command_line)?;
        let Loaded {
            kernel,
            mut ram,
            images,
            written: mut wrote,
            ..
        } = loaded;
        let page = Rc::new(Memory::new(PAGE_BYTES)?);
        let (entry, booted) = ram.recording(|ram| {
            arch::load_boot(
                ram,
                &kernel,
                &images,
                seed,
                command_line,
                disk.is_some(),
                network.is_some(),
            )
        });
        let entry = entry?;
        wrote.extend(booted);
        wrote.sort_unstable();
        wrote.dedup();
        page.set_word(BOUND, u64::MAX);
        page.set_word(WAKE, u64::MAX);
        if TIMER_WORD {
            page.set_word(HOST_BOUND, u64::MAX);
            page.set_word(HOST_WAKE, u64::MAX);
            page.set_word(TIMER_ENABLE, 1);
        }
        page.set_word(VERSION, ABI);
        page.set_word(SYSCALL_COST, 1000);
        if TRANSMIT_LOG {
            page.set_word(TRANSMIT_LOG_CAPACITY, TRANSMIT_LOG_ENTRIES_MAX);
        }
        let ram = Rc::new(ram);
        let mut native = B::create(ram.clone(), page.clone())?;
        arch::reset(&mut native, &entry)?;
        #[allow(unused_mut)]
        let mut machine = Self {
            native,
            entry,
            ram,
            page,
            state: State {
                witness: seedbox_machine::machine::execution_evidence::chain::initial(),
                witness_origin: seedbox_machine::machine::execution_evidence::chain::initial(),
                net: network.map(net::Net::new),
                ..State::default()
            },
            block: disk.map(|store| block::Block::new(store, Default::default())),
            output: Vec::new(),
            ended: false,
            resume: false,
            #[cfg(target_os = "macos")]
            stall: stall::Stall::new(),
            versions: versions::Versions::new(),
            #[cfg(target_arch = "aarch64")]
            net_view: None,
            #[cfg(target_arch = "aarch64")]
            disk_view: None,
            coverage: CoverageCollector::default(),
        };
        #[cfg(target_arch = "aarch64")]
        machine.map_views()?;
        Ok((machine, wrote))
    }
    /// When the machine next has work of its own: its timer, or a pending
    /// disk completion. The guest stops there and an idle guest wakes there.
    fn wake(&self) -> Option<u64> {
        let disk = self.disk_wake();
        match (self.state.deadline, disk) {
            (Some(timer), Some(disk)) => Some(timer.min(disk)),
            (timer, disk) => timer.or(disk),
        }
    }
    /// The machine's next disk completion: its wake without the timer.
    fn disk_wake(&self) -> Option<u64> {
        self.block.as_ref().and_then(block::Block::next_due)
    }
    /// Publish the bound (the earlier of the wake and `upto`) and the wake,
    /// each also without the timer for a guest that arms it in the page.
    fn publish_bound(&self, upto: u64) {
        self.page
            .set_word(BOUND, self.wake().map_or(upto, |d| d.min(upto)));
        self.page.set_word(WAKE, self.wake().unwrap_or(u64::MAX));
        if TIMER_WORD {
            self.page
                .set_word(HOST_BOUND, self.disk_wake().map_or(upto, |d| d.min(upto)));
            self.page
                .set_word(HOST_WAKE, self.disk_wake().unwrap_or(u64::MAX));
        }
    }
    fn publish(&self, upto: u64) {
        #[cfg(target_arch = "x86_64")]
        self.publish_virtio_irq();
        self.page.set_word(NOW, self.state.now);
        self.publish_bound(upto);
        self.page.set_word(VERSION, ABI);
        self.page
            .set_word(IRQ_DEFERRED, self.state.devices.deferred() as u64);
    }
    fn adopt(&mut self, now: u64) -> Result<()> {
        if now < self.state.now || now == u64::MAX {
            return Err("PV time adoption backwards or infinite".into());
        }
        if now > self.state.now {
            // Advancing idle/paused time must not pay for the first pending
            // progress read. Its next successful read starts after this point.
            self.page.set_word(LAST, self.page.word(LAST).max(now));
        }
        self.state.now = now;
        self.complete_disk()?;
        self.interrupts()?;
        Ok(())
    }
    /// Complete disk requests due by now, recording each as an immediate
    /// completion records it.
    fn complete_disk(&mut self) -> Result<()> {
        let now = self.state.now;
        let Some(block) = self
            .block
            .as_mut()
            .filter(|block| block.next_due().is_some_and(|due| due <= now))
        else {
            return Ok(());
        };
        let h = &mut self.state.witness;
        unsafe {
            self.ram.guest(|ram| {
                block.complete_due(ram, now, &mut |kind, status, sector| {
                    *h = seedbox_machine::machine::execution_evidence::chain::record(
                        h,
                        b'd',
                        0,
                        now,
                        sector,
                        kind as u64 | ((status as u64) << 32),
                    );
                })
            })
        }
    }
    /// Continue a held disk request at the current time, recording its
    /// completions as a notify does; the next hold it reaches, if any.
    fn resume_disk(&mut self) -> Result<Option<seedbox_machine::machine::disk::fault::Hold>> {
        let now = self.state.now;
        if !self.block.as_ref().is_some_and(block::Block::held) {
            return Ok(None);
        }
        self.boundary()?;
        let block = self.block.as_mut().expect("held block");
        let h = &mut self.state.witness;
        let reached = unsafe {
            self.ram.guest(|ram| {
                block.resume(ram, now, &mut |kind, status, sector| {
                    *h = seedbox_machine::machine::execution_evidence::chain::record(
                        h,
                        b'd',
                        0,
                        now,
                        sector,
                        kind as u64 | ((status as u64) << 32),
                    );
                })
            })
        }?;
        if let Some(hold) = reached {
            self.record_native(b'h', 0, now, hold.nth);
        }
        self.interrupts()?;
        Ok(reached)
    }
    /// Publish the preempt fault's words for this boot, or clear them.
    fn publish_preempt(&self, preempt: Option<(u64, u32)>) {
        let (ppm, seed) = match preempt {
            Some((seed, ppm)) => (u64::from(ppm), preempt_seed(seed, self.state.witness_boot)),
            None => (0, 0),
        };
        self.page.set_word(PREEMPT_PPM, ppm);
        self.page.set_word(PREEMPT_SEED, seed);
    }
    /// Apply a device fault change at a stopped rendezvous.
    fn change_faults(&mut self, change: protocol::FaultChange) -> Result<protocol::FaultReport> {
        use protocol::FaultChange;
        use seedbox_machine::pv::DeviceFault;
        // An ended boot still reports its counts as the client retires it.
        if self.ended && !matches!(change, FaultChange::Report) {
            return Err("PV fault change after the guest ended its boot".into());
        }
        let mut healed = None;
        match change {
            FaultChange::Install(protocol::InstalledFault {
                id,
                seed,
                fault: DeviceFault::Preempt { ppm },
            }) => {
                if self.state.preempt.is_some() {
                    return Err("PV preempt fault already installed".into());
                }
                self.state.preempt = Some((id, seed));
                self.publish_preempt(Some((seed, ppm)));
            }
            FaultChange::Install(installed) => {
                if let Some(block) = &mut self.block {
                    block
                        .faults_mut()
                        .install(installed.id, installed.seed, installed.fault)?;
                }
            }
            FaultChange::Heal(id) if self.state.preempt.is_some_and(|(p, _)| p == id) => {
                self.state.preempt = None;
                self.publish_preempt(None);
                healed = Some(Default::default());
            }
            FaultChange::Heal(id) => {
                healed = Some(
                    self.block
                        .as_mut()
                        .and_then(|block| block.faults_mut().heal(id))
                        .unwrap_or_default(),
                );
            }
            FaultChange::Hold(hold) => {
                if let Some(block) = &mut self.block {
                    block.faults_mut().hold(hold)?;
                }
            }
            FaultChange::Report => {}
        }
        Ok(self.fault_report(healed))
    }
    fn fault_report(
        &self,
        healed: Option<seedbox_machine::pv::FaultCounts>,
    ) -> protocol::FaultReport {
        let faults = self.block.as_ref().map(block::Block::faults);
        protocol::FaultReport {
            counts: faults
                .map(|f| f.installed().iter().map(|i| (i.id, i.counts)).collect())
                .unwrap_or_default(),
            holds: faults.map(|f| f.holds().to_vec()).unwrap_or_default(),
            healed,
        }
    }
    /// Install a fresh boot's faults: disk faults on this boot's streams,
    /// the preempt words and the holds still counting.
    fn configure_faults(&mut self, faults: &protocol::BootFaults) -> Result<()> {
        use seedbox_machine::pv::DeviceFault;
        if let Some(block) = &mut self.block {
            *block.faults_mut() =
                seedbox_machine::machine::disk::fault::DiskFaults::new(faults.boot);
        }
        for installed in &faults.installed {
            match installed.fault {
                DeviceFault::Preempt { ppm } => {
                    if self
                        .state
                        .preempt
                        .replace((installed.id, installed.seed))
                        .is_some()
                    {
                        return Err("PV boot with two preempt faults".into());
                    }
                    self.publish_preempt(Some((installed.seed, ppm)));
                }
                fault => {
                    if let Some(block) = &mut self.block {
                        block
                            .faults_mut()
                            .install(installed.id, installed.seed, fault)?;
                    }
                }
            }
        }
        for hold in &faults.holds {
            if let Some(block) = &mut self.block {
                block.faults_mut().hold(*hold)?;
            }
        }
        Ok(())
    }
    fn collect_lifecycle(&mut self) {
        self.state.writes.extend(
            self.state
                .console
                .output
                .drain()
                .into_iter()
                .map(seedbox_machine::pv::transport::GuestWrite::Lifecycle),
        );
    }
    /// Move NIC transmissions, already stamped, into the ordered write stream.
    fn collect_network(&mut self) {
        if let Some(net) = &mut self.state.net {
            self.state
                .writes
                .extend(net.take_transmitted().into_iter().map(|frame| {
                    seedbox_machine::pv::transport::GuestWrite::Frame(
                        seedbox_machine::pv::transport::LifecycleWrite {
                            time: frame.time,
                            bytes: frame.bytes,
                        },
                    )
                }));
        }
    }
    /// Admit host frames to the NIC in order at the current stopped time.
    /// Each is consumed; delivery, backlog or drop is the NIC's decision.
    fn receive_frames(&mut self, frames: Vec<Vec<u8>>) -> Result<()> {
        if frames.is_empty() {
            return Ok(());
        }
        if self.state.net.is_none() {
            return Err("PV frames for a boot without a NIC".into());
        }
        self.boundary()?;
        let net = self.state.net.as_mut().expect("checked NIC");
        for frame in frames {
            unsafe { self.ram.guest(|ram| net.receive(ram, frame)) }?;
        }
        self.interrupts()
    }
    /// Record one guest console byte at the current stopped time.
    fn console_byte(&mut self, byte: u8) {
        self.output.push(byte);
        self.state
            .writes
            .push(seedbox_machine::pv::transport::GuestWrite::Console(
                seedbox_machine::pv::transport::LifecycleWrite {
                    time: self.state.now,
                    bytes: vec![byte],
                },
            ));
    }
    fn quiet(&self) -> bool {
        !self.state.timer && self.state.devices.quiet()
    }
    /// Run the guest from `now` until `upto` at most. However the run ends,
    /// the stopped machine keeps no trace of `upto` (C3): its page publishes
    /// its own next wake as the bound, and the next run publishes its own.
    #[allow(clippy::too_many_arguments)]
    fn run(
        &mut self,
        now: u64,
        upto: u64,
        syscall_cost_ns: u64,
        shutdown: bool,
        input: &[u8],
        frames: Vec<Vec<u8>>,
        breaks: &[String],
    ) -> Result<Stop> {
        let stop = self.run_until(now, upto, syscall_cost_ns, shutdown, input, frames, breaks)?;
        self.publish_bound(u64::MAX);
        Ok(stop)
    }
    /// [`Machine::run`] with a timed inbox: each of `timed`, a frame and its
    /// time, ascending, after `now` and before `upto`, is delivered at its
    /// time. The run goes on across every stop at which the client would at
    /// once start the next run of the same machine inside this one, and
    /// makes that run here with the same arguments: at a frame's time, with
    /// the frames due then, and from a block, at its wake or the next
    /// frame's time, whichever comes first. So the guest sees exactly the
    /// runs it would see with one run per input (C3). Returns the stop and
    /// how many timed frames were delivered; any not reached stay with the
    /// client.
    #[allow(clippy::too_many_arguments)]
    fn run_timed(
        &mut self,
        now: u64,
        upto: u64,
        syscall_cost_ns: u64,
        shutdown: bool,
        input: &[u8],
        frames: Vec<Vec<u8>>,
        timed: Vec<(u64, Vec<u8>)>,
        breaks: &[String],
    ) -> Result<(Stop, usize)> {
        if timed.first().is_some_and(|&(first, _)| first <= now)
            || timed.last().is_some_and(|&(last, _)| last >= upto)
            || timed.windows(2).any(|pair| pair[0].0 > pair[1].0)
        {
            return Err("PV timed frames outside their run".into());
        }
        let total = timed.len();
        let mut timed = timed.into_iter().peekable();
        let mut start = now;
        let mut frames = frames;
        let mut first = true;
        loop {
            let next = timed.peek().map(|&(at, _)| at);
            let stop = self.run(
                start,
                next.unwrap_or(upto),
                syscall_cost_ns,
                shutdown && first,
                if first { input } else { &[] },
                std::mem::take(&mut frames),
                breaks,
            )?;
            first = false;
            let resume = match stop {
                // It reached the next frame's time.
                Stop::Horizon => next.filter(|&at| at == self.state.now),
                // An expired wake goes back to the client, which refuses
                // it as it would after any run.
                Stop::Blocked(Some(wake)) if wake <= self.state.now => None,
                // Idle: the client would run it again from its wake, or
                // from the next frame, which wakes it.
                Stop::Blocked(wake) => {
                    let wake = wake.filter(|&wake| wake < upto);
                    match (wake, next) {
                        (Some(wake), Some(at)) => Some(wake.min(at)),
                        (wake, at) => wake.or(at),
                    }
                }
                _ => None,
            };
            let Some(at) = resume else {
                return Ok((stop, total - timed.len()));
            };
            while let Some((_, bytes)) = timed.next_if(|&(due, _)| due == at) {
                frames.push(bytes);
            }
            start = at;
        }
    }
    /// Whether `exit` is the guest's clock yield: it read a time past the
    /// published bound, or yielded to take a deferred interrupt.
    fn is_yield(exit: &Exit) -> bool {
        match *exit {
            Exit::Mmio {
                address,
                write: true,
                ..
            } => address == EVENT_MMIO + 24,
            #[cfg(target_arch = "x86_64")]
            Exit::Port {
                port, write: true, ..
            } => port == arch::YIELD_PORT,
            _ => false,
        }
    }
    /// Whether `exit` is the guest's notify of the NIC's transmit queue.
    fn is_transmit_notify(&self, exit: &Exit) -> bool {
        matches!(*exit, Exit::Mmio { address, width: 4, write: true, value: 1 }
            if self.state.net.is_some() && address == NET_MMIO + virtio::QUEUE_NOTIFY)
    }
    /// Whether `exit` is a transmit notify that nothing interrupts or stops
    /// there, which the ARM guest logs instead of trapping
    /// (`read_transmit_log`): the guest suppresses TX interrupts, no
    /// interrupt waits for it, its clock is before its own wake, and it
    /// leaves fewer than [`net::UNFINISHED_LIMIT`] chains outstanding. The
    /// guest traps such a notify only when its log is full, `Some(false)`, or
    /// at the run's end, `Some(true)`: then it stopped where its clock
    /// reached `upto`, as a bound yield, and the next run's inputs land there.
    fn quiet_transmit_notify(&self, exit: &Exit, upto: u64) -> Option<bool> {
        if !TRANSMIT_LOG || !self.is_transmit_notify(exit) {
            return None;
        }
        let net = self.state.net.as_ref()?;
        // The guest is stopped; RAM is only read here.
        let ram = unsafe { self.ram.bytes() };
        let last = self.page.word(LAST);
        let quiet = net.transmit_quiet(ram)
            && net.transmit_outstanding(ram, None) < net::UNFINISHED_LIMIT
            && !self.state.devices.deferred()
            && self.wake().is_none_or(|wake| last < wake)
            && last <= upto;
        quiet.then_some(last == upto)
    }
    /// Read the transmit notifies the ARM guest logged since its last exit,
    /// in order, as their trapped notifies would have been read: each frame
    /// stamped with the guest's clock at its notify, and no chain completed.
    /// Empties the log. The guest logs only a notify that nothing interrupts
    /// or stops there (`quiet_transmit_notify`); what of that the worker can
    /// still see is checked.
    fn read_transmit_log(&mut self) -> Result<()> {
        let count = self.page.word(TRANSMIT_LOG_COUNT);
        if count == 0 {
            return Ok(());
        }
        if count > self.page.word(TRANSMIT_LOG_CAPACITY) {
            return Err("PV transmit log overflow".into());
        }
        let net = self
            .state
            .net
            .as_mut()
            .ok_or("PV transmit log without a NIC")?;
        // The guest is stopped; RAM is only read here.
        let ram = unsafe { self.ram.bytes() };
        let bound = self.page.word(BOUND);
        let mut previous = self.state.now;
        for entry in 0..count as usize {
            let at = TRANSMIT_LOG_ENTRIES + entry * TRANSMIT_LOG_ENTRY;
            let last = self.page.word(at);
            let until = u16::try_from(self.page.word(at + 8))
                .map_err(|_| "PV transmit log available index")?;
            if last < previous
                || last >= bound
                || self.state.devices.deferred()
                || net.transmit_outstanding(ram, Some(until)) >= net::UNFINISHED_LIMIT
            {
                return Err("PV guest logged a transmit notify it had to trap".into());
            }
            net.read_transmitted(ram, Some(until), last)?;
            previous = last;
        }
        if previous > self.page.word(LAST) {
            return Err("PV guest logged a transmit notify past its clock".into());
        }
        self.page.set_word(TRANSMIT_LOG_COUNT, 0);
        self.collect_network();
        Ok(())
    }
    /// Complete the NIC's transmit chains read and not yet completed.
    fn finish_transmitted(&mut self) -> Result<()> {
        match &mut self.state.net {
            Some(net) => unsafe { self.ram.guest(|ram| net.finish_transmitted(ram)) },
            None => Ok(()),
        }
    }
    /// Whether a yield is a bound yield: the guest stopped only for this
    /// run's bound, which is before its own next wake, and takes no deferred
    /// interrupt there. Whether it happens depends on where the host ends the
    /// run, so it leaves no trace (C3): no reservation epoch, no witness
    /// record. The guest continues from it, in the next run, as if it had not
    /// stopped.
    fn bound_yield(&mut self, upto: u64) -> Result<bool> {
        Ok(self.wake().is_none_or(|wake| upto < wake) && !self.takes_deferred()?)
    }
    /// Arm the timer as a trapped arm would, word and all.
    #[cfg(all(test, target_arch = "aarch64"))]
    fn set_deadline(&mut self, deadline: Option<u64>) {
        self.state.deadline = deadline;
        if TIMER_WORD {
            self.page.set_word(TIMER_DEADLINE, deadline.unwrap_or(0));
        }
    }
    /// Take the deadline the ARM guest armed in the page since its last exit
    /// (`TIMER_DEADLINE`), as if its arm had trapped there. It arms in the
    /// page only past its clock, with interrupts masked and none waiting, so
    /// a trap there would deliver nothing: a tick it replaces was pulsed and
    /// is acknowledged at this exit. Its own limit already stopped it at the
    /// deadline, or at the run's end or a disk completion before it, as the
    /// trapped arm's bound would have. Before anything else at every guest
    /// exit.
    fn adopt_deadline(&mut self) -> Result<()> {
        if !TIMER_WORD {
            return Ok(());
        }
        let word = self.page.word(TIMER_DEADLINE);
        if word == self.state.deadline.unwrap_or(0) {
            return Ok(());
        }
        if word == 0 || word <= self.state.now || self.page.word(TIMER_ENABLE) == 0 {
            return Err("PV guest armed its timer in the page where it had to trap".into());
        }
        self.state.deadline = Some(word);
        Ok(())
    }
    #[allow(clippy::too_many_arguments)]
    fn run_until(
        &mut self,
        now: u64,
        upto: u64,
        syscall_cost_ns: u64,
        shutdown: bool,
        input: &[u8],
        frames: Vec<Vec<u8>>,
        breaks: &[String],
    ) -> Result<Stop> {
        if now > upto || upto == u64::MAX || syscall_cost_ns == 0 {
            return Err("PV invalid run interval".into());
        }
        if self.ended {
            return Err("PV run after the guest ended its boot".into());
        }
        // Guest syscall progress samples this word once into its remaining
        // charge. Existing partial work keeps its old price in captured CPU/RAM.
        // Republish even after restore and on zero-budget adoption; the caller,
        // not the snapshot's cached publication, owns future execution pricing.
        let cost = match &self.state.policy {
            Some(p) => p.charge(syscall_cost_ns)?,
            None => syscall_cost_ns,
        };
        self.page.set_word(SYSCALL_COST, cost);
        // A run that delivers nothing and starts where the last one stopped
        // continues the guest as if that stop had not happened (C3): it
        // consumes nothing and adopts nothing before the guest runs again.
        let continuing = now == self.state.now
            && input.is_empty()
            && frames.is_empty()
            && !(shutdown && !self.state.shutdown)
            && !self.resume;
        if !continuing {
            // Apply old guest ACKs before time/input can raise a new interrupt.
            self.consume_irq_update()?;
            self.adopt(now)?;
        }
        if !input.is_empty() {
            self.boundary()?;
            self.state.console.input(input);
            unsafe {
                self.ram
                    .guest(|ram| self.state.console.process(ram, self.state.now))
            }?;
            self.interrupts()?;
        }
        self.receive_frames(frames)?;
        self.collect_lifecycle();
        if shutdown && !self.state.shutdown {
            self.state.shutdown = true;
            self.boundary()?;
            self.state.console.shutdown();
            unsafe {
                self.ram
                    .guest(|ram| self.state.console.process(ram, self.state.now))
            }?;
            self.interrupts()?;
        }
        self.collect_lifecycle();
        // A released disk request continues now, after this run's inputs
        // and even in a zero-budget run, so a machine is never left released
        // but still held. It may reach the next hold before the guest runs.
        if std::mem::take(&mut self.resume) {
            if let Some(hold) = self.resume_disk()? {
                return Ok(Stop::Held(hold));
            }
        }
        if upto > self.state.now && self.block.as_ref().is_some_and(block::Block::held) {
            return Err("PV run with a held disk request".into());
        }
        self.publish(upto);
        if self.state.idle && self.quiet() {
            return Ok(Stop::Blocked(self.wake()));
        }
        if self.state.now == upto {
            return Ok(Stop::Horizon);
        }
        self.state.idle = false;
        self.prepare()?;
        #[cfg(target_os = "macos")]
        self.stall.begin();
        loop {
            let exit = self.native.enter()?;
            // Host preemption/cancellation is invisible to simulated state.
            if matches!(exit, Exit::Interrupted) {
                #[cfg(target_os = "macos")]
                self.check_stall()?;
                continue;
            }
            // Backend maintenance exits are not guest rendezvous either.
            if self.maintenance(&exit)? {
                continue;
            }
            // The guest stopped of its own accord, outside its log's append
            // and its timer's arm.
            self.adopt_deadline()?;
            if TRANSMIT_LOG {
                self.read_transmit_log()?;
            }
            // A transmit notify the guest would have logged, but for a full
            // log, is read as a logged one and leaves no trace.
            let quiet_notify = self.quiet_transmit_notify(&exit, upto);
            if quiet_notify == Some(false) {
                let now = self.state.now.max(self.page.word(LAST));
                let net = self.state.net.as_mut().expect("NIC window mapped");
                net.read_transmitted(unsafe { self.ram.bytes() }, None, now)?;
                self.collect_network();
                self.native.complete(None)?;
                continue;
            }
            // The guest took the virtio interrupts pulsed before it ran; this
            // exit stands where their handler's acknowledge write stood.
            #[cfg(target_arch = "aarch64")]
            self.acknowledge_pulsed();
            // Only a real semantic guest rendezvous invalidates reservations.
            // Maintenance exits above, host interruptions and a yield only
            // for this run's bound do not, nor does a quiet transmit notify
            // at it.
            let yielded = Self::is_yield(&exit);
            let bound = yielded && self.bound_yield(upto)? || quiet_notify == Some(true);
            // Transmit chains read at quiet notifies, logged or not, complete
            // at the next semantic exit that is not a transmit notify: what
            // the guest sees of them first there, with whatever interrupt
            // they raise. A transmit notify completes them itself if its
            // completion would interrupt the guest or too many are
            // outstanding (`transmit_later`).
            if TRANSMIT_LOG && !bound && !self.is_transmit_notify(&exit) {
                self.finish_transmitted()?;
            }
            if !bound {
                self.boundary()?;
            }
            let last = self.page.word(LAST);
            if last == u64::MAX || last > upto {
                return Err("PV guest crossed accepted horizon".into());
            }
            self.state.now = self.state.now.max(last);
            if !bound {
                self.consume_irq_update()?;
                self.record_exit(&exit)?;
            }
            // A yield completes what is due itself, once it has chosen the
            // time it advances to (`clock_event`).
            if !yielded {
                self.complete_disk()?;
            }
            // Any other yield happens on every schedule; its record does not
            // hold the bound.
            if yielded && !bound {
                self.record_native(b'Y', 0, 0, 0);
            }
            let mut effect = Effect::default();
            match exit {
                Exit::Mmio {
                    address,
                    width,
                    write,
                    value,
                } if (EVENT_MMIO..=EVENT_END).contains(&address) => {
                    if width != 8 || !write {
                        return Err("PV clockevent access".into());
                    }
                    effect = self.clock_event(address - EVENT_MMIO, value, upto, breaks)?;
                }
                Exit::Mmio {
                    address,
                    width,
                    write,
                    value,
                } if (LIFECYCLE_MMIO..=LIFECYCLE_END).contains(&address) => {
                    if width != 4 {
                        return Err("virtio MMIO requires 32 bits".into());
                    }
                    let offset = address - LIFECYCLE_MMIO;
                    if write {
                        unsafe {
                            self.ram.guest(|ram| {
                                self.state
                                    .console
                                    .write(ram, offset, value as u32, self.state.now)
                            })
                        }?;
                        self.collect_lifecycle();
                    } else {
                        effect.response = Some(self.state.console.read(offset)? as u64);
                    }
                }
                Exit::Mmio {
                    address,
                    width,
                    write,
                    value,
                } if self.block.is_some() && (DISK_MMIO..=DISK_END).contains(&address) => {
                    if width != 4 {
                        return Err("virtio MMIO requires 32 bits".into());
                    }
                    let offset = address - DISK_MMIO;
                    let block = self.block.as_mut().expect("disk window mapped");
                    if write {
                        let h = &mut self.state.witness;
                        let now = self.state.now;
                        let reached = unsafe {
                            self.ram.guest(|ram| block.write_traced(ram, offset, value as u32, now, &mut |kind, status, sector| {
                                *h = seedbox_machine::machine::execution_evidence::chain::record(h, b'd', 0, now, sector, kind as u64 | ((status as u64) << 32));
                            }))
                        }?;
                        if let Some(hold) = reached {
                            self.record_native(b'h', 0, now, hold.nth);
                            effect.held = Some(hold);
                        }
                    } else {
                        effect.response = Some(block.read(offset)? as u64);
                    }
                }
                Exit::Mmio {
                    address,
                    width,
                    write,
                    value,
                } if self.state.net.is_some() && (NET_MMIO..=NET_END).contains(&address) => {
                    let offset = address - NET_MMIO;
                    let net = self.state.net.as_mut().expect("NIC window mapped");
                    if write {
                        let now = self.state.now;
                        let later = TRANSMIT_LOG
                            && offset == virtio::QUEUE_NOTIFY
                            && width == 4
                            && value == 1;
                        unsafe {
                            self.ram.guest(|ram| {
                                if later {
                                    net.transmit_later(ram, now)
                                } else {
                                    net.write(ram, offset, width, value as u32, now)
                                }
                            })
                        }?;
                        self.collect_network();
                    } else {
                        effect.response = Some(net.read(offset, width)? as u64);
                    }
                }
                exit => effect = self.platform(exit, upto)?,
            }
            self.interrupts()?;
            self.native.complete(effect.response)?;
            self.collect_lifecycle();
            self.publish(upto);
            // A guest terminal request ends the boot at this rendezvous. Before
            // the ready handshake it is a setup failure, not a guest outcome.
            if let Some(stop) = effect.terminal {
                if !self.state.ready {
                    return Err(format!("PV guest terminal {stop:?} before handshake"));
                }
                self.finish_stop()?;
                self.ended = true;
                return Ok(stop);
            }
            // The write has completed; the client holds the machine here.
            if let Some(name) = effect.hit {
                self.finish_stop()?;
                return Ok(Stop::Break(name));
            }
            if let Some(hold) = effect.held {
                self.finish_stop()?;
                return Ok(Stop::Held(hold));
            }
            // An idle guest blocks whether or not the run ends at this time:
            // were it to stop at the horizon instead, the next run would enter
            // it again and add an idle exit no other schedule has (C3). It
            // blocks even when its wake is before `upto`, so only a run that
            // starts at the wake takes it (the `Machine::run` contract).
            if effect.idle && self.quiet() {
                self.state.idle = true;
                self.finish_stop()?;
                return Ok(Stop::Blocked(self.wake()));
            }
            if self.state.now == upto {
                self.finish_stop()?;
                return Ok(Stop::Horizon);
            }
            // Host interruptions re-enter above without preparing anything new.
            self.prepare()?;
        }
    }
    fn clock_event(
        &mut self,
        offset: u64,
        value: u64,
        upto: u64,
        breaks: &[String],
    ) -> Result<Effect> {
        let mut effect = Effect::default();
        match offset {
            0 => {
                // The ARM guest's deadline write stands for its deassert too
                // (guest/kernel/arm64/seedbox.c): the pending tick is the one
                // being rearmed, or one a cancelled timer no longer needs.
                #[cfg(target_arch = "aarch64")]
                if self.state.timer {
                    self.state.timer = false;
                    self.lower(arch::TIMER)?;
                }
                self.state.deadline = match &mut self.state.policy {
                    Some(policy) => policy.arm(value)?,
                    None => {
                        if value == 0 {
                            None
                        } else {
                            Some(value)
                        }
                    }
                };
                if TIMER_WORD {
                    self.page
                        .set_word(TIMER_DEADLINE, self.state.deadline.unwrap_or(0));
                }
            }
            8 => {
                self.state.timer = false;
                self.lower(arch::TIMER)?;
            }
            16 => {
                if !self.state.ready {
                    return Err("PV idle before handshake".into());
                }
                effect.idle = true;
            }
            24 => {
                // The run loop recorded the yield unless it was a bound yield.
                // The guest yielded for its wake: advance to it, or to the
                // run's horizon, before completing anything. A disk request
                // due now is that wake, so time stays here and the guest takes
                // its interrupt now. Completing it first would make the next
                // wake the target, and the interrupt would come at that wake
                // or at the horizon, wherever the run happens to end (C3).
                if !self.state.devices.deferred() {
                    self.state.now = self
                        .wake()
                        .map_or(upto, |d| d.min(upto))
                        .max(self.state.now);
                }
                self.complete_disk()?;
            }
            32 => {
                if value != ABI || self.state.ready {
                    return Err("PV invalid ready handshake".into());
                }
                self.state.ready = true;
            }
            BREAK_EVENT => {
                if !self.state.ready {
                    return Err("PV breakpoint before handshake".into());
                }
                effect.hit = self.break_hit(value, breaks)?;
            }
            offset => {
                if self.event_register(offset, value)? {
                    effect.terminal = Some(Stop::PoweredOff);
                }
            }
        }
        Ok(effect)
    }
    /// The declared name of a breakpoint write of `length` bytes, or `None`
    /// for an undeclared one. The guest kernel validates names, so an invalid
    /// one is a protocol failure.
    fn break_hit(&self, length: u64, breaks: &[String]) -> Result<Option<String>> {
        let length = usize::try_from(length).map_err(|_| "PV breakpoint length")?;
        if length > seedbox_machine::pv::MAX_BREAK_NAME {
            return Err("PV breakpoint length".into());
        }
        // The guest is stopped; the page is only read here.
        let name = unsafe { &self.page.bytes()[BREAK_NAME..BREAK_NAME + length] };
        if !seedbox_machine::pv::break_name_valid(name) {
            return Err("PV invalid breakpoint name".into());
        }
        let name = std::str::from_utf8(name).expect("validated ASCII");
        Ok(breaks
            .binary_search_by(|declared| declared.as_str().cmp(name))
            .is_ok()
            .then(|| name.to_owned()))
    }
    /// The header of a snapshot of the stopped machine as it is now.
    fn header(&mut self) -> Result<Capture> {
        // The client owns an ended boot's exit state without a live worker.
        if self.ended {
            return Err("PV capture after the guest ended its boot".into());
        }
        if self.block.as_ref().is_some_and(block::Block::held) {
            return Err("PV capture while a guest disk request is held".into());
        }
        if self.page.word(TRANSMIT_LOG_COUNT) != 0 {
            return Err("PV capture with unread logged transmit notifies".into());
        }
        if TIMER_WORD && self.page.word(TIMER_DEADLINE) != self.state.deadline.unwrap_or(0) {
            return Err("PV capture with an unread timer deadline".into());
        }
        let layout = self.ram.layout()?;
        Ok(Capture {
            memory_bytes: layout.capacity,
            layout_version: boot::LAYOUT_VERSION,
            page_bytes: PAGE_BYTES as u64,
            segments: layout
                .segments
                .iter()
                .map(|r| (r.start, r.end - r.start))
                .collect(),
            state: self.state.clone(),
            architecture: self.native.capture()?,
            block: self.block.as_ref().map(|block| block.transport().clone()),
            disk_faults: self.block.as_ref().map(|block| block.faults().clone()),
        })
    }
    fn capture(&mut self, path: &Path) -> Result<()> {
        let capture = self.header()?;
        let ram = unsafe { self.ram.bytes() };
        write_snapshot(
            path,
            &capture,
            unsafe { self.page.bytes() },
            self.ram.layout()?,
            |offset, count, each| each(&ram[offset..offset + count]),
            self.block.as_ref().map(block::Block::store),
        )
    }
    /// Write the disk's encoded overlays, unchanged, to a new file. Unlike a
    /// capture this is allowed after the guest ended its boot.
    fn export_disk(&self, path: &Path) -> Result<()> {
        let block = self.block.as_ref().ok_or("PV disk export without a disk")?;
        File::options()
            .write(true)
            .create_new(true)
            .open(path)
            .and_then(|file| {
                let mut file = std::io::BufWriter::with_capacity(1 << 20, file);
                block.store().write_overlays(&mut file)?;
                file.flush()
            })
            .map_err(|e| format!("PV disk export: {e}"))
    }
    fn disk_digest(&self, torn: bool) -> Result<String> {
        let block = self.block.as_ref().ok_or("PV disk digest without a disk")?;
        super::evidence::disk_digest(block.store(), torn)
    }
}
/// Write a new snapshot file: the header, the PV page and RAM segments in
/// run form ([`image`]) with `ram` passing the mapping's bytes from an offset,
/// then the disk's encoded overlays.
fn write_snapshot(
    path: &Path,
    capture: &Capture,
    page: &[u8],
    layout: &boot::RamLayout,
    ram: impl FnMut(usize, usize, &mut dyn FnMut(&[u8]) -> std::io::Result<()>) -> std::io::Result<()>,
    disk: Option<&Store>,
) -> Result<()> {
    let file = File::options()
        .write(true)
        .create_new(true)
        .open(path)
        .map_err(|e| format!("PV snapshot create: {e}"))?;
    // Stored spans are often one unit each: write them through one buffer.
    let mut file = std::io::BufWriter::with_capacity(1 << 20, file);
    protocol::send(&mut file, capture)?;
    image::write(&mut file, page, layout, ram)?;
    if let Some(store) = disk {
        file.write_all(&store.encode_overlays())
            .map_err(|e| format!("PV snapshot disk: {e}"))?;
    }
    file.flush().map_err(|e| format!("PV snapshot write: {e}"))
}
/// The boot's disk with the client's overlays applied, plus its base alone
/// for later restores.
fn open_disk(disk: &BootDisk) -> Result<(Store, Store)> {
    let base = match &disk.base {
        Some(path) => {
            let image = std::fs::read(path).map_err(|e| format!("PV disk base read: {e}"))?;
            if image.len() as u64 != disk.sectors.saturating_mul(512) {
                return Err("PV disk base length differs from its capacity".into());
            }
            Store::from_image(image)
        }
        None => Store::zeroed(disk.sectors),
    }
    .map_err(|e| format!("PV disk base: {e:?}"))?;
    let mut store = base.clone();
    if let Some(path) = &disk.overlay {
        // SAFETY: the client writes this file, or keeps the ended boot's
        // export there, before it sends this boot and leaves it alone until
        // the worker answers; the mapping ends with this function.
        let bytes = unsafe { memory::Mapped::open(path) }
            .map_err(|e| format!("PV disk overlay map: {e}"))?;
        store
            .replace_overlays(&bytes)
            .map_err(|e| format!("PV disk overlay: {e:?}"))?;
        if let Some(loss) = &disk.loss {
            // The file is the ended boot's export. The client decided what
            // that boot's end lost; a different result is not its disk.
            let lost =
                store.crash_keeping(|sector, _| loss.survivors.binary_search(&sector).is_ok());
            if lost != loss.lost {
                return Err("PV disk overlay differs from the ended boot's disk".into());
            }
        }
    }
    Ok((store, base))
}
/// A capture file's parts: its page runs, with the stored units from
/// `stored_start`; `overlays` is empty without a disk.
struct Saved {
    capture: Capture,
    file: File,
    runs: seedbox_machine::snapshot::pages::Runs,
    stored_start: u64,
    overlays: Vec<u8>,
}
/// A machine's kernel and initrd in new guest RAM ([`Request::Load`]): the
/// part of a boot that draws on none of its seed, command line or devices.
struct Loaded {
    memory_bytes: u64,
    /// The boot step reads the x86 setup header from it.
    kernel: Vec<u8>,
    ram: Memory,
    images: arch::Images,
    /// The RAM pages the load wrote or mapped ([`Machine::boot_loaded`]).
    written: Vec<u32>,
}
impl Loaded {
    /// Copy the initrd bytes into RAM (tests).
    #[cfg(test)]
    fn new(kernel: Vec<u8>, initrd: &[u8], memory_bytes: u64) -> Result<Self> {
        Self::copy(kernel, &[initrd], memory_bytes)
    }
    /// Copy the initrd, the concatenation of `parts`, into RAM (x86 Load).
    #[cfg(any(test, target_arch = "x86_64"))]
    fn copy(kernel: Vec<u8>, parts: &[&[u8]], memory_bytes: u64) -> Result<Self> {
        let length = parts.iter().map(|part| part.len() as u64).sum();
        let layout = boot::RamLayout::native(memory_bytes)?;
        boot::layout_for(&layout, &kernel, length)?;
        let mut ram = Memory::ram(layout)?;
        let (images, written) = ram.recording(|ram| arch::load_images(ram, &kernel, parts));
        Ok(Self {
            memory_bytes,
            kernel,
            ram,
            images: images?,
            written,
        })
    }
    /// As [`Loaded::copy`], with the initrd files (a boot archive's segments,
    /// one after another) mapped into RAM, not read and copied
    /// ([`arch::map_images`]).
    ///
    /// # Safety
    ///
    /// Nothing may write or shorten the files at `initrd` while the result
    /// lives.
    #[cfg(target_arch = "aarch64")]
    unsafe fn map(
        kernel: Vec<u8>,
        initrd: &[std::path::PathBuf],
        memory_bytes: u64,
    ) -> Result<Self> {
        let mut files = Vec::with_capacity(initrd.len());
        let mut length = 0usize;
        for path in initrd {
            // The same error text as copying from a `Mapped` file.
            let file = std::fs::File::open(path).map_err(|e| format!("PV initrd map: {e}"))?;
            let size = file
                .metadata()
                .map_err(|e| format!("PV initrd map: {e}"))
                .and_then(|m| usize::try_from(m.len()).map_err(|_| "PV initrd size".into()))?;
            length = length.checked_add(size).ok_or("PV initrd size")?;
            files.push((path.as_path(), file, size));
        }
        let layout = boot::RamLayout::native(memory_bytes)?;
        boot::layout_for(&layout, &kernel, length as u64)?;
        let mut ram = Memory::ram(layout)?;
        let (images, written) = ram.recording(|ram| arch::map_images(ram, &kernel, &files));
        Ok(Self {
            memory_bytes,
            kernel,
            ram,
            images: images?,
            written,
        })
    }
}
/// Owned inputs for a Boot of [`Loaded`] images or its native restoration.
struct BootInputs {
    witness: protocol::BootWitness,
    memory_bytes: u64,
    seed: u64,
    command_line: String,
    /// The disk base with empty overlays.
    disk: Option<Store>,
    /// The NIC's MAC address, if the boot has a NIC.
    network: Option<[u8; 6]>,
    policy: Option<protocol::BootPolicy>,
}
fn read_snapshot(path: &Path, inputs: &BootInputs) -> Result<Saved> {
    let mut file = File::open(path).map_err(|e| format!("PV snapshot open: {e}"))?;
    let capture: Capture = protocol::receive(&mut file)?.ok_or("PV snapshot header absent")?;
    if capture.state.witness_boot != inputs.witness.boot
        || capture.state.witness_origin != inputs.witness.initial
    {
        return Err("PV saved execution witness owner/origin".into());
    }
    if capture.state.policy.as_ref().map(|p| &p.setup) != inputs.policy.as_ref() {
        return Err("PV saved worker policy differs from boot authority".into());
    }
    if let Some(p) = &capture.state.policy {
        p.validate()?;
    }
    // Pure header checks precede overlay maps, native mmap/VM creation and
    // full page/RAM reads. Private JSON remains an internal worker protocol.
    let layout = capture.validate_snapshot(
        inputs.memory_bytes,
        inputs.disk.is_some(),
        inputs.network,
        None,
    )?;
    let data_start = file
        .stream_position()
        .map_err(|e| format!("PV snapshot position: {e}"))?;
    let length = file
        .metadata()
        .map_err(|e| format!("PV snapshot size: {e}"))?
        .len();
    let rest = length
        .checked_sub(data_start)
        .ok_or("PV snapshot truncated RAM")?;
    let runs = seedbox_machine::snapshot::pages::Runs::read_list(
        &mut std::io::BufReader::new(&mut file),
        rest,
        image::units(layout.capacity),
    )
    .map_err(|e| format!("PV snapshot page runs: {e}"))?;
    let stored_start = data_start + runs.encoded_len();
    let end = (runs.stored())
        .checked_mul(seedbox_machine::snapshot::pages::UNIT as u64)
        .and_then(|v| v.checked_add(stored_start))
        .ok_or("PV snapshot length overflow")?;
    let tail = length.checked_sub(end).ok_or("PV snapshot truncated RAM")?;
    match &inputs.disk {
        None if tail != 0 => return Err("PV snapshot trailing bytes".into()),
        Some(base)
            if u128::from(tail)
                > seedbox_machine::machine::disk::codec::encoded_limit(base.capacity()) =>
        {
            return Err("PV snapshot disk exceeds capacity".into())
        }
        _ => (),
    }
    file.seek(SeekFrom::Start(end))
        .map_err(|e| format!("PV snapshot disk position: {e}"))?;
    let count = usize::try_from(tail).map_err(|_| "PV snapshot disk length overflow")?;
    let mut overlays = Vec::new();
    overlays
        .try_reserve_exact(count)
        .map_err(|e| format!("PV snapshot disk allocation: {e}"))?;
    (&mut file)
        .take(tail)
        .read_to_end(&mut overlays)
        .map_err(|e| format!("PV snapshot disk read: {e}"))?;
    if overlays.len() != count {
        return Err("PV snapshot truncated disk".into());
    }
    if let Some(base) = &inputs.disk {
        seedbox_machine::machine::disk::codec::validate_overlays(&overlays, base.capacity())
            .map_err(|e| format!("PV snapshot disk: {e:?}"))?;
    }
    Ok(Saved {
        capture,
        file,
        runs,
        stored_start,
        overlays,
    })
}

/// Restore into an unpublished target booted from `loaded`, reading stored
/// units directly into native backing. Failure drops the complete temporary
/// VM; it is not resumable.
// Reading units straight from the file avoids a multi-GiB intermediate RAM
// copy and keeps resource/layout validation ahead of VM creation.
fn restore_machine(loaded: Loaded, inputs: &BootInputs, mut saved: Saved) -> Result<Machine> {
    let block = match (saved.capture.block.take(), &inputs.disk) {
        (Some(transport), Some(base)) => {
            let mut store = base.clone();
            store
                .replace_overlays(&saved.overlays)
                .map_err(|e| format!("PV snapshot disk: {e:?}"))?;
            let faults = saved
                .capture
                .disk_faults
                .take()
                .ok_or("PV snapshot disk without its faults")?;
            Some(block::Block::restore(transport, store, faults))
        }
        (None, None) => None,
        _ => return Err("PV snapshot disk differs from boot disk".into()),
    };
    let (mut vm, loaded) = Machine::<Native>::boot_loaded(
        loaded,
        inputs.seed,
        &inputs.command_line,
        inputs.disk.clone(),
        inputs.network,
    )?;
    saved
        .file
        .seek(SeekFrom::Start(saved.stored_start))
        .map_err(|e| format!("PV snapshot RAM position: {e}"))?;
    let mut populated = vec![false; vm.ram.pages()];
    for page in loaded {
        populated[page as usize] = true;
    }
    let layout = vm.ram.layout()?.clone();
    let mut stored = std::io::BufReader::with_capacity(1 << 20, &mut saved.file);
    unsafe {
        vm.page.modify(|page| {
            vm.ram.modify(|ram| {
                image::restore(&saved.runs, &mut stored, page, ram, &layout, &populated)
            })
        })
    }?;
    vm.native.restore(&saved.capture.architecture)?;
    vm.state = saved.capture.state;
    vm.block = block;
    Ok(vm)
}
pub(crate) fn serve() -> Result<()> {
    let stdin = std::io::stdin();
    let stdout = std::io::stdout();
    let mut input = stdin.lock();
    // Start-up is on the pipes: the client's first request attaches its shared
    // region, whose rings then carry every message while the pipes carry wakeups.
    let capacity = match protocol::receive(&mut input)? {
        None => return Ok(()),
        Some(Request::Attach { capacity }) => capacity,
        Some(_) => return Err("PV request before transport attach".into()),
    };
    let mut io = std::io::BufReader::new(super::shm::accept(capacity, input, stdout.lock())?);
    let mut loaded: Option<Loaded> = None;
    let mut machine: Option<Machine> = None;
    while let Some((request, frames)) = super::shm::receive(&mut io, &[], |request, body| {
        let frames = match &request {
            Request::Run { frames, .. } => super::wire::receive_frames(body, *frames)?,
            _ => Vec::new(),
        };
        Ok((request, frames))
    })? {
        let mut writes = None;
        let result: Result<Response> = (|| match request {
            Request::Attach { .. } => Err("PV transport already attached".into()),
            Request::Load {
                memory_bytes,
                layout_version,
                kernel,
                initrd,
            } => {
                if loaded.is_some() || machine.is_some() {
                    return Err("PV repeated load".into());
                }
                if layout_version != boot::LAYOUT_VERSION {
                    return Err("PV boot layout version".into());
                }
                boot::RamLayout::native(memory_bytes)?;
                let kernel = std::fs::read(kernel).map_err(|e| format!("PV kernel read: {e}"))?;
                // SAFETY (both arms): the archive's files are written once
                // before the first worker starts and never again: either
                // into this machine's own directory, or (booting from a
                // retained archive) as the attempt's inputs, one per segment,
                // links to the immutable store objects or copies of them,
                // which nothing writes.
                // The ARM guest kernel takes most of the archive's pages in
                // place as its root's file pages and never reads them: map
                // the archive into guest RAM, so a page is read only if the
                // guest touches it, and copied only if it writes it.
                #[cfg(target_arch = "aarch64")]
                let images = unsafe { Loaded::map(kernel, &initrd, memory_bytes) }?;
                // The x86 guest kernel copies every file out: copy the
                // archive in here, ahead of the guest. It is hundreds of MB
                // that only guest RAM needs, so map it to copy it once.
                #[cfg(target_arch = "x86_64")]
                let images = {
                    let files = initrd
                        .iter()
                        .map(|path| unsafe { memory::Mapped::open(path) })
                        .collect::<std::io::Result<Vec<_>>>()
                        .map_err(|e| format!("PV initrd map: {e}"))?;
                    let parts: Vec<&[u8]> = files.iter().map(|file| &file[..]).collect();
                    Loaded::copy(kernel, &parts, memory_bytes)?
                };
                loaded = Some(images);
                Ok(Response::Loaded)
            }
            Request::Boot {
                witness,
                restore,
                command_line,
                seed,
                now,
                disk,
                network,
                policy,
                faults,
            } => {
                let policy = *policy;
                if machine.is_some() {
                    return Err("PV repeated boot".into());
                }
                let images = loaded.take().ok_or("PV boot before load")?;
                let memory_bytes = images.memory_bytes;
                let (store, base) = disk.as_ref().map(open_disk).transpose()?.unzip();
                let inputs = BootInputs {
                    witness: (*witness).clone(),
                    memory_bytes,
                    seed,
                    command_line,
                    disk: base,
                    network,
                    policy: policy.clone(),
                };
                let vm = if let Some(path) = restore {
                    let saved = read_snapshot(&path, &inputs)?;
                    restore_machine(images, &inputs, saved)?
                } else {
                    let (mut vm, _) = Machine::<Native>::boot_loaded(
                        images,
                        seed,
                        &inputs.command_line,
                        store,
                        network,
                    )?;
                    vm.state.witness = witness.initial;
                    vm.state.witness_origin = witness.initial;
                    vm.state.witness_boot = witness.boot;
                    vm.configure_policy(policy.as_ref())?;
                    vm.configure_faults(&faults)?;
                    vm.adopt(now)?;
                    let ordinal = witness.boot;
                    if matches!(witness.mark, Some(1 | 2)) {
                        vm.record_native(b'C', 0, 0, 0);
                    }
                    vm.record_native(b'N', 0, ordinal, 0);
                    vm.record_native(b'S', 0, ordinal, 0);
                    vm
                };
                let installed_witness = protocol::BootWitness {
                    boot: vm.state.witness_boot,
                    initial: vm.state.witness_origin,
                    mark: witness.mark,
                };
                let installed = vm.policy_setup().cloned();
                machine = Some(vm);
                Ok(Response::Ready {
                    witness: installed_witness,
                    memory_bytes,
                    layout_version: boot::LAYOUT_VERSION,
                    policy: installed,
                })
            }
            Request::Run {
                now,
                upto,
                syscall_cost_ns,
                shutdown,
                lifecycle,
                frames: _,
                breaks,
                resume,
                timed,
            } => {
                let vm = machine.as_mut().ok_or("PV run before boot")?;
                vm.resume = resume;
                let (stop, delivered) = match timed {
                    None => (
                        vm.run(
                            now,
                            upto,
                            syscall_cost_ns,
                            shutdown,
                            &lifecycle,
                            frames,
                            &breaks,
                        )?,
                        0,
                    ),
                    Some(timed) => {
                        let mut frames = frames;
                        let late = frames
                            .len()
                            .checked_sub(timed.len())
                            .ok_or("PV more timed frames than frames")?;
                        let timed = timed.into_iter().zip(frames.split_off(late)).collect();
                        vm.run_timed(
                            now,
                            upto,
                            syscall_cost_ns,
                            shutdown,
                            &lifecycle,
                            frames,
                            timed,
                            &breaks,
                        )?
                    }
                };
                vm.output.clear();
                let taken = std::mem::take(&mut vm.state.writes);
                let count = taken.len() as u64;
                writes = Some(taken);
                Ok(Response::Stopped {
                    time: vm.state.now,
                    stop,
                    writes: count,
                    taken: delivered as u64,
                })
            }
            Request::ExecutionEvidence => Ok(Response::ExecutionEvidence(
                machine
                    .as_ref()
                    .ok_or("PV execution witness before boot")?
                    .native_execution()?,
            )),
            Request::Evidence { pages } => Ok(Response::Evidence(
                machine
                    .as_mut()
                    .ok_or("PV evidence before boot")?
                    .stopped_evidence(&pages)?,
            )),
            Request::Capture(path) => {
                machine
                    .as_mut()
                    .ok_or("PV capture before boot")?
                    .capture(&path)?;
                Ok(Response::Captured)
            }
            Request::ExportDisk(path) => {
                machine
                    .as_ref()
                    .ok_or("PV disk export before boot")?
                    .export_disk(&path)?;
                Ok(Response::Exported)
            }
            Request::DiskDigest { torn } => Ok(Response::DiskDigest(
                machine
                    .as_ref()
                    .ok_or("PV disk digest before boot")?
                    .disk_digest(torn)?,
            )),
            Request::Fault(change) => Ok(Response::Faults(
                machine
                    .as_mut()
                    .ok_or("PV fault change before boot")?
                    .change_faults(change)?,
            )),
            Request::Snapshot { limit, verify } => {
                let vm = machine.as_mut().ok_or("PV snapshot before boot")?;
                Ok(match vm.snapshot(limit, verify)? {
                    Ok(taken) => Response::Snapshotted {
                        id: taken.id,
                        pages: taken.pages as u64,
                        held: vm.versions.held(),
                    },
                    Err(versions::Full) => Response::Full {
                        held: vm.versions.held(),
                    },
                })
            }
            Request::Rewind { id, verify } => Ok(Response::Rewound {
                pages: machine
                    .as_mut()
                    .ok_or("PV rewind before boot")?
                    .rewind(id, verify)? as u64,
            }),
            Request::Release(id) => {
                machine
                    .as_mut()
                    .ok_or("PV release before boot")?
                    .versions
                    .release(id)?;
                Ok(Response::Released)
            }
            Request::Export { id, path } => {
                machine
                    .as_ref()
                    .ok_or("PV export before boot")?
                    .export(id, &path)?;
                Ok(Response::Exported)
            }
            Request::TakeCoverage { out } => {
                let cov = match machine.as_mut() {
                    Some(vm) => vm.coverage.take(),
                    None => seedbox_machine::machine::BlockCoverage::default(),
                };
                write_coverage_file(&out, &cov)?;
                Ok(Response::Coverage)
            }
        })();
        let response = match result {
            Ok(answer) => answer,
            Err(error) => Response::Error(error),
        };
        io.get_mut().reply(&response, writes.as_deref())?;
    }
    Ok(())
}

// Closed persisted record: exhaustive destructuring prevents silently omitting new fields.
impl seedbox_machine::snapshot::Record for State {
    const MIN: u64 = <[u8; 32] as seedbox_machine::snapshot::Record>::MIN
        + <u64 as seedbox_machine::snapshot::Record>::MIN
        + 40
        + <Option<u64> as seedbox_machine::snapshot::Record>::MIN
        + <bool as seedbox_machine::snapshot::Record>::MIN
        + <bool as seedbox_machine::snapshot::Record>::MIN
        + <bool as seedbox_machine::snapshot::Record>::MIN
        + <bool as seedbox_machine::snapshot::Record>::MIN
        + <Devices as seedbox_machine::snapshot::Record>::MIN
        + <console::Console as seedbox_machine::snapshot::Record>::MIN
        + <Option<net::Net> as seedbox_machine::snapshot::Record>::MIN
        + <Vec<seedbox_machine::pv::transport::GuestWrite> as seedbox_machine::snapshot::Record>::MIN
        + <Option<super::policy::Runtime> as seedbox_machine::snapshot::Record>::MIN
        + <Option<(u64, u64)> as seedbox_machine::snapshot::Record>::MIN;
    fn encode<W: std::io::Write>(
        &self,
        w: &mut seedbox_machine::snapshot::Writer<'_, W>,
    ) -> seedbox_machine::snapshot::Result<()> {
        let Self {
            witness,
            witness_boot,
            witness_origin,
            now,
            deadline,
            timer,
            ready,
            shutdown,
            idle,
            devices,
            console,
            net,
            writes,
            policy,
            preempt,
        } = self;
        witness.encode(w)?;
        witness_boot.encode(w)?;
        witness_origin.encode(w)?;
        now.encode(w)?;
        deadline.encode(w)?;
        timer.encode(w)?;
        ready.encode(w)?;
        shutdown.encode(w)?;
        idle.encode(w)?;
        devices.encode(w)?;
        console.encode(w)?;
        net.encode(w)?;
        writes.encode(w)?;
        policy.encode(w)?;
        preempt.encode(w)?;
        Ok(())
    }
    fn decode<R: std::io::Read>(
        r: &mut seedbox_machine::snapshot::Reader<'_, R>,
    ) -> seedbox_machine::snapshot::Result<Self> {
        Ok(Self {
            witness: seedbox_machine::snapshot::Record::decode(r)?,
            witness_boot: seedbox_machine::snapshot::Record::decode(r)?,
            witness_origin: seedbox_machine::snapshot::Record::decode(r)?,
            now: seedbox_machine::snapshot::Record::decode(r)?,
            deadline: seedbox_machine::snapshot::Record::decode(r)?,
            timer: seedbox_machine::snapshot::Record::decode(r)?,
            ready: seedbox_machine::snapshot::Record::decode(r)?,
            shutdown: seedbox_machine::snapshot::Record::decode(r)?,
            idle: seedbox_machine::snapshot::Record::decode(r)?,
            devices: seedbox_machine::snapshot::Record::decode(r)?,
            console: seedbox_machine::snapshot::Record::decode(r)?,
            net: seedbox_machine::snapshot::Record::decode(r)?,
            writes: seedbox_machine::snapshot::Record::decode(r)?,
            policy: seedbox_machine::snapshot::Record::decode(r)?,
            preempt: seedbox_machine::snapshot::Record::decode(r)?,
        })
    }
}

// Closed persisted record: exhaustive destructuring prevents silently omitting new fields.
impl seedbox_machine::snapshot::Record for Capture {
    const MIN: u64 = <u64 as seedbox_machine::snapshot::Record>::MIN
        + <u32 as seedbox_machine::snapshot::Record>::MIN
        + <u64 as seedbox_machine::snapshot::Record>::MIN
        + <Vec<(u64, u64)> as seedbox_machine::snapshot::Record>::MIN
        + <State as seedbox_machine::snapshot::Record>::MIN
        + <Architecture as seedbox_machine::snapshot::Record>::MIN
        + <Option<block::Transport> as seedbox_machine::snapshot::Record>::MIN
        + <Option<seedbox_machine::machine::disk::fault::DiskFaults> as seedbox_machine::snapshot::Record>::MIN;
    fn encode<W: std::io::Write>(
        &self,
        w: &mut seedbox_machine::snapshot::Writer<'_, W>,
    ) -> seedbox_machine::snapshot::Result<()> {
        let Self {
            memory_bytes,
            layout_version,
            page_bytes,
            segments,
            state,
            architecture,
            block,
            disk_faults,
        } = self;
        memory_bytes.encode(w)?;
        layout_version.encode(w)?;
        page_bytes.encode(w)?;
        segments.encode(w)?;
        state.encode(w)?;
        architecture.encode(w)?;
        block.encode(w)?;
        disk_faults.encode(w)?;
        Ok(())
    }
    fn decode<R: std::io::Read>(
        r: &mut seedbox_machine::snapshot::Reader<'_, R>,
    ) -> seedbox_machine::snapshot::Result<Self> {
        Ok(Self {
            memory_bytes: seedbox_machine::snapshot::Record::decode(r)?,
            layout_version: seedbox_machine::snapshot::Record::decode(r)?,
            page_bytes: seedbox_machine::snapshot::Record::decode(r)?,
            segments: seedbox_machine::snapshot::Record::decode(r)?,
            state: seedbox_machine::snapshot::Record::decode(r)?,
            architecture: seedbox_machine::snapshot::Record::decode(r)?,
            block: seedbox_machine::snapshot::Record::decode(r)?,
            disk_faults: seedbox_machine::snapshot::Record::decode(r)?,
        })
    }
}

impl Capture {
    fn validate_snapshot(
        &self,
        memory_bytes: u64,
        disk: bool,
        network: Option<[u8; 6]>,
        reached: Option<u64>,
    ) -> Result<boot::RamLayout> {
        let layout = boot::RamLayout::native(memory_bytes)?;
        if self.memory_bytes != memory_bytes
            || self.layout_version != boot::LAYOUT_VERSION
            || self.page_bytes != PAGE_BYTES as u64
            || self.segments.len() != layout.segments.len()
            || self
                .segments
                .iter()
                .zip(&layout.segments)
                .any(|(&(start, len), s)| start != s.start || len != s.end - s.start)
        {
            return Err("PV snapshot RAM layout differs from boot".into());
        }
        if self.block.is_some() != disk || self.disk_faults.is_some() != disk {
            return Err("PV snapshot disk differs from boot disk".into());
        }
        if self.state.net.as_ref().map(net::Net::mac) != network {
            return Err("PV snapshot NIC differs from boot NIC".into());
        }
        if reached.is_some_and(|t| self.state.now != t) || !self.state.writes.is_empty() {
            return Err("PV snapshot native time or pending output".into());
        }
        if let Some(p) = &self.state.policy {
            p.validate()?;
        }
        self.architecture.validate_snapshot()?;
        self.state.devices.validate_snapshot()?;
        self.state.console.validate_snapshot()?;
        if let Some(net) = &self.state.net {
            net.validate_snapshot()?;
        }
        if let Some(block) = &self.block {
            block.validate_snapshot()?;
        }
        if let Some(faults) = &self.disk_faults {
            faults.validate_snapshot()?;
        }
        Ok(layout)
    }
}

/// The guest's splitmix64 seed for a preempt fault's `seed` on `boot`: a
/// fresh, nonzero stream for each boot, which the kernel adopts when the
/// word changes.
fn preempt_seed(seed: u64, boot: u64) -> u64 {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    h.update(b"seedbox-v1");
    h.update(seed.to_le_bytes());
    h.update(format!("preempt/{boot}").as_bytes());
    let value = u64::from_le_bytes(h.finalize()[..8].try_into().expect("eight digest bytes"));
    value.max(1)
}

#[cfg(test)]
mod coverage_tests {
    use super::CoverageCollector;

    #[test]
    fn collector_records_dedupes_rewinds_and_attaches_module_metadata() {
        let mut cov = CoverageCollector::default();
        cov.record_module(0x1234, 1, "app".into());
        cov.record_block(0x1234, 0x100, 1, 8);
        cov.record_block(0x1234, 0x100, 1, 99);
        cov.record_block(1, 0x40, 2, 4);
        cov.record_block(2, 0x80, 0, 3);

        let batch = cov.take();
        assert_eq!(batch.blocks.len(), 3);
        assert_eq!(batch.modules.len(), 3);
        assert!(batch.modules.iter().any(|m| m.name == "app" && m.exec_file));
        assert!(batch.modules.iter().any(|m| m.name == "[vdso]" && m.vdso));
        assert!(batch.modules.iter().any(|m| m.name == "[anon]"));
        // Subsequent take is empty until new blocks arrive.
        assert!(cov.take().blocks.is_empty());

        // Rewind clears pending blocks while preserving cached module names.
        cov.record_block(0x1234, 0x200, 1, 5);
        cov.clear_blocks();
        assert!(cov.take().blocks.is_empty());
        cov.record_block(0x1234, 0x300, 1, 6);
        let after = cov.take();
        assert_eq!(after.blocks.len(), 1);
        assert_eq!(after.modules.len(), 1);
        assert_eq!(after.modules[0].name, "app");
    }
}
