//! Machine execution, lifecycle, and snapshot contracts.

use crate::{clock::Clock, execution::ExecutionConfig, rng::RngStream};

/// A file, or a kind of mapping without one, that a guest ran code from.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct CoverageModule {
    /// Derived from the file's name and size and `exec_file`, so it is the
    /// same on every machine and in every run.
    pub hash: u64,
    pub name: String,
    /// The file the process was started from, not a library.
    pub exec_file: bool,
    pub vdso: bool,
    pub boot_file: bool,
}

/// A block of application code the first time a boot ran it. `file_offset` is `(pc - vm_start) + (vm_pgoff << 12)`, invariant to ASLR
/// and machine reboots for file-backed mappings.
#[derive(
    Clone,
    Copy,
    Debug,
    Default,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    serde::Serialize,
    serde::Deserialize,
)]
pub struct CoverageBlock {
    pub module_hash: u64,
    pub file_offset: u64,
    /// The module's kind: 1 for `exec_file`, 2 for `vdso`, 4 for `boot_file`.
    pub flags: u32,
    /// Its instructions.
    pub count: u16,
    /// The machine's simulated time when it was compiled.
    pub at_ns: u64,
}

impl CoverageBlock {
    pub fn in_exec_file(&self) -> bool {
        self.flags & 1 != 0
    }
}

/// One observed pre-flush disk epoch recorded strictly observationally.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct DiskEpochRecord {
    pub flush_ordinal: u64,
    pub writes_before_flush: u64,
    pub dirty_sectors_before_flush: u64,
}

/// Strictly observational disk telemetry queried at a stopped barrier.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct DiskTelemetry {
    pub total_reads: u64,
    pub total_writes: u64,
    pub total_flushes: u64,
    pub current_unflushed_sectors: u64,
    pub durable_digest: Option<String>,
    pub recent_epochs: Vec<DiskEpochRecord>,
}

/// The application code a machine ran, from [`Machine::take_coverage`].
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct BlockCoverage {
    pub modules: Vec<CoverageModule>,
    pub blocks: Vec<CoverageBlock>,
}

impl BlockCoverage {
    /// Add a later batch, keeping the first report of each module and block.
    pub fn merge(&mut self, other: Self) {
        let known: std::collections::BTreeSet<_> = self.modules.iter().map(|m| m.hash).collect();
        let seen: std::collections::BTreeSet<_> = self
            .blocks
            .iter()
            .map(|b| (b.module_hash, b.file_offset))
            .collect();
        self.modules.extend(
            other
                .modules
                .into_iter()
                .filter(|m| !known.contains(&m.hash)),
        );
        self.blocks.extend(
            other
                .blocks
                .into_iter()
                .filter(|b| !seen.contains(&(b.module_hash, b.file_offset))),
        );
    }
}

/// Dependencies supplied for one stopped execution interval.
/// `worker` is the host execution context of the thread that steps the
/// Driver; clock and RNG belong to the driver. The execution rate is a copied driver-owned setting. The clock
/// reads this machine's time base, which the Driver maps to simulation time;
/// the mapping itself is never exposed to or captured by the machine.
/// The RNG cursor follows the machine, independently of the host context.
pub struct RunContext<'a, C> {
    pub worker: &'a mut C,
    pub clock: &'a dyn Clock,
    pub rng: &'a mut dyn RngStream,
    /// CPU-work pricing for this run, independent of clocks and idle time.
    /// Already-charged partial work retains its earlier price. The configured
    /// rate belongs to the caller; snapshots retain work progress and charge
    /// caches, not authority over this external setting.
    pub execution: ExecutionConfig,
    pub inbox: crate::pv::Inbox<'a>,
    pub outbox: crate::pv::Outbox<'a>,
}

#[cfg(unix)]
pub mod assets;
// Canonical sector storage shared by the backend adapters.
#[cfg_attr(not(test), allow(dead_code))]
pub mod disk;

mod evidence;
pub use evidence::{
    combined_digest, hex, is_sha256_hex, EvidenceDisposition, RamRegion, StateEvidence,
};
pub mod execution_evidence;
pub use execution_evidence::ExecutionEvidence;

