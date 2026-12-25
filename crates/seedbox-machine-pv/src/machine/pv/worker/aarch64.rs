//! ARM64 platform of the stopped machine: Image/FDT boot, GICv3 SPIs, PL011,
//! PSCI and the software exclusive-reservation epoch. HVF on macOS, KVM on Linux.
//!
//! After the ready handshake, PSCI SYSTEM_OFF ends the boot as power-off and
//! SYSTEM_RESET (a deliberate reboot or a `panic=-1` restart) as a reset; the
//! crate's kernel routes Linux halt to SYSTEM_OFF instead of an endless masked
//! spin. Before the handshake both are setup errors.
mod backend;
use super::boot::tree;
use super::{
    boot, coverage,
    memory::{self, Memory},
    protocol::Stop,
    virtio::USED_RING_INTERRUPT,
    Effect, Machine, Result, LAST,
};
pub(super) use backend::{Architecture, Backend, Exit, Native};
use seedbox_machine::machine::CoverageBlock;
use serde::{Deserialize, Serialize};
use std::{collections::BTreeSet, rc::Rc};
/// Guest-advanced exclusive-reservation epoch in the shared PV page.
const EXCLUSIVE_EPOCH: usize = 40;
pub(super) const TIMER: u32 = 40;
const UART: u32 = 33;
const CONSOLE: u32 = 42;
/// The optional block device: SPI 11, described in the device tree.
const DISK: u32 = 43;
/// The optional NIC: SPI 12, described in the device tree.
const NET: u32 = 44;
const PSTATE: u32 = 33;
const PSTATE_I: u64 = 1 << 7;
const CNTV_CTL: u16 = 0xdf19;
const CNTKCTL: u16 = 0xc708;
const TPIDRRO: u16 = 0xde83;
const UART_MMIO: u64 = 0x0900_0000;
const UART_END: u64 = UART_MMIO + 0xfff;
/// Interrupt-controller and PL011 state captured with the stopped machine.
#[derive(Clone, Default, Serialize, Deserialize)]
pub(super) struct Devices {
    deferred: BTreeSet<u32>,
    asserted: BTreeSet<u32>,
    /// Virtio lines pulsed at a rendezvous the guest has not left: each edge
    /// is pending in the interrupt controller and its device's status stays
    /// set until the guest's next exit.
    pulsed: BTreeSet<u32>,
    uart: [u32; 16],
}
impl Devices {
    /// No interrupt is asserted, pending or awaiting an unmasked rendezvous.
    pub(super) fn quiet(&self) -> bool {
        self.asserted.is_empty() && self.pulsed.is_empty() && self.deferred.is_empty()
    }
    /// An interrupt awaits the guest's next unmasked PV rendezvous.
    pub(super) fn deferred(&self) -> bool {
        !self.deferred.is_empty()
    }
}
/// Where a stopped guest is, for an error to name.
#[cfg(target_os = "macos")]
pub(super) fn place<B: Backend>(native: &B) -> Result<String> {
    Ok(format!(
        "EL{} pc {:#x} lr {:#x}",
        native.core(PSTATE)? >> 2 & 3,
        native.core(32)?,
        native.core(30)?
    ))
}
pub(super) struct Entry(u64, u64);
/// Where Load placed the Image and initrd.
pub(super) struct Images {
    entry: u64,
    initrd_address: u64,
    initrd_length: usize,
}
/// Place the Image and initrd in guest RAM: everything of a boot that does not
/// depend on its seed, command line or devices. Load maps the initrd instead
/// ([`map_images`]); tests boot from bytes.
#[cfg(test)]
pub(super) fn load_images(ram: &mut Memory, kernel: &[u8], initrd: &[&[u8]]) -> Result<Images> {
    let layout = ram.layout()?.clone();
    let length: usize = initrd.iter().map(|part| part.len()).sum();
    let (entry, initrd_address) = boot::layout_for(&layout, kernel, length as u64)?;
    ram.write(layout.offset(entry, kernel.len())?, kernel)?;
    let mut offset = layout.offset(initrd_address, length)?;
    for part in initrd {
        ram.write(offset, part)?;
        offset += part.len();
    }
    Ok(Images {
        entry,
        initrd_address,
        initrd_length: length,
    })
}
/// As `load_images`, with the initrd the concatenation of `files` (path,
/// open file, length each: a boot archive's segments), each mapped over its
/// place in RAM rather than copied there ([`Memory::map_file`]); a file is
/// copied where it cannot be mapped, as one that does not start on a host
/// page. The guest kernel takes most of the archive's pages in place as its
/// root's file pages, so most are never touched. A boot archive's segments
/// are whole 16 KiB pages, so every one starts on a host page and shares the
/// page cache of its file with every machine that maps the same file.
///
/// # Safety
///
/// Nothing may write or shorten the files while `ram` lives.
pub(super) unsafe fn map_images(
    ram: &mut Memory,
    kernel: &[u8],
    files: &[(&std::path::Path, std::fs::File, usize)],
) -> Result<Images> {
    let length: usize = files.iter().map(|(_, _, length)| length).sum();
    let layout = ram.layout()?.clone();
    let (entry, initrd_address) = boot::layout_for(&layout, kernel, length as u64)?;
    ram.write(layout.offset(entry, kernel.len())?, kernel)?;
    let offset = layout.offset(initrd_address, length)?;
    let mut mapped = Vec::with_capacity(files.len());
    let mut at = offset;
    for (path, file, size) in files {
        if ram.map_file(at, file, *size)? {
            mapped.push(at..at + size);
        } else if *size != 0 {
            let bytes =
                super::memory::Mapped::open(path).map_err(|e| format!("PV initrd map: {e}"))?;
            ram.write(
                at,
                bytes
                    .get(..*size)
                    .ok_or("PV initrd shorter than its length")?,
            )?;
        }
        at += size;
    }
    if !mapped.is_empty() {
        // The guest copies every other page out (headers, small files, tails),
        // frees it and reuses it as fresh memory, and each such host page is
        // copied at its first write, one fault at a time in the guest's time.
        // Copy the mapped host pages holding any of them now, ahead of
        // power-on; the pages the guest takes in place stay mapped.
        // SAFETY: no borrow of RAM is outstanding; Load runs before the VM.
        let taken = taken_pages(&unsafe { ram.bytes() }[offset..offset + length]);
        let granule = super::memory::GRANULE;
        let per = granule / 4096;
        for range in mapped {
            // A mapped file starts on a host page.
            for host in (range.start..range.end).step_by(granule) {
                let first = (host - offset) / 4096;
                if !(first..(first + per).min(taken.len())).all(|page| taken[page]) {
                    ram.privatize(host);
                }
            }
        }
    }
    Ok(Images {
        entry,
        initrd_address,
        initrd_length: length,
    })
}
/// Which 4 KiB pages of a boot archive the guest kernel takes in place as its
/// root's file pages (`guest/kernel/arm64/initramfs_adopt.c`): each whole page
/// of a regular file whose data starts on a page, in an uncompressed `070701`
/// archive. A scan of the headers that stops at anything else, leaving the
/// rest untaken. It only decides which pages Load copies ahead of the guest,
/// never what the guest sees.
fn taken_pages(archive: &[u8]) -> Vec<bool> {
    let mut taken = vec![false; archive.len().div_ceil(4096)];
    let mut at = 0;
    while at < archive.len() {
        if archive[at] == 0 {
            at += 1;
            continue;
        }
        let Some(header) = archive
            .get(at..at + 110)
            .filter(|h| h.starts_with(b"070701"))
        else {
            break;
        };
        let field = |index: usize| {
            std::str::from_utf8(&header[6 + index * 8..14 + index * 8])
                .ok()
                .and_then(|hex| usize::from_str_radix(hex, 16).ok())
        };
        let (Some(mode), Some(size), Some(name)) = (field(1), field(6), field(11)) else {
            break;
        };
        let Some(data) = (at + 110)
            .checked_add(name)
            .map(|end| end.next_multiple_of(4))
        else {
            break;
        };
        let Some(end) = data.checked_add(size).filter(|end| *end <= archive.len()) else {
            break;
        };
        if mode & 0o170000 == 0o100000 && data.is_multiple_of(4096) {
            taken[data / 4096..data / 4096 + size / 4096].fill(true);
        }
        at = end.next_multiple_of(4);
    }
    taken
}
/// Place the generated device tree beside the images Load placed.
pub(super) fn load_boot(
    ram: &mut Memory,
    _kernel: &[u8],
    images: &Images,
    seed: u64,
    command_line: &str,
    disk: bool,
    network: bool,
) -> Result<Entry> {
    let layout = ram.layout()?.clone();
    let dtb = layout.dtb()?;
    ram.write(
        layout.offset(dtb, 65536)?,
        &tree::build_for(
            &layout,
            images.initrd_address,
            images.initrd_length,
            seed,
            command_line,
            disk,
            network,
        )?,
    )?;
    Ok(Entry(images.entry, dtb))
}
pub(super) fn reset<B: Backend>(native: &mut B, entry: &Entry) -> Result<()> {
    // No EL2, PMU or host topology belongs in the guest profile.
    for (register, mask, value) in [
        (0xc038, 0xf << 56, None),
        (0xc028, 0xf << 8, None),
        (0xc005, u64::MAX, Some(0x8000_0000)),
    ] {
        let want = value.unwrap_or(native.system(register)? & !mask);
        if native.system(register)? != want {
            native.set_system(register, want)?;
        }
        if native.system(register)? != want {
            return Err(format!("PV CPU feature {register:#x} readback"));
        }
    }
    for register in 0..32 {
        native.set_core(register, 0)?;
    }
    native.set_core(0, entry.1)?;
    native.set_core(32, entry.0)?;
    native.set_core(PSTATE, 0x3c5)?;
    for (register, value) in [(0xc080, 0x30d0_0800), (0xc708, 0), (0xdf19, 0)] {
        native.set_system(register, value)?;
    }
    Ok(())
}
impl<B: Backend> Machine<B> {
    /// Shared PIC publications are x86-only; ARM reservation boundaries stay separate.
    pub(super) fn consume_irq_update(&mut self) -> Result<()> {
        Ok(())
    }

