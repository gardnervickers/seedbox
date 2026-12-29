//! Private process protocol. No world scheduling or worker-local semantic state.
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use std::io::{Read, Write};
use std::path::PathBuf;

pub(super) type Result<T> = std::result::Result<T, String>;
pub(super) const MAX_MESSAGE: usize = 8 << 20;
pub(super) use super::policy::BootPolicy;
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct NativeEvidence {
    pub parts: Vec<(String, String)>,
    pub regions: Vec<(u64, u64)>,
    pub page_bytes: u64,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct BootWitness {
    pub mark: Option<u8>,
    pub boot: u64,
    pub initial: [u8; 32],
}
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct NativeExecution {
    pub chain: [u8; 32],
    pub pending: Vec<u8>,
}
#[derive(Serialize, Deserialize)]
pub(super) enum Request {
    /// The first request on the pipes: map the client's shared region (see
    /// [`super::shm`]), whose rings then carry every later message.
    Attach {
        capacity: u64,
    },
    /// Read the kernel, map the initrd and copy both into new guest RAM of
    /// this size: the part of a boot that depends on none of its seed,
    /// command line or devices. Answered with [`Response::Loaded`]; the
    /// worker's one `Boot` starts from it.
    Load {
        memory_bytes: u64,
        layout_version: u32,
        kernel: PathBuf,
        /// The initrd is these files one after another: a boot archive's
        /// segments, or one whole archive.
        initrd: Vec<PathBuf>,
    },
    Boot {
        /// Required structural resource contract; old fixed-size workers cannot acknowledge it.
        witness: Box<BootWitness>,
        /// Restore into a newly staged worker after validating the native file.
        restore: Option<PathBuf>,
        command_line: String,
        seed: u64,
        now: u64,
        disk: Option<BootDisk>,
        /// The NIC's MAC address; `None` maps no NIC and announces none.
        network: Option<[u8; 6]>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        policy: Box<Option<BootPolicy>>,
        /// Device faults and holds this boot starts with; ignored on restore,
        /// whose image carries its own.
        #[serde(default, skip_serializing_if = "BootFaults::is_empty")]
        faults: Box<BootFaults>,
    },
    /// Followed by a host frames trailer with `frames` records
    /// ([`super::wire::send_frames`]), admitted in order at `now`.
    Run {
        now: u64,
        upto: u64,
        syscall_cost_ns: u64,
        shutdown: bool,
        lifecycle: Vec<u8>,
        frames: u64,
        /// Declared breakpoint names, ascending. A guest write of one of
        /// these stops the run with [`Stop::Break`]; any other returns at once.
        breaks: Vec<String>,
        /// The client took ResumeBreak since the last run: a held disk
        /// request continues at the start of this run, budget or not.
        resume: bool,
        /// A timed run: the times of the last frames of the trailer, one
        /// each, ascending, after `now` and before `upto`. Each is delivered
        /// at its time, as a run ending there and the next run starting
        /// there with it would deliver it, and the run goes on across a
        /// block whose wake comes first.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timed: Option<Vec<u64>>,
    },
    ExecutionEvidence,
    Capture(PathBuf),
    /// Read actual stopped CPU/device/RAM state; page records go to this new
    /// caller-owned file, not the bounded JSON response. Never executes/flushes.
    Evidence {
        pages: PathBuf,
    },
    /// Write the stopped disk's encoded overlays (both layers, unchanged) to a
    /// new file. Allowed after the guest ended its boot; it never flushes or
    /// discards, and leaves the boot-end policy to the client.
    ExportDisk(PathBuf),
    /// Digest the stopped disk as [`seedbox_machine::machine::disk::Store::state_digest`]
    /// does with this torn-write setting; answered with [`Response::DiskDigest`].
    /// Like `ExportDisk` it never flushes or discards.
    DiskDigest {
        torn: bool,
    },
    /// Read strictly observational disk telemetry from the stopped worker.
    /// Answered with [`Response::DiskTelemetry`]. Never flushes or executes.
    InspectDisk,
    /// Change the stopped boot's device faults; answered with [`Response::Faults`].
    Fault(FaultChange),
    /// Keep the stopped machine in the worker's memory as a retained
    /// snapshot, which shares its unchanged RAM pages with those already
    /// there. Answered with [`Response::Snapshotted`], or with
    /// [`Response::Full`] if the snapshots would then hold more than `limit`
    /// bytes of RAM pages.
    Snapshot {
        limit: u64,
        /// Also compare all of RAM with the snapshot, failing if a write
        /// escaped tracking.
        verify: bool,
    },
    /// Make the machine the one a retained snapshot was taken from, whatever
    /// it has done since; answered with [`Response::Rewound`].
    Rewind {
        id: u64,
        /// Also compare all of RAM with the snapshot afterwards.
        verify: bool,
    },
    /// Forget a retained snapshot; answered with [`Response::Released`].
    Release(u64),
    /// Write a retained snapshot to a new file, byte for byte what
    /// [`Request::Capture`] would have written when it was taken; answered
    /// with [`Response::Exported`].
    Export {
        id: u64,
        path: PathBuf,
    },
    /// Have the guest report the application code it runs ([`super::coverage`]);
    /// it asks before its first block. Answered with [`Response::Coverage`].
    RecordCoverage,
    /// Write what the guest reported since the last of these requests, its
    /// boot or a rewind to `out`; answered with [`Response::Coverage`].
    TakeCoverage {
        out: PathBuf,
    },
}
/// The device faults a boot starts with. Streams draw on `boot`, the
/// physical boot ordinal; counts start at zero, holds at their `seen`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct BootFaults {
    pub boot: u64,
    pub installed: Vec<InstalledFault>,
    pub holds: Vec<seedbox_machine::machine::disk::fault::Hold>,
}
impl BootFaults {
    pub(super) fn is_empty(&self) -> bool {
        self.installed.is_empty() && self.holds.is_empty()
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct InstalledFault {
    pub id: u64,
    pub seed: u64,
    pub fault: seedbox_machine::pv::DeviceFault,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) enum FaultChange {
    Install(InstalledFault),
    Heal(u64),
    Hold(seedbox_machine::machine::disk::fault::Hold),
    /// Report without a change.
    Report,
}
/// This boot's counts for each installed disk fault, the remaining holds,
/// and the counts of a fault just healed.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct FaultReport {
    pub counts: Vec<(u64, seedbox_machine::pv::FaultCounts)>,
    pub holds: Vec<seedbox_machine::machine::disk::fault::Hold>,
    pub healed: Option<seedbox_machine::pv::FaultCounts>,
}
/// The one block device of a boot, owned by the worker until the boot ends.
// Files keep multi-megabyte disks out of JSON frames; the client keeps the
// base and boot-end policy, so the worker only needs these inputs.
#[derive(Serialize, Deserialize)]
pub(super) struct BootDisk {
    /// Capacity in 512-byte sectors; a base file is exactly this long.
    pub(super) sectors: u64,
    /// Owned immutable base image; `None` is a zero base.
    pub(super) base: Option<PathBuf>,
    /// Encoded overlays over that base; `None` is empty layers.
    pub(super) overlay: Option<PathBuf>,
    /// The overlays are an ended boot's export, from before its boot-end
    /// loss: apply this loss to them first.
    pub(super) loss: Option<DiskLoss>,
}
/// A boot-end loss the client decided, for the next boot's worker to apply to
/// the ended boot's exported overlays.
#[derive(Clone, Serialize, Deserialize)]
pub(super) struct DiskLoss {
    /// The unflushed sectors that survived, ascending; the others were lost.
    pub(super) survivors: Vec<u64>,
    /// How many unflushed sectors were lost, which the worker checks.
    pub(super) lost: u64,
}
#[derive(Debug, Serialize, Deserialize)]
pub(super) enum Response {
    Attached,
    Loaded,
    /// The booted machine's resources, the size it was loaded with included.
    Ready {
        witness: BootWitness,
        memory_bytes: u64,
        layout_version: u32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        policy: Option<BootPolicy>,
    },
    /// Followed by a guest writes trailer with `writes` records
    /// ([`super::wire::send_writes`]) in emission order.
    Stopped {
        time: u64,
        stop: Stop,
        writes: u64,
        /// How many of the run's timed frames the guest was given, in order.
        #[serde(default, skip_serializing_if = "is_zero")]
        taken: u64,
    },
    ExecutionEvidence(NativeExecution),
    Captured,
    Exported,
    DiskDigest(String),
    DiskTelemetry(Option<seedbox_machine::machine::DiskTelemetry>),
    Evidence(NativeEvidence),
    Faults(FaultReport),
    /// Retained snapshot `id` copied `pages` RAM pages; the worker's
    /// snapshots together now hold `held` bytes of RAM pages.
    Snapshotted {
        id: u64,
        pages: u64,
        held: u64,
    },
    /// No snapshot was kept: with it the worker's snapshots, which hold
    /// `held` bytes of RAM pages, would exceed the request's limit.
    Full {
        held: u64,
    },
    /// The rewind rewrote `pages` RAM pages.
    Rewound {
        pages: u64,
    },
    Released,
    Coverage,
    Error(String),
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) enum Stop {
    Horizon,
    /// The guest wrote this declared breakpoint name. Its write has completed
    /// and the run stopped at it; the client holds the machine.
    Break(String),
    Blocked(Option<u64>),
    /// The guest powered off or permanently halted.
    PoweredOff,
    /// The guest requested an architectural reset after its ready handshake:
    /// a deliberate reboot or a panic restart. The worker never resets itself.
    Reset,
    /// A guest disk request reached this hold's `nth` and is held unwritten.
    /// The run stopped at it; the client holds the machine until it takes
    /// ResumeBreak, and the run that carries that release continues the
    /// request before the guest runs.
    Held(seedbox_machine::machine::disk::fault::Hold),
}

/// Accept only a stopped worker that acknowledged this exact resource layout.
// Echoed resource, layout, policy and witness fields detect an incompatible
// worker structurally, without provenance gates.
// Also compiled into the worker, where only the client performs this check.
#[cfg_attr(not(test), allow(dead_code))]
pub(super) fn ready(
    response: Response,
    expected: u64,
    expected_policy: Option<&BootPolicy>,
    expected_witness: &BootWitness,
) -> Result<()> {
    match response {
        Response::Ready {
            witness,
            memory_bytes,
            layout_version,
            policy,
        } if memory_bytes == expected
            && layout_version == super::boot::LAYOUT_VERSION
            && policy.as_ref() == expected_policy
            && &witness == expected_witness =>
        {
            Ok(())
        }
        _ => Err("PV worker resource acknowledgement mismatch".into()),
    }
}

pub(super) fn send(out: &mut impl Write, value: &impl Serialize) -> Result<()> {
    let bytes = serde_json::to_vec(value).map_err(|e| format!("PV encode: {e}"))?;
    if bytes.len() > MAX_MESSAGE {
        return Err("PV protocol message too large".into());
    }
    out.write_all(&(bytes.len() as u32).to_le_bytes())
        .and_then(|_| out.write_all(&bytes))
        .and_then(|_| out.flush())
        .map_err(|e| format!("PV protocol write: {e}"))
}
pub(super) fn header_length(length: [u8; 4]) -> Result<usize> {
    let length = u32::from_le_bytes(length) as usize;
    if length > MAX_MESSAGE {
        return Err("PV protocol message too large".into());
    }
    Ok(length)
}
pub(super) fn receive<T: DeserializeOwned>(input: &mut impl Read) -> Result<Option<T>> {
    let mut length = [0; 4];
    match input.read(&mut length[..1]) {
        Ok(0) => return Ok(None),
        Ok(_) => (),
        Err(e) => return Err(format!("PV protocol read: {e}")),
    }
    input
        .read_exact(&mut length[1..])
        .map_err(|e| format!("PV protocol header: {e}"))?;
    let length = header_length(length)?;
    let mut bytes = vec![0; length];
    input
        .read_exact(&mut bytes)
        .map_err(|e| format!("PV protocol body: {e}"))?;
    serde_json::from_slice(&bytes)
        .map(Some)
        .map_err(|e| format!("PV protocol decode: {e}"))
}
#[cfg(test)]
mod tests;

fn is_zero(value: &u64) -> bool {
    *value == 0
}