/// A position in nanoseconds. The boundary that carries it fixes its time
/// domain: Driver APIs, events and host inputs use simulation time; values
/// crossing [`Machine::run`] (its bound, clock, inputs, outputs and returned
/// stop) use that machine's time base. One type serves both domains.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Timestamp(u64);

impl Timestamp {
    /// Construct a timestamp in nanoseconds of the carrying boundary's domain.
    pub const fn from_nanos(nanos: u64) -> Self {
        Self(nanos)
    }

    /// Return the timestamp in nanoseconds of the carrying boundary's domain.
    pub const fn as_nanos(self) -> u64 {
        self.0
    }
}
impl crate::snapshot::Record for Timestamp {
    const MIN: u64 = 8;
    fn encode<W: std::io::Write>(
        &self,
        w: &mut crate::snapshot::Writer<'_, W>,
    ) -> crate::snapshot::Result<()> {
        w.u64(self.0)
    }
    fn decode<R: std::io::Read>(
        r: &mut crate::snapshot::Reader<'_, R>,
    ) -> crate::snapshot::Result<Self> {
        Ok(Self(r.u64()?))
    }
}

/// Execution that can overlap another machine on the same caller thread.
pub trait SplitRun<C, E> {
    /// Start a stopped machine. `Some` completes synchronously. After `None`
    /// only readiness checks and one finish with the same run context are valid.
    fn start(
        &mut self,
        context: &mut RunContext<'_, C>,
        upto: Timestamp,
    ) -> Result<Option<StopReason>, E>;

    /// Poll the transport. Once ready, finish consumes the stop or reports
    /// the transport failure. Polling never advances guest time.
    fn ready(&mut self) -> bool;

    /// Subscribe this run to one park on the shared reply doorbell. The
    /// returned descriptor remains live until finish and signals the VM
    /// process's exit.
    fn watch_reply(&mut self, _ticket: u64) -> Option<std::os::fd::RawFd> {
        None
    }

    /// Collect the run, waiting if necessary. An error ends the execution.
    fn finish(&mut self, context: &mut RunContext<'_, C>) -> Result<StopReason, E>;
}

pub trait Machine {
    /// Host resources of the executing thread required to run this machine. They contain
    /// no persistent simulation dependencies and need not implement Send.
    type Context;
    type Error;

    /// A self-contained capture of the manifest and machine-owned state.
    /// See [`Machine::snapshot`] for the capture and ownership guarantees.
    type Snapshot;