    /// Whether the guest takes a deferred interrupt at the yield it stopped
    /// at: one is waiting, and the guest unmasked interrupts to yield.
    pub(super) fn takes_deferred(&mut self) -> Result<bool> {
        Ok(self.state.devices.deferred() && self.native.core(PSTATE)? & PSTATE_I == 0)
    }

    /// A semantic guest rendezvous invalidates software exclusive reservations.
    pub(super) fn boundary(&mut self) -> Result<()> {
        let epoch = self
            .page
            .word(EXCLUSIVE_EPOCH)
            .checked_add(1)
            .ok_or("PV exclusive epoch overflow")?;
        self.page.set_word(EXCLUSIVE_EPOCH, epoch);
        if self.native.core(PSTATE)? & 15 == 0 {
            self.native.set_system(TPIDRRO, epoch)?;
        }
        Ok(())
    }
    fn irq(&mut self, number: u32, level: bool) -> Result<()> {
        if !level {
            self.state.devices.deferred.remove(&number);
            // A line goes high only together with its `asserted` entry, so a
            // line without one is already low and needs no hypervisor call.
            if self.state.devices.asserted.remove(&number) {
                self.native.irq(number, false)?;
                self.record_native(b'j', 0, number.into(), 0);
            }
            return Ok(());
        }
        if self.state.devices.asserted.contains(&number) {
            return Ok(());
        }
        if !self.admits()? {
            self.state.devices.deferred.insert(number);
            return Ok(());
        }
        self.state.devices.deferred.remove(&number);
        self.native.irq(number, true)?;
        self.record_native(b'I', 0, number.into(), 0);
        self.state.devices.asserted.insert(number);
        Ok(())
    }
    /// Admit one unmasked IRQ source at a rendezvous; a second host-pending
    /// source must not skid into a later guest instruction based on host timing.
    fn admits(&mut self) -> Result<bool> {
        let devices = &self.state.devices;
        Ok(devices.asserted.is_empty()
            && devices.pulsed.is_empty()
            && self.native.core(PSTATE)? & PSTATE_I == 0)
    }
    /// Virtio lines and the timer are edges. The guest's virtio handler
    /// neither reads the device's status nor acknowledges it, so the worker
    /// pulses the line (the interrupt controller keeps the edge pending) and
    /// acknowledges the device itself at the guest's next exit, where the
    /// handler's acknowledge used to arrive ([`Machine::acknowledge_pulsed`]).
    /// Until then the status stays set, and work the device completes before
    /// the guest has run is covered by the pending edge, as the asserted level
    /// covered it. The timer's handler writes nothing either (it arms the next
    /// deadline in the page), and its pulse is acknowledged the same way.
    fn edge(&mut self, number: u32, status: bool) -> Result<()> {
        if !status {
            self.state.devices.deferred.remove(&number);
            return Ok(());
        }
        if self.state.devices.pulsed.contains(&number) {
            return Ok(());
        }
        if !self.admits()? {
            self.state.devices.deferred.insert(number);
            return Ok(());
        }
        self.state.devices.deferred.remove(&number);
        self.native.irq(number, true)?;
        self.native.irq(number, false)?;
        self.record_native(b'I', 0, number.into(), 0);
        self.state.devices.pulsed.insert(number);
        Ok(())
    }
    /// The guest exited after taking its pulsed interrupts: acknowledge their
    /// devices here, as its handler's acknowledge write did.
    pub(super) fn acknowledge_pulsed(&mut self) {
        for number in std::mem::take(&mut self.state.devices.pulsed) {
            match number {
                CONSOLE => self
                    .state
                    .console
                    .acknowledge_interrupt(USED_RING_INTERRUPT),
                DISK => {
                    if let Some(block) = &mut self.block {
                        block.acknowledge_interrupt(USED_RING_INTERRUPT);
                    }
                }
                NET => {
                    if let Some(net) = &mut self.state.net {
                        net.acknowledge_interrupt(USED_RING_INTERRUPT);
                    }
                }
                TIMER => self.state.timer = false,
                _ => unreachable!("only virtio lines and the timer are pulsed"),
            }
        }
    }
    /// ARM asserts lines at rendezvous; nothing is injected at guest entry.
    /// The devices' register views are brought up to date for the guest's reads.
    pub(super) fn prepare(&mut self) -> Result<()> {
        // The registers a write to the device, a completed request, a
        // received frame or a restored state can change. The others never
        // change in a boot.
        use super::virtio::{
            DEVICE_FEATURES, INTERRUPT_STATUS, QUEUE_NUM_MAX, QUEUE_READY, STATUS,
        };
        const CHANGING: [u64; 5] = [
            DEVICE_FEATURES,
            QUEUE_NUM_MAX,
            QUEUE_READY,
            INTERRUPT_STATUS,
            STATUS,
        ];
        if let (Some(view), Some(net)) = (&self.net_view, &self.state.net) {
            for offset in CHANGING {
                view.set_register(offset as usize, net.read(offset, 4)?);
            }
        }
        if let (Some(view), Some(block)) = (&self.disk_view, &self.block) {
            for offset in CHANGING {
                view.set_register(offset as usize, block.read(offset)?);
            }
        }
        Ok(())
    }
    /// Give the guest a page to read the NIC's registers from, and one for
    /// the disk's, when the backend can map them: an interrupt's status read
    /// then costs no exit. Writes still arrive as MMIO, and so does every
    /// read where the backend cannot. A register a device refuses to read is
    /// zero there.
    pub(super) fn map_views(&mut self) -> Result<()> {
        fn filled(read: impl Fn(u64) -> Result<u32>) -> Result<Rc<Memory>> {
            let view = Rc::new(Memory::new(memory::GRANULE)?);
            for offset in (0..0x200u64).step_by(4) {
                view.set_register(offset as usize, read(offset).unwrap_or(0));
            }
            Ok(view)
        }
        if let Some(net) = &self.state.net {
            let view = filled(|offset| net.read(offset, 4))?;
            if self.native.view(super::NET_MMIO, view.clone())? {
                self.net_view = Some(view);
            }
        }
        if let Some(block) = &self.block {
            let view = filled(|offset| block.read(offset))?;
            if self.native.view(super::DISK_MMIO, view.clone())? {
                self.disk_view = Some(view);
            }
        }
        Ok(())
    }
    pub(super) fn lower(&mut self, number: u32) -> Result<()> {
        self.irq(number, false)
    }
    pub(super) fn interrupts(&mut self) -> Result<()> {
        if self.state.deadline.is_some_and(|d| d <= self.state.now) {
            self.state.deadline = None;
            self.page.set_word(super::TIMER_DEADLINE, 0);
            self.state.timer = true;
            self.edge(TIMER, true)?;
        }
        let uart = &self.state.devices.uart;
        self.irq(
            UART,
            uart[0x38 / 4] & 0x20 != 0 && uart[0x30 / 4] & 0x101 == 0x101,
        )?;
        self.edge(CONSOLE, self.state.console.irq())?;
        self.edge(DISK, self.block.as_ref().is_some_and(|block| block.irq()))?;
        self.edge(NET, self.state.net.as_ref().is_some_and(|net| net.irq()))?;
        // Only the timer or the UART can wait here when a source is admitted:
        // a virtio line with its status set was offered above, at this same
        // rendezvous, and stays deferred only when none is admitted. The
        // timer is pulsed, the UART asserted.
        if self.admits()? {
            if let Some(number) = self.state.devices.deferred.pop_first() {
                if number == TIMER {
                    self.edge(TIMER, true)?;
                } else {
                    self.native.irq(number, true)?;
                    self.record_native(b'I', 0, number.into(), 0);
                    self.state.devices.asserted.insert(number);
                }
            }
        }
        Ok(())
    }
    fn uart(&mut self, offset: u64, width: u8, write: bool, value: u64) -> Result<Option<u64>> {
        if !matches!(width, 1 | 2 | 4) || !offset.is_multiple_of(4) {
            return Err("PV PL011 access width/alignment".into());
        }
        if write {
            match offset {
                0 => self.console_byte(value as u8),
                4 | 0x44 | 0x48 => (),
                0x24..=0x38 => self.state.devices.uart[offset as usize / 4] = value as u32,
                _ => return Err(format!("PV PL011 write {offset:#x}")),
            }
            return Ok(None);
        }
        let uart = &self.state.devices.uart;
        Ok(Some(match offset {
            0 | 4 | 0x44 | 0x48 => 0,
            0x18 => 0x90,
            0x24..=0x38 => uart[offset as usize / 4] as u64,
            0x3c => 0x20,
            0x40 => {
                if uart[14] & 0x20 != 0 && uart[12] & 0x101 == 0x101 {
                    0x20
                } else {
                    0
                }
            }
            0xfe0 => 0x11,
            0xfe4 => 0x10,
            0xfe8 => 0x14,
            0xfec => 0,
            0xff0 => 0x0d,
            0xff4 => 0xf0,
            0xff8 => 5,
            0xffc => 0xb1,
            _ => return Err(format!("PV PL011 read {offset:#x}")),
        }))
    }
    /// Check host-counter isolation and absorb backend maintenance exits.
    /// Returns true when the exit was maintenance, not a guest rendezvous.
    pub(super) fn maintenance(&mut self, _exit: &Exit) -> Result<bool> {
        if self.native.system(CNTV_CTL)? & 1 != 0
            || self.state.ready && self.native.system(CNTKCTL)? != 0
        {
            return Err("PV guest enabled host counter/timer".into());
        }
        if matches!(_exit, Exit::Call) && self.coverage_call()? {
            self.native.complete(None)?;
            return Ok(true);
        }
        #[cfg(target_os = "macos")]
        if matches!(
            _exit,
            Exit::System {
                register: 0x809c | 0x8084,
                write: true,
                value: 0
            }
        ) {
            self.native.complete(None)?;
            return Ok(true);
        }
        Ok(false)
    }
    /// Take a translator coverage hypercall ([`coverage`]), if this is one. A
    /// report answers nothing, and the guest is stopped where its clock is.
    fn coverage_call(&mut self) -> Result<bool> {
        match self.native.core(0)? {
            coverage::QUERY => {
                let recording = u64::from(self.coverage.recording);
                self.native.set_core(0, recording)?;
            }
            coverage::BLOCK => {
                let meta = self.native.core(3)?;
                self.coverage.block(CoverageBlock {
                    module_hash: self.native.core(1)?,
                    file_offset: self.native.core(2)?,
                    flags: meta as u32,
                    count: (meta >> 32) as u16,
                    at_ns: self.page.word(LAST),
                });
            }
            coverage::MODULE => {
                let hash = self.native.core(1)?;
                let meta = self.native.core(2)?;
                let mut name = Vec::with_capacity(40);
                for register in 3..8 {
                    name.extend_from_slice(&self.native.core(register)?.to_le_bytes());
                }
                name.truncate((meta >> 8) as usize);
                let name = String::from_utf8_lossy(&name).into_owned();
                self.coverage.module(hash, meta as u8 as u32, name);
            }
            _ => return Ok(false),
        }
        Ok(true)
    }
    /// Event registers beyond the shared ABI are not defined on ARM.
    pub(super) fn event_register(&mut self, _offset: u64, _value: u64) -> Result<bool> {
        Err("PV unknown clockevent register".into())
    }
    pub(super) fn platform(&mut self, exit: Exit, _upto: u64) -> Result<Effect> {
        let mut effect = Effect::default();
        match exit {
            Exit::Mmio {
                address,
                width,
                write,
                value,
            } => match address {
                UART_MMIO..=UART_END => {
                    effect.response = self.uart(address - UART_MMIO, width, write, value)?
                }
                _ => return Err(format!("PV unmapped MMIO {address:#x}")),
            },
            #[cfg(any(target_os = "macos", test))]
            Exit::Wait { event } => {
                if !event {
                    if !self.state.ready {
                        return Err("PV WFI before handshake".into());
                    }
                    effect.idle = true;
                }
            }
            Exit::Call => {
                let function = self.native.core(0)?;
                let value = match function {
                    0x8400_0000 | 0x8400_0006 => 2,
                    // SYSTEM_OFF; the patched kernel's halt also arrives here.
                    0x8400_0008 => {
                        effect.terminal = Some(Stop::PoweredOff);
                        0
                    }
                    // SYSTEM_RESET: a deliberate reboot or a panic restart.
                    // The worker never resets itself; the boot ends here.
                    0x8400_0009 => {
                        effect.terminal = Some(Stop::Reset);
                        0
                    }
                    _ => u64::MAX,
                };
                self.native.set_core(0, value)?;
                for register in 1..4 {
                    self.native.set_core(register, 0)?;
                }
            }
            #[cfg(target_os = "macos")]
            Exit::System { register, .. } => {
                return Err(format!("PV unsupported system register {register:#x}"));
            }
            Exit::Interrupted => unreachable!(),
        }
        Ok(effect)
    }
}