    /// Execute until `upto`, all work becomes blocked, or the machine exits.
    ///
    /// This call is synchronous: it returns with execution stopped. The machine
    /// retains its execution state for a later call; `context` supplies the
    /// host execution context and borrows driver-owned simulation
    /// dependencies for this call. The machine must not retain those borrows.
    /// Initialization, including boot entropy, occurs through this context on
    /// the first run after construction or reboot. Initialization may occur with
    /// zero execution budget, but must execute no program instructions.
    ///
    // Drift is a per-machine time base because it must scale a whole machine
    // (counters, timers, CPU) and be exact at barriers; changing only guest
    // clocks or one backend cannot do that.
    /// # Time and execution boundaries
    ///
    /// All timestamps (the clock, `upto`, input and output times and returned
    /// positions and deadlines) use this machine's time base, which the Driver
    /// maps to simulation time. A guest realtime step does not change it.
    /// The machine needs no knowledge of that mapping. Execution starts at the later of the machine's current execution position
    /// and the current simulation time supplied by its environment. The caller
    /// must provide `upto` at or after both. Execution must not expose effects
    /// beyond `upto`. Returned `reached` timestamps never move backwards or
    /// exceed `upto`.
    ///
    /// The caller may withhold execution while simulation time advances. On the
    /// next call, the machine adopts the later time without executing CPU work
    /// for the elapsed interval. Timers that became due during that interval
    /// become eligible for delivery at the adopted time, never retroactively at
    /// their original deadlines. Other newly delivered effects also belong to
    /// the adopted time or later. Adopting time does not advance the shared clock.
    ///
    /// With `upto` equal to the starting time, the machine may adopt time and
    /// make due wakeups visible, but must not execute program instructions.
    /// A runnable machine remains eligible for subsequent calls; no separate
    /// pause or resume operation is required. Due requests are accepted in FIFO
    /// order, including on zero-budget calls while execution is withheld or the
    /// machine has exited. An exited machine preserves its exit state and reason until
    /// a Reboot request is accepted; positive-budget execution requires a live
    /// machine. Invalid state remains an error. Lifecycle request acceptance
    /// executes no program instructions. Crash and Reboot discard old-boot work;
    /// repeated Reboot requests perform distinct resets. Reboot clears an
    /// earlier shutdown request; Shutdown after Reboot targets the new boot.
    ///
    /// A successful return describes an accepted simulation boundary, with no
    /// speculative state or effects exposed to the caller.
    /// A blocked machine may return without making progress.
    ///
    /// A machine that honours a timed inbox ([`Machine::timed_inbox`]) may
    /// be given frames dated inside its run ([`crate::pv::Inbox::with_timed`]).
    /// It delivers each at its own time `t` exactly as a run that ended at
    /// `t` (reaching it, or blocked earlier) followed by a run from `t`
    /// with that frame due would: delivering inside the run changes nothing
    /// else. It takes them in order with [`crate::pv::Inbox::take_timed`].
    /// It may end the run before any of them wherever it could end a run
    /// anyway (an exit, a breakpoint, a held disk request, a block); those
    /// it did not deliver stay with the caller, and the run stops no later
    /// than the first of them.
    ///
    /// A stop that delivers nothing leaves no trace: splitting one execution
    /// into different `run` calls gives the same machine. A call that ends at
    /// `upto` only because `upto` came first changes no guest-visible state,
    /// appends nothing to a witness, advances no reservation epoch, draws
    /// nothing, and leaves no trace of `upto` in the stopped machine; the
    /// next call that starts there, with nothing to deliver, adopts nothing.
    ///
    /// A machine reports [`StopReason::Blocked`] at the point where all its
    /// work becomes blocked, even when its deadline is at or before `upto`.
    /// It never runs its own deadline work past an idle point within one
    /// call: work that a wakeup at `t` starts is executed only by a call that
    /// starts at `t`, or by one during which the machine stayed runnable
    /// through `t`. Otherwise an input or stop the caller applies at `t`
    /// would come before that work in one schedule and after it in another.
    /// A run given a timed inbox is the one exception: it stands for the
    /// calls the caller would make from each frame time and each wake before
    /// `upto`, and may go on from a block at such a wake as a call starting
    /// there would. The caller applies nothing else inside that run.
    ///
    /// # Handling the result
    ///
    /// - [`StopReason::BoundaryReached`]: the machine reached `upto` and is
    ///   stopped. The caller should record that position, process events due at
    ///   that boundary in simulation order, and schedule another call when the
    ///   machine is allowed to execute further.
    /// - [`StopReason::Blocked`]: all work in the machine is blocked at `reached`.
    ///   The caller should record that position and stop scheduling execution
    ///   until an external stimulus arrives or the optional `deadline` becomes
    ///   due. Register that deadline as a possible wakeup; an external stimulus
    ///   may wake the machine earlier. With no deadline, wait for external
    ///   stimulus. Make the wakeup visible through the machine's environment
    ///   before calling `run` again. Do not busy-poll or treat blocking as exit.
    /// - [`StopReason::Exited`]: execution ended at `reached`. The caller should
    ///   record the position and exit reason, remove the machine from runnable
    ///   work. Zero-budget calls may still service lifecycle requests. Exiting does not by itself establish
    ///   whether the simulation's test passed or failed.
    ///
    /// These results describe this machine's progress. The caller must account
    /// for other machines and pending events before advancing shared simulation
    /// time; a returned position or wakeup deadline is not permission to skip
    /// intervening events.
    ///
    /// # Errors
    ///
    /// `Err` indicates that the machine could not execute according to this
    /// contract. Machine shutdown, program exit, and machine crash
    /// are represented by [`StopReason::Exited`] instead. An error does not
    /// promise rollback or a resumable state. The caller must stop scheduling
    /// the machine and propagate the failure rather than blindly retrying.
    ///
    // Requiring the caller's explicit Reboot keeps every new boot visible to
    // the caller, with no hidden reset or change to its boot accounting. A
    // halted CPU alone is not a portable power-off signal.
    /// A guest's own termination is a machine outcome, not a failure: guest
    /// power-off ends execution as [`ExitReason::Shutdown`], and a guest
    /// reset request, including the restart after a kernel panic, as
    /// [`ExitReason::Crashed`]. The machine never starts a new boot by itself;
    /// only an accepted Reboot request does. Initialization, simulator,
    /// hypervisor or protocol failures that prevent satisfying this contract
    /// are errors. An idle guest that can still be woken is `Blocked`. A direct
    /// OS halt is not required to signal power-off and may remain `Blocked`.
    fn run(
        &mut self,
        context: &mut RunContext<'_, Self::Context>,
        upto: Timestamp,
    ) -> Result<StopReason, Self::Error> {
        let run = self
            .split_run()
            .expect("machine implements run or split_run");
        match run.start(context, upto)? {
            Some(stop) => Ok(stop),
            None => run.finish(context),
        }
    }

    /// Whether the machine honours a timed inbox given through its run's
    /// context (see [`Machine::run`]). The default does not, and its runs
    /// are never given one.
    fn timed_inbox(&self) -> bool {
        false
    }

    /// The transport for a run that can stay in flight. Blocking implementations
    /// implement `run` and keep the default here.
    fn split_run(&mut self) -> Option<&mut dyn SplitRun<Self::Context, Self::Error>> {
        None
    }

    /// Capture the stopped machine without advancing execution.
    ///
    /// # Capture point
    ///
    /// Capture is synchronous and requires a valid, stopped machine: either its
    /// initial state before execution or an accepted boundary returned by
    /// [`Machine::run`]. All captured state must describe that same boundary;
    /// speculative state must not be captured.
    /// The caller must prevent concurrent delivery of external inputs during
    /// capture.
    ///
    /// # Contents and ownership
    ///
    /// The snapshot contains the machine manifest and all machine-owned state
    /// needed to reconstruct the captured machine. This includes its execution
    /// position, runnable/blocked/exited status, pending operations, timers,
    /// disk state (both durable and volatile), pending lifecycle transitions,
    /// and all remaining execution state needed to resume from the capture point.
    ///
    /// Host resources and dependencies supplied through [`RunContext`] are not
    /// captured as configuration authority. Execution progress and already-charged
    /// work caches are captured; the caller supplies the matching execution
    /// configuration again at restore. RNG continuation belongs
    /// to the driver. Shared simulation time, the external network, and other
    /// machines are not owned by this snapshot. Reproducing a whole simulation requires the caller
    /// to capture and restore that environment consistently as well.
    ///
    /// The returned snapshot must remain valid and unchanged if the source
    /// machine continues running or is destroyed. The snapshot must retain
    /// access to all required data independently of the source machine's live
    /// resources.
    ///
    /// # Effect on the machine
    ///
    /// Capturing must preserve future simulation behavior: it must not execute
    /// machine work, advance time, consume randomness, deliver external effects,
    /// or change which disk writes are durable. The machine remains stopped
    /// in the same lifecycle state.
    ///
    /// # Errors
    ///
    /// `Err` returns no usable snapshot and must leave a valid source machine's
    /// simulation state unchanged. The caller may continue using that machine
    /// or retry capture after addressing the failure. A machine left in an
    /// invalid state by an earlier execution error must reject capture; calling
    /// `snapshot` does not recover it.
    fn snapshot(&mut self) -> Result<Self::Snapshot, Self::Error>;

    /// Read actual stopped state of the live or most recently ended boot.
    ///
    /// Requires a valid stopped machine, including after normal termination.
    /// This must not execute instructions, adopt time, consume RNG, drain
    /// outputs, deliver inputs, or change disk durability. Reading evidence
    /// never recovers a machine invalidated by a prior execution error.
    /// Ended evidence is captured before native teardown and disk loss; its
    /// pages and any unpublished boot-end evidence are snapshot state.
    ///
    /// `None` means evidence is unavailable (not configured, unsupported, or
    /// never booted). It is not successful full-state evidence: a caller
    /// requiring full state must fail, naming the machine and whether it has
    /// booted and whether capture was configured. Backend errors add context
    /// when a configured capture fails. Digests of snapshots are not evidence.
    // Evidence needs a stopped mutable backend transport,
    // but exposing arbitrary mutable machine access would permit execution.
    fn state_evidence(&mut self) -> Result<Option<StateEvidence>, Self::Error> {
        Ok(None)
    }