#[cfg(test)]
mod tests;

// Closed persisted record: exhaustive destructuring prevents silently omitting new fields.
impl seedbox_machine::snapshot::Record for Devices {
    const MIN: u64 = <BTreeSet<u32> as seedbox_machine::snapshot::Record>::MIN
        + <BTreeSet<u32> as seedbox_machine::snapshot::Record>::MIN
        + <BTreeSet<u32> as seedbox_machine::snapshot::Record>::MIN
        + <[u32; 16] as seedbox_machine::snapshot::Record>::MIN;
    fn encode<W: std::io::Write>(
        &self,
        w: &mut seedbox_machine::snapshot::Writer<'_, W>,
    ) -> seedbox_machine::snapshot::Result<()> {
        let Self {
            deferred,
            asserted,
            pulsed,
            uart,
        } = self;
        deferred.encode(w)?;
        asserted.encode(w)?;
        pulsed.encode(w)?;
        uart.encode(w)?;
        Ok(())
    }
    fn decode<R: std::io::Read>(
        r: &mut seedbox_machine::snapshot::Reader<'_, R>,
    ) -> seedbox_machine::snapshot::Result<Self> {
        Ok(Self {
            deferred: seedbox_machine::snapshot::Record::decode(r)?,
            asserted: seedbox_machine::snapshot::Record::decode(r)?,
            pulsed: seedbox_machine::snapshot::Record::decode(r)?,
            uart: seedbox_machine::snapshot::Record::decode(r)?,
        })
    }
}

impl Devices {
    pub(super) fn validate_snapshot(&self) -> Result<()> {
        // Sets are strictly ordered during closed decoding; interrupt inventory
        // and native GIC acceptance remain actual native restore checks.
        Ok(())
    }
}