    /// Read the actual stopped native interaction witness, independently of
    /// optional full-RAM diagnostics. Getter observation has no execution,
    /// RNG/time, output-drain, timer or disk-durability effects. Retain actual
    /// ended evidence before loss/close and across source-free continuation;
    /// current surviving disk is separate from cached pre-loss native witness.
    /// `None` is no native boot ever observed (or unsupported generic Machine),
    /// never a successful substitute for a required native witness. Read errors
    /// are errors, not cached success. Never reset history merely on restore.
    // One specific stopped read avoids a general inspection
    // framework or forcing RAM collection while full-state mode is disabled.
    fn execution_evidence(&mut self) -> Result<Option<ExecutionEvidence>, Self::Error> {
        Ok(None)
    }

    /// Take the final counts of the fault `id` healed by an accepted
    /// [`crate::pv::Request::HealFault`]: requests it matched and acted on,
    /// over every boot it applied to. A stopped read with no execution or
    /// time effects; the counts are returned once. `None` means the machine
    /// keeps no counts for that fault (or carries no device faults).
    // Counts are read once at the heal's settlement, in the same barrier as
    // its admission run, rather than streamed as outputs: a settlement must
    // not wait for a later commit.
    fn take_fault_counts(
        &mut self,
        _id: u64,
    ) -> Result<Option<crate::pv::FaultCounts>, Self::Error> {
        Ok(None)
    }

    /// The application code run since this was last called, across boots;
    /// `None` if this machine does not record it. Runs no guest code and
    /// changes nothing a run or its evidence can show.
    fn take_coverage(&mut self) -> Result<Option<BlockCoverage>, Self::Error> {
        Ok(None)
    }

    /// Read-only disk epoch telemetry at a stopped barrier; `None` if this
    /// machine has no disk or does not report telemetry.
    fn disk_telemetry(&mut self) -> Result<Option<DiskTelemetry>, Self::Error> {
        Ok(None)
    }

    /// Preview `(mode, lost_sectors, surviving_state_digest)` for each crash
    /// mode against this machine's stopped or just-crashed disk store without
    /// advancing execution, drawing RNG, or mutating disk durability.
    #[allow(clippy::type_complexity)]
    fn preview_crash_modes(
        &mut self,
        _modes: &[crate::pv::CrashDiskMode],
    ) -> Result<Option<Vec<(crate::pv::CrashDiskMode, u64, String)>>, Self::Error> {
        Ok(None)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopReason {
    /// The machine reached the requested timestamp and is stopped.
    BoundaryReached,
    /// All work is blocked until an external stimulus or a timer wakeup.
    Blocked {
        /// The timestamp at which the machine became blocked.
        reached: Timestamp,
        /// The earliest timer wakeup, in the domain of the boundary reporting
        /// it. As returned by [`Machine::run`], it is strictly after `reached`
        /// in the machine's time base. A Driver projection into simulation time
        /// (`Barrier::stopped`) may equal `reached`: the earliest simulation
        /// nanosecond reaching a machine deadline can coincide with the one
        /// reaching the blocked position. This may be later than the requested
        /// execution boundary. External
        /// stimulus can wake the machine sooner. If `None`, only external
        /// stimulus can wake the machine.
        deadline: Option<Timestamp>,
    },
    /// The machine has exited. Zero-budget runs may accept lifecycle requests;
    /// execution requires an accepted Reboot request.
    Exited {
        /// Accepted boundary at which the exited state was observed.
        /// Later zero-budget observations may adopt a later boundary; callers
        /// retain the original exit occurrence separately.
        reached: Timestamp,
        /// The cause of machine termination, not a simulator failure.
        reason: ExitReason,
    },
}

/// Why execution of the machine ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExitReason {
    /// Shutdown without a program exit status. In a Machine exit this means
    /// the machine requested shutdown. A Driver result also uses this reason
    /// for a confirmed stop of its oracle application; that does not imply
    /// physical machine exit.
    Shutdown,
    /// The program defining the observed lifetime exited with this status.
    /// Machine::run uses this only when the machine also exits. A Driver
    /// result may instead report its oracle application's outcome while the
    /// corresponding machine remains alive.
    ProgramExit { code: i32 },
    /// A failure within the machine or an explicit crash ended execution,
    /// including a guest reset request (see [`Machine::run`]'s errors section).
    /// Failures of the simulator or host execution resources use `Machine::Error`.
    Crashed,
}
