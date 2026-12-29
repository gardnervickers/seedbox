//! Simulation driving, shared time, and barrier contracts.
//!
//! A driver owns scheduling and shared simulation time. Machines own execution
//! and report their progress; the driver coordinates that progress with timers
//! and external events to establish simulation-wide barriers.

use crate::{
    clock::{Clock, ClockRate, FixedClock, Projection, SimulationClock},
    definition::MachineDefinition,
    execution::ExecutionConfig,
    machine::{ExitReason, Machine, RunContext, StopReason, Timestamp},
    pv::{Inbox, Input, Outbox, Request, Response},
    rng::{RngStream, SeededRng, SimulationRng},
};
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    fmt,
    num::NonZeroU32,
    ops::ControlFlow,
    panic::{catch_unwind, AssertUnwindSafe},
    sync::Arc,
    time::{Duration, Instant},
};

mod admission;
pub use admission::{DueOutcome, PreparedInput, PreparedOutcome};
mod batch;
mod boot_end;
mod checkpoint;
mod evidence;
mod execution_evidence;
mod lanes;
mod round;
pub use crate::persistence::{CodecError, DecodeLimits, SnapshotReference};
pub use checkpoint::{Checkpoint, CheckpointMapError};
pub use execution_evidence::{ExecutionEvidenceRead, MachineCoverage};
mod control;
mod controller;
mod due;
// Public faults compile here, in the executing owner; compiling them in
// application or engine-core would duplicate Driver policy. This exports no
// scheduler, lifecycle or admission-state setters.
pub mod faults;
pub use controller::ControllerSetup;
mod event;
mod observation;
pub use observation::FlushResults;
mod input;
mod network;
#[cfg(test)]
mod network_test_frames;
pub(crate) use network::Network as NetworkState;
mod playback;
pub(crate) mod stops;
pub use event::{
    BreakEnd, Cause, Event, EventKind, FaultAction, FaultId, FaultOrigin, FaultRecord, FaultTarget,
    SettlementStatus, Transition,
};
pub use input::{
    Action, FaultHandle, HealTarget, InputKey, InputRejection, InvalidInputKey, RejectionReason,
    Target,
};
pub use network::{
    Connection, FrameFact, FrameFacts, FrameFate, InvalidNetworkConfig, LinkPolicy, NetworkConfig,
    NetworkFaultCounts, NetworkFaults, NetworkPair, NetworkPairCounts, NetworkPolicy,
    NetworkSettlement, NetworkSetup, QueueCounts, SelectionCounts, WorldFootprint, FRAME_HEAD,
};
/// Committed per-directed-pair network counters indexed by `(sender, receiver)`.
pub type NetworkPairCountMap = BTreeMap<(MachineId, MachineId), NetworkPairCounts>;
use playback::Playback;
pub use playback::{PlaybackRate, PlaybackStatus};
mod view;
pub use view::{MachineState, MachineView, WorldView};

#[cfg(test)]
use crate::pv::Output;

mod host;
use host::Host;

/// The spread of initial boots a world uses ([`Driver::stagger_boots`]).
// Machines started together (one orchestrator, one rack power-on) come up
// within tens of milliseconds of each other. 50 ms is far more than one
// network hop (1 ms by default), so boot order decides who speaks first, yet
// below the 100 ms ticks and second-scale timeouts of consensus systems and
// negligible against a run's length.
pub const BOOT_SPREAD: Duration = Duration::from_millis(50);

/// An insertion-ordered machine identity within one driver.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct MachineId(usize);
impl MachineId {
    /// The oracle is constructed first and retains this identity in checkpoints.
    pub const ORACLE: Self = Self(0);
    /// Construction order: the oracle, the initial machines, then each spawn.
    pub const fn index(self) -> usize {
        self.0
    }
    /// The machine constructed at `index`, for a test without a driver.
    #[cfg(feature = "test-support")]
    pub const fn at(index: usize) -> Self {
        Self(index)
    }
}

/// A spawned machine's definition, which the host prepared from the spec its
/// spawn requested.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpawnDefinition {
    /// The spawn's opaque spec, exactly as requested.
    pub spec: String,
    pub definition: MachineDefinition,
    /// Crashes and out-of-memory kills on this machine are not violations.
    pub allow_crashes: bool,
}

/// An admitted spawn whose definition the host has not provided yet. Its
/// identity is already reserved; the definition's name must be `name`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpawnRequest {
    pub machine: MachineId,
    pub name: String,
    pub spec: String,
}

/// One committed response, associated with the machine boot that emitted it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MachineResponse {
    pub machine: MachineId,
    pub boot: u64,
    pub at: Timestamp,
    pub payload: Response,
}

/// A committed simulation position. Zero-time action transitions advance the
/// boundary index without completing a quantum. Repeated observations and waits
/// preserve all three fields.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Position {
    pub boundary_index: u64,
    pub completed_quanta: u64,
    pub at: Timestamp,
}

struct Entry<M> {
    machine: Option<M>,
    rng: Option<SeededRng>,
    /// Committed boot, pause gate, execution setting and readiness, changed only
    /// through confirmed effects (`Control::admission`) and committed observations.
    lifecycle: crate::oracle::observation::State,
    /// Exact mapping from simulation time to this machine's time base.
    time: Projection,
    /// Last accepted execution position, in machine time.
    position: Timestamp,
    /// Pending timer of a Blocked stop, in machine time; re-converted to
    /// simulation time whenever the rate changes.
    timer: Option<Timestamp>,
    reached: Timestamp,
    /// Accepted run progress; physical exits are folded into `lifecycle` only
    /// when their round commits.
    stopped: StopReason,
    inbox: VecDeque<Input>,
    staged: Vec<MachineResponse>,
    /// Greatest ended ordinal accepted into retained staging/publication.
    /// None is distinct from logical boot zero; no unbounded boot registry.
    last_ended_published: Option<u64>,
    /// A staggered initial machine's boot time, until its first run: it
    /// waits, Blocked until then, and drops the frames arriving before it, as
    /// a machine that is not yet switched on would. Its first run, whenever
    /// it comes, ends this.
    powered_on_at: Option<Timestamp>,
    /// Strictly observational cumulative active CPU nanoseconds executed by
    /// this machine across committed runs. Never serialized or part of evidence.
    active_cpu_ns: u64,
    /// Strictly observational count of committed runs ending at `BoundaryReached`.
    boundary_hits: u64,
}

#[derive(Clone, Copy)]
enum DriverEvent {
    Pause(MachineId),
    Resume(MachineId),
    SetExecution {
        machine: MachineId,
        config: ExecutionConfig,
    },
    SetClockRate {
        machine: MachineId,
        rate: ClockRate,
    },
}

/// A fact awaiting its publication position. Service notices stay raw until
/// publication so that their order relative to Driver facts is preserved.
#[derive(Clone)]
enum Staged {
    Driver(Timestamp, EventKind),
    Notice(crate::oracle::service::Notice),
}

#[derive(Clone)]
enum Scheduled {
    Driver(DriverEvent),
    Control(control::Event),
    Input {
        id: MachineId,
        input: Input,
    },
    /// The engine's reply to a flush record, for one guest session of
    /// `boot`; a later boot's sessions are unrelated, so it is dropped once
    /// that boot ends.
    PropertyReply {
        machine: MachineId,
        boot: u64,
        session: NonZeroU32,
        payload: Vec<u8>,
    },
}

/// What a commit schedules because of one output or exit, held until the
/// whole commit has been processed and then queued in output order.
enum Consequence {
    Item(Timestamp, Box<Scheduled>),
    Plans(Timestamp, Vec<crate::oracle::service::Plan>),
}

impl<M> Entry<M> {
    /// Machine `id` joining at `at`, with the identity time mapping from there.
    fn new(id: MachineId, machine: M, seed: u64, at: Timestamp) -> Self {
        Self {
            machine: Some(machine),
            rng: Some(SeededRng::new(seed)),
            lifecycle: crate::oracle::observation::State::new(
                control::Control::source(id),
                0,
                at.as_nanos(),
                ExecutionConfig::default(),
            ),
            time: Projection::new(at.as_nanos()),
            position: at,
            timer: None,
            reached: at,
            stopped: StopReason::BoundaryReached,
            inbox: VecDeque::new(),
            staged: Vec::new(),
            last_ended_published: None,
            powered_on_at: None,
            active_cpu_ns: 0,
            boundary_hits: 0,
        }
    }

    /// Hold an untouched machine's first boot until `at`, after its addition.
    fn power_on_at(&mut self, id: MachineId, at: Timestamp) -> Result<(), ClockOverflow> {
        let timer = self.machine_time(id, at)?;
        self.stopped = StopReason::Blocked {
            reached: self.reached,
            deadline: Some(at),
        };
        self.timer = Some(timer);
        self.powered_on_at = Some(at);
        Ok(())
    }

    /// Whether a frame arriving for this machine at `at` is dropped instead
    /// of offered: its boot has exited, or it is not switched on until later.
    // The comparison is with the arrival, never with where a round ends: a
    // frame arriving after the boot time is offered whether or not the first
    // run has committed yet. A request or resume that boots the machine early
    // commits a run at its own barrier, which every schedule shares.
    fn drops_frame(&self, at: Timestamp) -> bool {
        self.powered_on_at.is_some_and(|on| at < on)
            || matches!(self.stopped, StopReason::Exited { .. })
    }

    /// Map a simulation time at or after the last rate change into machine time.
    fn machine_time(&self, id: MachineId, at: Timestamp) -> Result<Timestamp, ClockOverflow> {
        self.time
            .floor(at.as_nanos())
            .map(Timestamp::from_nanos)
            .map_err(|_| ClockOverflow(id))
    }

    /// Earliest simulation time at or after `not_before` whose machine time
    /// reaches `machine`; `None` when no representable simulation time does.
    fn simulation_time(&self, not_before: Timestamp, machine: Timestamp) -> Option<Timestamp> {
        self.time
            .deadline(not_before.as_nanos(), machine.as_nanos())
            .ok()
            .map(Timestamp::from_nanos)
    }

    /// The machine time a lane's run starting at simulation time `at` begins
    /// at. A blocked machine woken by its timer starts at the timer's
    /// deadline, which a fast clock can place before `at`'s own machine time,
    /// inside that simulation nanosecond: a run covering `at` would have
    /// taken the timer exactly at its deadline too (C3). A paused machine
    /// is not woken: it has no lane run, and a zero-budget admission run
    /// starts at `at`'s machine time (see `batch_views`).
    fn start_time(&self, id: MachineId, at: Timestamp) -> Result<Timestamp, ClockOverflow> {
        let start = self.machine_time(id, at)?;
        if self.lifecycle.paused() {
            return Ok(start);
        }
        Ok(match (self.stopped, self.timer) {
            (
                StopReason::Blocked {
                    deadline: Some(due),
                    ..
                },
                Some(timer),
            ) if due == at => timer.max(self.position).min(start),
            _ => start,
        })
    }

    /// Whether the machine is blocked on a timer whose deadline lies before
    /// the machine time of the simulation nanosecond it maps to. It runs from
    /// the deadline to that machine time before anything else due then.
    fn timer_inside(&self, id: MachineId) -> bool {
        match (self.stopped, self.timer) {
            (
                StopReason::Blocked {
                    deadline: Some(due),
                    ..
                },
                Some(timer),
            ) => self
                .machine_time(id, due)
                .is_ok_and(|start| timer.max(self.position) < start),
            _ => false,
        }
    }

    /// Whether the machine's next run would only continue from a barrier:
    /// it reached its bound there and nothing is delivered to it.
    fn continuing(&self) -> bool {
        matches!(self.stopped, StopReason::BoundaryReached)
            && self.timer.is_none()
            && self.inbox.is_empty()
    }

    /// The simulation time a run starting at `now` maps machine times from.
    /// A run that starts at a cut every schedule shares (a needed barrier, a
    /// wake, an input) maps from `now`. One that only continues from a
    /// barrier nothing needs maps from the nanosecond before, which a slow
    /// clock can map to the same machine nanosecond: never before the last
    /// rate change, nor before `limit`, the earliest time whose consequences,
    /// one floor later, the run can still commit in time.
    fn lower_for(&self, now: Timestamp, limit: Timestamp, needed: bool) -> Timestamp {
        if self.continuing() && !needed {
            let anchor = Timestamp::from_nanos(self.time.anchor());
            Timestamp::from_nanos(now.as_nanos().saturating_sub(1))
                .max(anchor)
                .max(limit)
                .min(now)
        } else {
            now
        }
    }

    /// The earliest simulation time the machine's next run can stamp: its
    /// next start, or the earliest time at or after its lower limit (see
    /// `lower_for`) that reaches that start's machine time.
    fn earliest(&self, id: MachineId, limit: Timestamp, needed: bool) -> Option<Timestamp> {
        let start = self.next()?;
        if !self.continuing() {
            return Some(start);
        }
        let lower = self.lower_for(start, limit, needed);
        Some(
            self.machine_time(id, start)
                .ok()
                .and_then(|machine| self.simulation_time(lower, machine))
                .map_or(start, |earliest| earliest.min(start)),
        )
    }

    fn next(&self) -> Option<Timestamp> {
        if self.lifecycle.paused() {
            return None;
        }
        match self.stopped {
            StopReason::BoundaryReached => Some(self.reached),
            StopReason::Blocked { deadline, .. } => deadline,
            StopReason::Exited { .. } => None,
        }
    }

    /// Whether zero-time work waits for this machine's next run: frames that
    /// arrived for it, or a timer that came due while it was blocked. A run
    /// that reaches a boundary leaves no pending timer.
    fn waiting(&self) -> bool {
        matches!(self.stopped, StopReason::BoundaryReached) && self.timer.is_some()
            || self
                .inbox
                .iter()
                .any(|input| matches!(input.payload, Request::ReceiveFrame { .. }))
    }
}

/// Driver bookkeeping for a live host input key. Only live keys are kept;
/// the host owns the history of every key it used.
#[derive(Clone, Debug)]
struct OwnedHandle {
    record_id: crate::oracle::RecordId,
    text: String,
}

#[derive(Clone, Debug)]
enum LiveInput {
    /// Queued and not yet due.
    Pending,
    /// Admitted and unsettled; a throttle names the handle it reserved.
    Admitted {
        handle: Option<String>,
        record_id: Option<crate::oracle::RecordId>,
    },
    /// Settled Applied with this exact record still active.
    Handle(OwnedHandle),
}

/// A machine's time base cannot represent the requested simulation time.
struct ClockOverflow(MachineId);
impl<E> From<ClockOverflow> for Error<E> {
    fn from(ClockOverflow(id): ClockOverflow) -> Self {
        Error::ClockOverflow { id }
    }
}

type MachineFactory<M> =
    Box<dyn FnMut(&MachineDefinition) -> Result<M, <M as Machine>::Error> + Send>;

/// Continuing execution, independent of host resources and observer retention.
struct ExecutionState<M> {
    clock: Arc<SimulationClock>,
    rng: SimulationRng,
    /// The quantum and the start its boundaries are anchored at. Host
    /// choices that pace playback, and cap rounds only then, not simulation
    /// state: they are outside policy evidence.
    quantum_ns: u64,
    origin: Timestamp,
    machines: Vec<Entry<M>>,
    events: BTreeMap<Timestamp, VecDeque<Scheduled>>,
    /// Commits so far: where rounds ended, a host matter outside evidence.
    boundary_index: u64,
    failed: bool,
    stopped: bool,
    oracle: MachineId,
    /// The current barrier, once it is a needed one: every machine is cut
    /// there in every schedule. Cleared when time moves on.
    needed: Option<Timestamp>,
    /// The end of the run, one floor after the oracle's terminal output
    /// (C4), until `apply_due` takes it at that time.
    finishing: Option<(Timestamp, ExitReason)>,
    /// The end of the run once taken: nothing more is admitted or executed.
    finished: Option<(Timestamp, ExitReason)>,
    oracle_stops: BTreeSet<(u64, NonZeroU32)>,
    control: control::Control,
    inputs: BTreeMap<InputKey, LiveInput>,
    /// Provided spawn definitions not yet built, by name.
    definitions: Vec<SpawnDefinition>,
    network: network::Network,
    /// Guest property evidence reduced at commit, in commit order.
    properties: seedbox_engine_core::properties::Ledger,
    /// The engine running the machines, which decides what oracle calls
    /// may ask of them. Not checkpoint state: its owner declares it again.
    engine: Option<faults::Engine>,
}

impl<M> ExecutionState<M> {
    /// Quanta completed by `now`: a function of time and the quantum, for
    /// playback and positions only.
    fn completed_quanta(&self, now: Timestamp) -> u64 {
        (now.as_nanos() - self.origin.as_nanos()) / self.quantum_ns
    }

    /// The first quantum boundary after `now`, which caps a paced round that
    /// starts there; `None` past the end of time.
    fn quantum_end(&self, now: Timestamp) -> Option<Timestamp> {
        let next = self.completed_quanta(now).checked_add(1)?;
        next.checked_mul(self.quantum_ns)
            .and_then(|elapsed| self.origin.as_nanos().checked_add(elapsed))
            .map(Timestamp::from_nanos)
    }
}

/// Already-committed descriptions owned by one observer session. These are
/// distinct from Entry::staged, whose accepted outputs still drive execution.
#[derive(Clone, Default)]
struct ObservationState {
    staged_events: Vec<Staged>,
    published: Vec<Event>,
    next_sequence: u64,
    frames: observation::FrameObservations,
}

/// Owns simulation scheduling and shared time.
///
/// # Machine time bases
///
/// Each machine runs in its own time base `G`, a continuous, strictly
/// increasing map from simulation time, kept exactly in units of 1e-9 ns. It
/// is the identity from the machine's addition until a clock rate change; a
/// rate change at barrier `T` reanchors `G` at `T` keeping `G(T)` (so accrued
/// offset is kept), and survives crash and reboot. Machines observe
/// `g(t) = floor(G(t))`. The driver translates at the machine boundary:
/// - Into the machine: its clock reads `g(now)`, it runs to `g(upto)`, and
///   due inputs are offered at `g(at)` (or `g` of the last rate change, if
///   the input became due before it). A run woken by its timer starts at the
///   timer's machine deadline, which a fast clock can place below `g(now)`.
/// - Out of the machine: a timer deadline at machine time `m` maps to the
///   earliest simulation time at or after the run's start whose `G` reaches
///   `m`; an output or `Blocked`/`Exited` position maps likewise, but a run
///   that only continues from a barrier nothing needs maps from the
///   nanosecond before its start, so a slow clock's shared machine nanosecond
///   maps to its first simulation nanosecond whatever barrier fell on the
///   second. Results are never early; rounding is to whole nanoseconds. A
///   timer no representable simulation time reaches never fires. Pending
///   timers are re-converted at a rate change.
///
/// A machine has reached simulation barrier `T` exactly when its machine
/// position reaches `g(T)`: a machine time `m` maps to at most `T` if and only
/// if `m <= g(T)`. Every machine therefore stops at the same common barriers,
/// consecutive runs tile its own time without gaps, and no state beyond a
/// barrier is exposed. Outputs are published in simulation time after
/// conversion. Execution pricing is not compensated: a fast machine completes
/// proportionally more work per simulation nanosecond. Conversions happen on
/// the driver thread. A machine time base
/// that cannot represent a required simulation time fails with
/// `Error::ClockOverflow`.
///
/// Only the times the driver passes across `Machine::run` are translated.
/// Simulation-control payloads are opaque bytes: every time inside them stays
/// simulation time, both in replies (`now_ns`, `requested_at_ns`,
/// `admitted_at_ns`, `effect_at_ns`, `replied_at_ns`) and in requests
/// (`sleep` `duration_ns` and the effect deadline a guest command must
/// meet). The call's observation time is its converted output time. Sleep
/// and deadlines therefore keep their simulation-time meaning, while a
/// drifting guest's own clocks run at its rate: a 1 s control `sleep` at
/// +10% spans 1.1 s of that guest's clocks.
///
/// Every machine runs on the thread that steps the driver, with one execution
/// context. A blocking backend runs inline; a split backend
/// ([`Machine::split_run`]) keeps its run in flight in its own process while
/// this thread starts and polls the others. The context must not contain
/// machine-specific simulation state, and completion order must not affect
/// simulation results. Machines share the driver's read-only clock, which
/// stays fixed throughout each batch of calls.
///
/// The positive quantum is fixed for the driver's lifetime. Quantum boundaries
/// are anchored at the initial timestamp; intermediate barriers never shift them.
/// The quantum is the step of paced playback and of single stepping, and caps
/// rounds only then; where rounds end changes no result.
/// The caller schedules host inputs (`Barrier::schedule`) between steps; they
/// share one FIFO timeline with guest control work and are admitted through
/// the same control policy, in insertion order at one timestamp and before
/// timer wakeups. Execution settings apply in every machine state and survive
/// lifecycle changes without executing the machine. Lifecycle effects receive
/// zero-budget admission runs, and reboot admits a fresh boot.
/// Paused machines remain unfinished and receive no positive execution budget.
/// Due requests still receive zero-budget admission runs, which adopt shared
/// time and make due timers eligible without executing program instructions.
/// Pausing never freezes the clock or shifts timer deadlines. Retained input
/// stays queued while paused; crashes still terminate paused machines.
/// A guest simulation-control call is admitted one network latency after the
/// output that carried it, or one control latency after it with a controller
/// configured, whichever round committed that output. Its effects and replies
/// join the same ordered timeline from there; draining events
/// (`Driver::drain_observations`) only observes them. Accepted control work
/// survives caller loss. Calls generated together are queued before their generated effects;
/// dependent operations must await acknowledgment rather than assume that a
/// concurrent Pause/Resume sequence succeeds. The run ends one network latency
/// after the oracle's terminal output or exit: what is due before then still
/// happens, every machine runs to that time and its output up to then is
/// published, and nothing due then or later is admitted.
pub struct Driver<M: Machine> {
    host: Host<M::Context>,
    execution: ExecutionState<M>,
    playback: Playback,
    observations: ObservationState,
    factory: MachineFactory<M>,
    stops: stops::Stops,
}

impl<M> Driver<M>
where
    M: Machine,
{
    /// Construct machines and driver-owned simulation dependencies.
    ///
    /// The supplied arbitrary RNG has no capture contract. Whole-Driver
    /// checkpoints are unsupported for this constructor; use [`Self::new_seeded`]
    /// when a continuing simulation must be captured.
    ///
    /// The factory constructs the required oracle first, followed by the other
    /// definitions in list order. Any machine may spawn a new machine through
    /// simulation control by naming it and passing an opaque spec. `prepared`
    /// holds definitions the host already prepared for such spawns, such as
    /// those a replayed run retained; a spawn without one stops execution with
    /// [`StepOutcome::NeedsMachine`] until [`Barrier::provide`] supplies it.
    /// Names must be unique across all three lists, checked before either factory.
    /// Spawns join at their FIFO effect turn and run from the next round. IDs and
    /// RNG streams follow spawn admission order. Construction failure publishes a
    /// Failed settlement and poisons the driver; confirmed events remain drainable.
    /// The factory must return newly configured machines without executing them. This order
    /// breaks scheduling ties and assigns
    /// independent machine RNG streams by drawing one little-endian u64 seed
    /// from the simulation RNG for each admitted machine. Failed additions draw
    /// no seed. Seeded clock-fault values for a target come from a separate
    /// stream derived from that same machine seed in its own domain: they draw
    /// nothing from the simulation RNG or the machine's stream, and survive
    /// reboot. Only run calls borrow the clock and the machine's continuing RNG.
    /// Machine-only snapshots capture none of these RNG cursors.
    // Seeded clock faults need values that neither shift
    // later machine seeds nor consume guest entropy or another target's draws;
    // the shared simulation stream and the machine's own stream cannot isolate
    // them, so each target gets a domain-separated stream from its seed.
    ///
    /// `quantum` is a positive duration representable in u64 nanoseconds; its
    /// first boundary must fit after `start`. Invalid configuration is
    /// rejected before either factory is called.
    ///
    /// The context factory runs once, on the calling thread, before
    /// constructing machines. The context moves with the driver, which is
    /// therefore Send only when the context is. Factories and contexts must not
    /// make simulation behavior depend on host timing.
    ///
    /// # Network
    ///
    /// Definitions with a [`NetworkInterface`](crate::definition::NetworkInterface)
    /// attach to one shared L2 segment configured by `network`; MAC addresses
    /// must be unique across all three lists, checked with names before either
    /// factory. Machines added through [`Barrier::add`] are never attached.
    /// A committed [`Response::TransmitFrame`] is routed when the commit that
    /// publishes it happens, in output publication order, against the network
    /// state at that point of the timeline: a round's commit precedes the
    /// timeline items due at its boundary, and an admission run's commit
    /// follows the item that caused it. Outputs of one instant commit in
    /// (machine, emission) order: a barrier nothing needs holds the output at
    /// or after the earliest time a machine can still emit. All-ones
    /// broadcast reaches every other
    /// attached machine in identity order, unicast reaches its address's owner,
    /// and any other destination reaches nobody. Each candidate is lost or
    /// delayed by latency plus jitter using streams derived from the sender's
    /// seed and receiver's name; they draw nothing from other streams. Arrivals
    /// on one ordered pair are strictly increasing; an arrival that no time can
    /// represent fails with `Error::TimeOverflow`, and a sender's exhausted
    /// frame sequence with `Error::PositionOverflow`. A partition in force when
    /// a frame is routed cuts the candidate before it draws or reserves its
    /// pair's FIFO slot: a frame stamped `T` by the round ending at `T` routes
    /// before a partition or heal applied at `T`, while one emitted by an
    /// admission run after that effect routes after it. Frames in flight survive
    /// their sender's crash, reboot or exit.
    ///
    /// A frame arriving at `T` is offered exactly at `T`, after every timeline
    /// item due at `T` and before timer wakeups, as [`Request::ReceiveFrame`]
    /// to the receiver's current boot, including while paused. A running
    /// receiver takes it in its next run, which starts at `T`; a paused one,
    /// one held at a breakpoint, or one with a later item due at `T`, takes
    /// it in a zero-budget run. It is dropped if that boot has exited.
    /// Delivery means offered to the NIC, not consumed.
    /// While an attached machine can execute, rounds end no later than its
    /// earliest execution time plus latency, so no frame arrives before the
    /// round that sent it commits. Blocked or paused machines impose no limit;
    /// a blocked receiver can execute from a frame's arrival, even if the frame
    /// does not wake it, which also tightens the controller latency bound.
    /// Inside a round, each machine runs to the round's end on its own lane and
    /// takes its timers and frames at their exact times; lanes run side by side.
    /// Only frames for a paused receiver end a round at their arrival.
    // Blocked machines impose no bound, so idle simulations still jump to their
    // next event.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        start: Timestamp,
        quantum: Duration,
        rng: impl RngStream + Send + 'static,
        context: impl FnOnce() -> Result<M::Context, M::Error>,
        oracle: MachineDefinition,
        machines: Vec<MachineDefinition>,
        prepared: Vec<SpawnDefinition>,
        network: NetworkConfig,
        factory: impl FnMut(&MachineDefinition) -> Result<M, M::Error> + Send + 'static,
    ) -> Result<Self, Error<M::Error>> {
        Self::construct(
            start,
            quantum,
            SimulationRng::External(Box::new(rng)),
            context,
            oracle,
            machines,
            prepared,
            network.into(),
            factory,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn construct(
        start: Timestamp,
        quantum: Duration,
        rng: SimulationRng,
        context: impl FnOnce() -> Result<M::Context, M::Error>,
        oracle: MachineDefinition,
        machines: Vec<MachineDefinition>,
        prepared: Vec<SpawnDefinition>,
        network: NetworkSetup,
        mut factory: impl FnMut(&MachineDefinition) -> Result<M, M::Error> + Send + 'static,
    ) -> Result<Self, Error<M::Error>> {
        let quantum_ns = u64::try_from(quantum.as_nanos())
            .ok()
            .filter(|&n| n > 0)
            .ok_or(Error::InvalidQuantum)?;
        start
            .as_nanos()
            .checked_add(quantum_ns)
            .ok_or(Error::TimeOverflow)?;
        let all = || {
            std::iter::once(&oracle)
                .chain(&machines)
                .chain(prepared.iter().map(|p| &p.definition))
        };
        let mut names = BTreeSet::new();
        for definition in all() {
            if !names.insert(&definition.name) {
                return Err(Error::DuplicateName(definition.name.clone()));
            }
        }
        let mut macs = BTreeSet::new();
        let mut addresses = BTreeSet::new();
        for definition in all() {
            if let Some(interface) = &definition.network {
                if !macs.insert(interface.mac()) {
                    return Err(Error::DuplicateMac(interface.mac()));
                }
                if !addresses.insert(interface.ipv4()) {
                    return Err(Error::DuplicateAddress(interface.ipv4()));
                }
                if network::reserved(interface.mac(), interface.ipv4().octets()) {
                    return Err(Error::ReservedNameserver(definition.name.clone()));
                }
            }
        }
        network::Network::validate_setup(&network, std::iter::once(&oracle).chain(&machines))
            .map_err(Error::NetworkConfiguration)?;
        let controller = network.controller_setup();
        if let Some(ControllerSetup {
            controller: Some(id),
            ..
        }) = controller
        {
            if id != MachineId(0) || oracle.name.is_empty() {
                return Err(Error::Control(
                    "controller must designate the named oracle/end-on-exit machine".into(),
                ));
            }
        }
        let host = Host::new(context)?;
        let clock = Arc::new(SimulationClock::new(start.as_nanos()));
        let definitions: Vec<_> = std::iter::once(oracle).chain(machines).collect();
        let machines = definitions
            .iter()
            .map(&mut factory)
            .collect::<Result<Vec<_>, _>>()
            .map_err(Error::Construction)?;
        let mut rng = rng;
        let mut draw_seed = || {
            let mut bytes = [0; 8];
            rng.fill_bytes(&mut bytes);
            u64::from_le_bytes(bytes)
        };
        let seeds: Vec<u64> = machines.iter().map(|_| draw_seed()).collect();
        let machines = machines
            .into_iter()
            .zip(&seeds)
            .enumerate()
            .map(|(index, (machine, &seed))| Entry::new(MachineId(index), machine, seed, start))
            .collect();
        let mut control = control::Control::new(&definitions, &seeds);
        control.controller = controller;
        control.service.reply_latency_ns = controller.map_or(0, |setup| setup.latency_ns);
        let frames = observation::FrameObservations::from_setup(&network);
        let mut network = network::Network::from_setup(network);
        for (index, (definition, &seed)) in definitions.iter().zip(&seeds).enumerate() {
            network.admit(
                MachineId(index),
                &definition.name,
                seed,
                definition.network.as_ref(),
            );
        }
        let mut driver = Self {
            host,
            execution: ExecutionState {
                clock,
                quantum_ns,
                origin: start,
                machines,
                rng,
                events: BTreeMap::new(),
                boundary_index: 0,
                failed: false,
                stopped: false,
                oracle: MachineId(0),
                needed: None,
                finishing: None,
                finished: None,
                oracle_stops: BTreeSet::new(),
                control,
                inputs: BTreeMap::new(),
                definitions: prepared,
                network,
                properties: Default::default(),
                engine: None,
            },
            observations: ObservationState {
                frames,
                ..ObservationState::default()
            },
            playback: Playback::default(),
            factory: Box::new(factory),
            stops: Default::default(),
        };
        for index in 0..driver.execution.machines.len() {
            driver.stage(
                start,
                EventKind::MachineAdded {
                    machine: MachineId(index),
                    cause: Cause::Initial,
                },
            );
        }
        driver.flush_events()?;
        Ok(driver)
    }

    /// Configure bounded host-only frame retention, including after restore.
    /// Zero disables retention. Clearing or shrinking counts discarded facts as
    /// omissions in the next drain. Never changes policy, machine work, event
    /// sequencing or deterministic evidence.
    // The observer belongs to the host, including after restore: a
    // constructor-only capacity could not rebind a captured Driver to an absent
    // or new observer, so this stays a telemetry-only setter.
    pub fn set_frame_capacity(&mut self, capacity: usize) {
        self.observations.frames.set_capacity(capacity);
    }

    /// Declare the engine running the machines, which decides what oracle
    /// calls may ask of them: the device faults it provides, and breakpoints
    /// only where every machine can hold at one ([`crate::pv::Response::Break`],
    /// PV). Without it, both are refused as unsupported. Its owner declares it
    /// after construction and again after a restore.
    pub fn set_engine(&mut self, engine: faults::Engine) {
        self.execution.engine = Some(engine);
        self.execution.control.service.breaks.supported = engine.breakpoints();
    }

    /// Transfer committed bookkeeping, events and frame facts exactly once.
    ///
    /// This works in every state, including after a failed `step`, a
    /// permanent stop and oracle completion, and never runs simulation work or
    /// drains future scheduled inputs. The driver keeps no history of drained
    /// events: the host owns retained history. Retention is unbounded; hosts
    /// should drain after every `step` and barrier callback. Frame facts are
    /// bounded by `set_frame_capacity` and report their own omissions.
    ///
    /// # Order
    ///
    /// Publication order is the order in which the driver commits facts, and
    /// `Event::sequence` numbers it densely from zero. Construction publishes
    /// a `MachineAdded` event for each initial machine, oracle first. Machine
    /// outputs of one barrier are published together, sorted by occurrence
    /// time, machine identity and per-machine emission order; control facts
    /// derived from that batch follow it. Driver-applied changes publish when
    /// they take effect, in timeline FIFO order, before the outputs of the
    /// admission run they cause. Separate commits are never resorted, so
    /// `Event::at` is not monotonic across the stream. Enqueueing work,
    /// including `Barrier::schedule`, publishes nothing; a host input publishes
    /// `FaultAdmitted` or `InputRejected` when it becomes due. Sleep wakeups, internal timeline markers and playback
    /// changes are not published.
    ///
    /// # Faults
    ///
    /// Admission and settlement are separate events: `FaultAdmitted` records
    /// policy admission and a later `FaultSettled` reports the outcome. Only
    /// `SettlementStatus::Applied` proves a change. Control facts are
    /// incremental; a settlement repeats the fault's `FaultRecord` so hosts need
    /// no second store to interpret it. A fault's Driver-applied change, when
    /// it takes effect, publishes a `Transition` with `Cause::Fault` before its
    /// Applied settlement.
    ///
    /// # Failure
    ///
    /// Confirmed prefixes survive failure. After `step` returns `Err`, every
    /// fact confirmed before the failure remains drainable, including outputs
    /// of earlier commits and Failed or other settlements produced on the
    /// failure path. A failed execution batch publishes none of its staged
    /// outputs. A barrier mutation that succeeded remains published even if
    /// its callback later returns `Err`; for example `Barrier::add` publishes
    /// `MachineAdded` immediately. Failure, permanent stop and oracle
    /// completion are reported by `step`, not as events.
    ///
    /// # Determinism
    ///
    /// The stream, including sequences and positions, is a pure function of
    /// the machine definitions, the seed and host inputs (barrier operations
    /// and the `upto` bounds passed to `step`). Playback rate never changes it.
    // One handoff keeps service input/status continuation independent of
    // optional retention or a second publication path.
    pub fn drain_observations(&mut self) -> FlushResults {
        FlushResults {
            position: self.position(),
            events: std::mem::take(&mut self.observations.published),
            frames: self.observations.frames.drain(),
        }
    }

    fn stage_notices(&mut self) {
        let notices = self.execution.control.service.take_notices();
        for notice in &notices {
            Self::track_input(&mut self.execution.inputs, notice);
        }
        self.observations
            .staged_events
            .extend(notices.into_iter().map(Staged::Notice));
    }

    fn creates_handle(action: &crate::oracle::service::FaultAction) -> bool {
        use crate::oracle::service::FaultAction;
        matches!(action, FaultAction::Effect(effect)
            if effect.handle_change().is_some_and(|change| change.installs()))
    }

    /// Follow a host input key from admission to settlement and, for a
    /// handle-creating fault (throttle, drift, step), until its handle is healed.
    fn track_input(
        inputs: &mut BTreeMap<InputKey, LiveInput>,
        notice: &crate::oracle::service::Notice,
    ) {
        use crate::oracle::service::{
            FaultAction as Action, Notice, Requester, SettlementStatus as Status,
        };
        match notice {
            Notice::Admitted(admitted) => {
                if let Requester::Input(key) = &admitted.requester {
                    // Throttle, drift and step create their handle; a heal
                    // merely names one.
                    let created = Self::creates_handle(&admitted.action);
                    inputs.insert(
                        InputKey::validated(key.clone()),
                        LiveInput::Admitted {
                            handle: admitted.handle.clone().filter(|_| created),
                            record_id: admitted.record_id.filter(|_| created),
                        },
                    );
                }
            }
            Notice::Settled(settled) => {
                if let Requester::Input(key) = &settled.requester {
                    let key = InputKey::validated(key.clone());
                    match (&settled.action, settled.status, &settled.handle) {
                        (action, Status::Applied, Some(handle)) if Self::creates_handle(action) => {
                            inputs.insert(
                                key,
                                LiveInput::Handle(OwnedHandle {
                                    record_id: settled.record_id.expect("created handle identity"),
                                    text: handle.clone(),
                                }),
                            );
                        }
                        _ => {
                            inputs.remove(&key);
                        }
                    }
                }
                if let (Action::Heal, Status::Applied, Some(healed)) =
                    (&settled.action, settled.status, settled.record_id)
                {
                    inputs.retain(
                        |_, live| !matches!(live, LiveInput::Handle(handle) if handle.record_id == healed),
                    );
                }
            }
            _ => {}
        }
    }

    /// Record a Driver fact after any service facts confirmed before it.
    fn stage(&mut self, at: Timestamp, kind: EventKind) {
        self.stage_notices();
        self.observations
            .staged_events
            .push(Staged::Driver(at, kind));
    }

    /// Publish staged facts at the current committed position. A conversion
    /// failure skips only that fact and is reported after publishing the rest.
    fn flush_events(&mut self) -> Result<(), Error<M::Error>> {
        self.stage_notices();
        let position = self.position();
        let mut result = Ok(());
        for staged in std::mem::take(&mut self.observations.staged_events) {
            let (at, kind) = match staged {
                Staged::Driver(at, kind) => (at, kind),
                Staged::Notice(notice) => match self.execution.control.event(notice) {
                    Ok(event) => event,
                    Err(message) => {
                        if result.is_ok() {
                            result = Err(Error::Control(message));
                        }
                        continue;
                    }
                },
            };
            // Observer exhaustion can lose descriptions, never poison execution.
            let sequence = self.observations.next_sequence;
            if let Some(next) = sequence.checked_add(1) {
                self.observations.next_sequence = next;
                self.observations.published.push(Event {
                    sequence,
                    position,
                    at,
                    kind,
                });
            }
        }
        result
    }

    /// Access the simulation at its initial or most recent successful barrier.
    ///
    /// The callback has exclusive access while execution is stopped. Machine
    /// references cannot escape it, and stepping cannot resume until it returns.
    /// Machine additions and scheduling changes are available only through this
    /// scope. A failed driver does not admit another barrier callback.
    ///
    /// A borrowed machine can be observed inside the callback:
    ///
    /// ```
    /// use seedbox_driver::driver::{Driver, Error, MachineId};
    /// use seedbox_machine::machine::Machine;
    /// fn observe<M>(driver: &mut Driver<M>, id: MachineId) -> Result<bool, Error<M::Error>>
    /// where M: Machine {
    ///     driver.with_barrier(|barrier| {
    ///         let _machine = barrier.machine(id)?;
    ///         barrier.paused(id)
    ///     })
    /// }
    /// ```
    ///
    /// The same imports and bounds do not permit the borrow to escape:
    ///
    /// ```compile_fail
    /// use seedbox_driver::driver::{Driver, MachineId};
    /// use seedbox_machine::machine::Machine;
    /// fn escape<M>(driver: &mut Driver<M>, id: MachineId) -> &M
    /// where M: Machine {
    ///     driver.with_barrier(|barrier| barrier.machine(id)).ok().unwrap()
    /// }
    /// ```
    pub fn with_barrier<R>(
        &mut self,
        operation: impl for<'a> FnOnce(&mut Barrier<'a, M>) -> Result<R, Error<M::Error>>,
    ) -> Result<R, Error<M::Error>> {
        self.check_valid()?;
        operation(&mut Barrier { driver: self })
    }

    fn now(&self) -> Timestamp {
        Timestamp::from_nanos(self.execution.clock.now())
    }

    /// Advance the simulation to its next barrier, no later than `upto`.
    ///
    /// This call is synchronous. On success, all machine execution is stopped
    /// and the returned time is the shared simulation time. The caller may
    /// inspect state or apply lifecycle operations through [`Driver::with_barrier`]
    /// before driving again. Playback controls withhold execution at these
    /// barriers; host pacing never changes simulation execution bounds. A call
    /// never sleeps. Process controls or cancellation between calls, and wait
    /// for the suggested delay when playback returns `Waiting`.
    ///
    /// A pre-fault stop (`Barrier::pause_before_next_fault`) returns before the
    /// held fault's effect is applied, also for inputs scheduled at the
    /// initial/current timestamp. Selecting a running rate or admitting a
    /// quantum applies that effect exactly once. Same-time FIFO order and
    /// subsequent timer wakeups are preserved.
    ///
    /// # Time and execution boundaries
    ///
    /// All timestamps use simulation time, before guest clock offset or skew.
    /// `upto` must be at or after the current shared time. Returned times never
    /// move backwards or exceed `upto`. A step may stop earlier for a scheduled
    /// event or execution boundary, or because work becomes blocked or finishes.
    /// While playback is paced (a limited rate) or a single quantum is
    /// admitted, a call never crosses the next fixed quantum boundary. A shorter
    /// `upto` or a timeline item may produce an intermediate barrier, but the
    /// unfinished quantum retains its original end, so repeated short calls
    /// visit the same quantum boundaries as larger calls. At an unlimited rate
    /// the quantum caps nothing: a round ends where the simulation needs a
    /// barrier, one network latency after the earliest machine can execute, or
    /// at `upto`. Quantum changes require a new driver; there is no runtime
    /// setter.
    ///
    /// The driver chooses execution bounds that allow every machine to stop at
    /// a common barrier. At the returned time, runnable machines have reached
    /// that barrier; paused, blocked or exited machines may retain an earlier
    /// execution position. No machine state or external effect beyond the barrier may be
    /// exposed. One machine stopping early does not establish a global barrier.
    ///
    /// Shared time advances only after all earlier runnable work and events
    /// have been accounted for. When all machines are blocked, the driver may
    /// skip idle time up to the next timer, external event, or `upto`, whichever
    /// comes first. It must not skip pending work or let one machine's progress
    /// advance the clock past another machine's work.
    ///
    /// # Events and caller responsibilities
    ///
    /// Except at an explicit `BeforeFault` stop, events due at a returned
    /// barrier are applied in the simulation's defined order before returning. Their effects are visible to subsequent machine
    /// execution. The ordering must not depend on host timing.
    /// Future events remain pending. Events newly supplied by the caller at the
    /// current barrier must be applied before further machine execution.
    ///
    /// The caller must prevent concurrent modification of machines or their
    /// environment during `step`. Lifecycle operations occur only at barriers
    /// and must update the driver's scheduling state before execution resumes.
    ///
    /// # Handling the result
    ///
    /// - [`StepOutcome::Waiting`]: playback is paused or host pacing is waiting.
    ///   Keep servicing controls and cancellation; no simulation work occurred.
    /// - [`StepOutcome::BeforeFault`]: the next effective fault effect is held.
    ///   Inspect its committed position, then resume playback or admit a quantum.
    /// - [`StepOutcome::Stopped`]: permanent stop prevents any further execution.
    /// - [`StepOutcome::BarrierReached`]: the simulation can make further
    ///   progress, immediately or at a known future event. Inspect or modify it
    ///   at this barrier, then call `step` again when execution is permitted.
    /// - [`StepOutcome::Blocked`]: unfinished machines remain, but no runnable
    ///   work, timer, or queued event can advance them. Wait for external input
    ///   or a lifecycle change; do not busy-poll or infer that the test passed.
    /// - [`StepOutcome::Finished`]: the oracle application or machine terminated,
    ///   and the run ended one network latency later. Its time and reason are
    ///   retained permanently after publishing every output up to then. Other
    ///   machines and scheduled work receive no further execution or admission;
    ///   [`Driver::admit_waiting_work`] admits the frames and timers due then.
    ///
    /// With `upto` equal to the current time, the driver may apply events due
    /// now but must not advance execution or time. It may return the same
    /// barrier without progress; repeating that bound does not advance the
    /// simulation. Already applied events must not be applied again.
    ///
    /// # Errors
    ///
    /// `Err` means the driver could not preserve this contract. It must stop
    /// further machine execution before returning, but does not promise rollback
    /// or a resumable simulation. Every submitted call finishes before an error
    /// is returned; no new batch is submitted after a failure. When several
    /// machines fail in one batch, the lowest machine ID determines the reported
    /// error, independently of completion order. Machine execution panics are
    /// reported as errors. The caller must stop driving rather than retrying.
    /// Machine exits are simulation outcomes, not driver errors.
    pub fn step(&mut self, upto: Timestamp) -> Result<StepOutcome, Error<M::Error>> {
        self.step_at(upto, Instant::now())
    }

    /// The quantum: the step of paced playback and of single stepping, and the
    /// longest round only then. A host setting; where rounds end does not
    /// change results.
    pub fn quantum(&self) -> Duration {
        Duration::from_nanos(self.execution.quantum_ns)
    }

    /// Step toward a caller-owned future input boundary, even if all machines
    /// are idle or paused individually. Global playback pause/rate and permanent
    /// completion still apply. Time advances only through ordinary Driver
    /// rounds and never beyond `upto`; idle time runs no machines.
    ///
    /// This does not queue, admit or reserve an input. The caller must deliver
    /// the due input at its barrier. The external-work assertion lasts only for
    /// this call and is not retained in checkpoints: restoration must resupply
    /// the current deadline from its own authoritative editable input suffix.
    /// A `Blocked` result may have advanced time and still needs another call
    /// until `upto` is reached. Existing `step` quiescence semantics are unchanged.
    // The external timeline stays outside the Driver; it is not copied in
    // merely to keep idle time moving toward an editable service-owned input.
    pub fn step_toward_external(
        &mut self,
        upto: Timestamp,
    ) -> Result<StepOutcome, Error<M::Error>> {
        self.step_at_with_external(upto, Instant::now(), true)
    }

    /// Admit, without executing, the zero-time work that still waits at the
    /// current barrier for a machine's next run: frames that arrived for it
    /// and a timer that came due. Output held at the barrier commits first.
    /// Call it once where execution ends, before reading final evidence, so
    /// that the evidence covers every output, frame and timer due by then,
    /// also after completion or a permanent stop.
    pub fn admit_waiting_work(&mut self) -> Result<(), Error<M::Error>> {
        self.check_valid()?;
        let waiting = self
            .execution
            .machines
            .iter()
            .enumerate()
            .filter(|(_, entry)| entry.waiting())
            .map(|(index, _)| MachineId(index))
            .collect::<Vec<_>>();
        let held = self.need_barrier();
        self.finish_execution(held)?;
        if waiting.is_empty() {
            return Ok(());
        }
        let now = self.now();
        let result = match self.run_batch(&waiting, now) {
            Ok(()) => self.commit_boundary(),
            Err(error) => {
                self.uncertain_failure();
                Err(error)
            }
        };
        self.finish_execution(result)
    }

    fn step_at(
        &mut self,
        upto: Timestamp,
        host_now: Instant,
    ) -> Result<StepOutcome, Error<M::Error>> {
        self.step_at_with_external(upto, host_now, false)
    }

    fn step_at_with_external(
        &mut self,
        upto: Timestamp,
        host_now: Instant,
        external_work: bool,
    ) -> Result<StepOutcome, Error<M::Error>> {
        self.check_valid()?;
        let result = (|| {
            if upto < self.now() {
                return Err(Error::PastTime {
                    now: self.now(),
                    requested: upto,
                });
            }
            if matches!(self.outcome(), StepOutcome::Finished { .. }) {
                self.playback.finish();
                self.playback.before_next = false;
                return Ok(self.outcome());
            }
            if self.execution.stopped {
                return Ok(StepOutcome::Stopped { at: self.now() });
            }
            let position = self.position();
            if let Some(delay) = self.playback.delay(position, host_now) {
                return Ok(match self.playback.held.clone() {
                    Some(fault) => StepOutcome::BeforeFault {
                        at: self.now(),
                        fault: Box::new(fault),
                    },
                    None => StepOutcome::Waiting {
                        at: self.now(),
                        delay,
                    },
                });
            }
            let outcome = self.step_inner(upto, host_now, external_work)?;
            let position = self.position();
            self.playback.finish_quantum(position);
            if matches!(outcome, StepOutcome::Finished { .. }) {
                self.playback.finish();
                self.playback.before_next = false;
            }
            Ok(outcome)
        })();
        self.finish_execution(result)
    }

    /// Share the confirmed-prefix and poisoning policy with due-only admission.
    fn finish_execution<T>(
        &mut self,
        result: Result<T, Error<M::Error>>,
    ) -> Result<T, Error<M::Error>> {
        let result = result.and_then(|outcome| self.flush_events().map(|()| outcome));
        if result.is_err() {
            // All submitted synchronous calls have finished before poisoning.
            for entry in &mut self.execution.machines {
                entry.staged.clear();
            }
            self.execution.failed = true;
            // Facts confirmed before the failure remain drainable.
            let _ = self.flush_events();
        }
        result
    }

    fn position(&self) -> Position {
        Position {
            boundary_index: self.execution.boundary_index,
            completed_quanta: self.execution.completed_quanta(self.now()),
            at: self.now(),
        }
    }

    /// Commit everything staged: the barrier is a needed one, or nothing can
    /// emit at the time of any staged output any more.
    fn commit_boundary(&mut self) -> Result<(), Error<M::Error>> {
        self.commit_before(None)
    }

    /// Commit the outputs, and the exits, stamped before `watermark`; all of
    /// them when it is `None`. Later ones stay staged for a later commit: a
    /// machine that has not passed their time could still emit at it, and
    /// outputs of one instant are taken in (machine, emission) order (C2).
    fn commit_before(&mut self, watermark: Option<Timestamp>) -> Result<(), Error<M::Error>> {
        let before = |at: Timestamp| watermark.is_none_or(|watermark| at < watermark);
        self.execution.boundary_index = self
            .execution
            .boundary_index
            .checked_add(1)
            .ok_or(Error::PositionOverflow)?;
        let mut outputs = Vec::new();
        for (index, entry) in self.execution.machines.iter_mut().enumerate() {
            let (committed, held): (Vec<_>, Vec<_>) =
                entry.staged.drain(..).partition(|output| before(output.at));
            debug_assert!(committed
                .iter()
                .all(|output| output.machine == MachineId(index)));
            outputs.extend(committed);
            entry.staged = held;
        }
        // Stable sorting preserves each machine's emission order at one time.
        outputs.sort_by_key(|output| (output.at, output.machine));
        self.route_frames(&outputs)?;
        // The run ends one floor after the oracle's terminal output, or its
        // exit (C4). Until then every machine keeps running and what is due
        // before the end still happens.
        let terminal = self.oracle_terminal(&outputs);
        if self.execution.finished.is_none() && self.execution.finishing.is_none() {
            let terminal = terminal.or_else(|| {
                match self.execution.machines[self.execution.oracle.0].stopped {
                    StopReason::Exited { reached, reason } if before(reached) => {
                        Some((reached, reason))
                    }
                    _ => None,
                }
            });
            if let Some((at, reason)) = terminal {
                self.execution.finishing = Some((self.consequence_of(at)?, reason));
            }
        }
        // Outputs, and each machine's exit after its own outputs, take effect
        // in (time, machine) order, so their facts publish and their
        // consequences queue in that order however outputs were split
        // between commits. What follows from each is due one floor after it
        // (C1); the causal bound commits every output by then.
        let mut exits: Vec<(Timestamp, MachineId)> = self
            .execution
            .machines
            .iter()
            .enumerate()
            .filter_map(|(index, entry)| match entry.stopped {
                StopReason::Exited { reached, .. } if before(reached) => {
                    Some((reached, MachineId(index)))
                }
                _ => None,
            })
            .collect();
        exits.sort();
        let mut exits = exits.into_iter().peekable();
        let mut consequences = Vec::new();
        for output in &outputs {
            while let Some((reached, id)) =
                exits.next_if(|&exit| exit < (output.at, output.machine))
            {
                self.commit_exit(id, reached, &mut consequences)?;
            }
            self.commit_output(output, &mut consequences)?;
        }
        for (reached, id) in exits {
            self.commit_exit(id, reached, &mut consequences)?;
        }
        if self.execution.finished.is_some() {
            // Once the run has finished nothing more is scheduled: only the
            // admission of work waiting at the end commits after it.
            let now = self.now().as_nanos();
            self.execution.control.service.cut_off_breaks(now);
        } else {
            // Only once the whole commit has been processed, in output order.
            for consequence in consequences {
                match consequence {
                    Consequence::Item(at, item) => self.enqueue(at, *item)?,
                    Consequence::Plans(at, plans) => {
                        self.control_plans_with_settle(plans, Some(at))?
                    }
                }
            }
        }
        self.flush_events()
    }

    /// Publish one committed output and act on it one floor after its time:
    /// property evidence and its flush reply, the lifecycle record and the
    /// service, a breakpoint hit (numbered in committed order) and a guest
    /// call. What it schedules is added to `consequences`.
    fn commit_output(
        &mut self,
        output: &MachineResponse,
        consequences: &mut Vec<Consequence>,
    ) -> Result<(), Error<M::Error>> {
        self.stage(output.at, EventKind::Output(output.clone()));
        let act = self.consequence_of(output.at)?;
        if let Some(reply) = self.reduce_property(output) {
            consequences.push(Consequence::Item(act, Box::new(reply)));
        }
        let plans = Self::observe_output(
            &mut self.execution.control,
            &mut self.execution.machines,
            output,
            act,
        )?;
        consequences.extend(
            plans
                .into_iter()
                .map(|plans| Consequence::Plans(act, plans)),
        );
        Self::check_authorized(&self.execution.control, output)?;
        if let Response::SimulationControl { id, payload } = &output.payload {
            // With a controller a call is admitted one control latency after
            // it, which is never below the floor.
            let at = match self.execution.control.controller {
                Some(_) => output
                    .at
                    .as_nanos()
                    .checked_add(self.execution.control.service.reply_latency_ns)
                    .map(Timestamp::from_nanos)
                    .ok_or(Error::TimeOverflow)?,
                None => act,
            };
            consequences.push(Consequence::Item(
                at,
                Box::new(Scheduled::Control(control::Event::Call {
                    source: output.machine,
                    boot: output.boot,
                    id: *id,
                    observed: output.at.as_nanos(),
                    payload: payload.clone(),
                })),
            ));
        }
        Ok(())
    }

    /// With a controller configured, only it may make a simulation-control
    /// call: one from any other machine fails the run when it commits.
    fn check_authorized(
        control: &control::Control,
        output: &MachineResponse,
    ) -> Result<(), Error<M::Error>> {
        if matches!(output.payload, Response::SimulationControl { .. })
            && control
                .controller
                .is_some_and(|setup| setup.controller != Some(output.machine))
        {
            return Err(Error::Control(
                "control request from unauthorized machine".into(),
            ));
        }
        Ok(())
    }

    /// What control makes of one committed output, acted on at `act`: the
    /// service's and the lifecycle's observation of it, then a breakpoint
    /// hit (numbered in committed order). Returns their plans in that order.
    /// Generic over the machine so that `prepare_input` can project it.
    fn observe_output<T>(
        control: &mut control::Control,
        machines: &mut [Entry<T>],
        output: &MachineResponse,
        act: Timestamp,
    ) -> Result<Vec<Vec<crate::oracle::service::Plan>>, Error<M::Error>> {
        let mut plans = vec![control
            .observe(machines, output, act)
            .map_err(Error::Control)?];
        let source = match &output.payload {
            Response::Break { name } => Some(crate::oracle::service::breaks::HitSource::Program(
                name.clone(),
            )),
            &Response::BlockRequestHeld { op, nth } => {
                Some(crate::oracle::service::breaks::HitSource::BlockRequest { op, nth })
            }
            _ => None,
        };
        if let Some(source) = source {
            let display = control.display_name(output.machine);
            plans.push(
                control
                    .service
                    .break_hit(
                        control::Control::source(output.machine),
                        display,
                        output.boot,
                        source,
                        output.at.as_nanos(),
                        act.as_nanos(),
                    )
                    .map_err(|failure| Error::Control(failure.message))?,
            );
        }
        Ok(plans)
    }

    /// Fold a machine's exit at `reached` into its lifecycle record, and act
    /// on its first observation one floor later. What it schedules is added
    /// to `consequences`.
    fn commit_exit(
        &mut self,
        id: MachineId,
        reached: Timestamp,
        consequences: &mut Vec<Consequence>,
    ) -> Result<(), Error<M::Error>> {
        let act = self.consequence_of(reached)?;
        let plans = self
            .execution
            .control
            .terminal(&mut self.execution.machines, id, act)
            .map_err(Error::Control)?;
        consequences.push(Consequence::Plans(act, plans));
        Ok(())
    }

    /// When the Driver acts on an output stamped `at`: one network latency
    /// floor later (C1), never at the commit that happened to carry it.
    fn consequence_of(&self, at: Timestamp) -> Result<Timestamp, Error<M::Error>> {
        at.as_nanos()
            .checked_add(self.execution.network.latency_ns())
            .map(Timestamp::from_nanos)
            .ok_or(Error::TimeOverflow)
    }

    /// Queue `item` on the timeline at `at`, behind items already there. An
    /// item before now, or before a time some machine has already reached, is
    /// a scheduler bug: the run fails instead of silently diverging.
    fn enqueue(&mut self, at: Timestamp, item: Scheduled) -> Result<(), Error<M::Error>> {
        self.check_causal(at)?;
        self.execution.events.entry(at).or_default().push_back(item);
        Ok(())
    }

    /// Fail with [`Error::Causality`] when something new would be due at
    /// `at`, before now or before a time some machine has already reached.
    fn check_causal(&self, at: Timestamp) -> Result<(), Error<M::Error>> {
        if at < self.now() {
            return Err(Error::Causality {
                machine: None,
                at,
                reached: self.now(),
            });
        }
        if let Some((index, entry)) = self
            .execution
            .machines
            .iter()
            .enumerate()
            .find(|(_, entry)| entry.reached > at)
        {
            return Err(Error::Causality {
                machine: Some(MachineId(index)),
                at,
                reached: entry.reached,
            });
        }
        Ok(())
    }

    /// Reduce one committed output's property evidence, in publication order.
    /// Returns the reply its flush record asks for.
    fn reduce_property(&mut self, output: &MachineResponse) -> Option<Scheduled> {
        let at = output.at.as_nanos();
        // Boots are counted from zero and fit an incarnation in practice.
        let incarnation = u32::try_from(output.boot).unwrap_or(u32::MAX);
        let ledger = &mut self.execution.properties;
        let name = || self.execution.control.display_name(output.machine);
        match &output.payload {
            Response::Property { frame } => {
                let reply = ledger.record(&name(), incarnation, at, frame)?;
                let session = NonZeroU32::new(frame.session)?;
                Some(Scheduled::PropertyReply {
                    machine: output.machine,
                    boot: output.boot,
                    session,
                    payload: serde_json::to_vec(&reply).expect("replies serialize"),
                })
            }
            Response::Crash { report } => {
                ledger.crash(&name(), incarnation, at, report);
                None
            }
            Response::OutOfMemoryKill { kill } => {
                ledger.out_of_memory(&name(), incarnation, at, kill);
                None
            }
            _ => None,
        }
    }

    /// Route committed frames in publication order; they were validated when
    /// their run was accepted. A routing failure discards this commit's frame
    /// observations.
    fn route_frames(&mut self, outputs: &[MachineResponse]) -> Result<(), Error<M::Error>> {
        let position = self.position();
        let observation_mark = self.observations.frames.mark();
        let routed = Self::route_into(
            &mut self.execution.network,
            &self.execution.machines,
            position,
            outputs,
            &mut self.observations.frames,
        );
        if routed.is_err() {
            self.observations.frames.discard(observation_mark);
        }
        routed
    }

    /// Route the frames among `outputs` through `network`, in order.
    /// `prepare_input` routes held frames through a copy of the network with
    /// this, exactly as their commit will route them through the real one.
    fn route_into<T>(
        network: &mut network::Network,
        machines: &[Entry<T>],
        position: Position,
        outputs: &[MachineResponse],
        observations: &mut observation::FrameObservations,
    ) -> Result<(), Error<M::Error>> {
        // An exited receiver drops its frames whenever they arrive.
        let reached = |to: MachineId| match machines[to.0].stopped {
            StopReason::Exited { .. } => 0,
            _ => machines[to.0].reached.as_nanos(),
        };
        for output in outputs {
            if let Response::TransmitFrame { bytes } = &output.payload {
                network
                    .route_at(
                        position,
                        output.machine,
                        output.at.as_nanos(),
                        bytes,
                        &reached,
                        observations,
                    )
                    .map_err(|error| match error {
                        network::RouteError::ArrivalOverflow => Error::TimeOverflow,
                        network::RouteError::SequenceOverflow => Error::PositionOverflow,
                        network::RouteError::BeforeReceiver { to, at } => Error::Causality {
                            machine: Some(to),
                            at: Timestamp::from_nanos(at),
                            reached: machines[to.0].reached,
                        },
                    })?;
            }
        }
        Ok(())
    }

    /// The oracle's first terminal outcome among committed outputs, with its
    /// time: its application outcome, or the completion of an offered Stop,
    /// which this consumes.
    fn oracle_terminal(&mut self, outputs: &[MachineResponse]) -> Option<(Timestamp, ExitReason)> {
        let mut terminal = None;
        for output in outputs {
            if output.machine != self.execution.oracle {
                continue;
            }
            match output.payload {
                Response::ApplicationOutcome { code } => {
                    terminal.get_or_insert((
                        output.at,
                        ExitReason::ProgramExit {
                            code: i32::from(code),
                        },
                    ));
                }
                Response::CommandAcknowledged { id, result }
                    if self.execution.oracle_stops.remove(&(output.boot, id))
                        && result == crate::pv::CommandResult::Completed =>
                {
                    terminal.get_or_insert((output.at, ExitReason::Shutdown));
                }
                _ => {}
            }
        }
        terminal
    }

    fn control_plans(
        &mut self,
        plans: Vec<crate::oracle::service::Plan>,
    ) -> Result<(), Error<M::Error>> {
        self.control_plans_with_settle(plans, None)
    }

    fn control_plans_with_settle(
        &mut self,
        plans: Vec<crate::oracle::service::Plan>,
        settle_at: Option<Timestamp>,
    ) -> Result<(), Error<M::Error>> {
        use crate::oracle::service::Plan;
        for plan in plans {
            if let Plan::Settled(settlement) = plan {
                let fault = settlement.fault;
                let mut waited = false;
                for events in self.execution.events.values_mut() {
                    events.retain(|event| {
                        let deadline = matches!(event, Scheduled::Control(control::Event::Plan(Plan::Deadline { fault: other, .. })) if *other == fault);
                        waited |= deadline;
                        !deadline
                    });
                }
                self.execution.events.retain(|_, events| !events.is_empty());
                if let (true, Some(at)) = (waited, settle_at) {
                    // An output or exit is committed wherever its round ends,
                    // and what follows from it is due one floor after it.
                    // Until then the world is not idle, or the time it went
                    // idle would depend on where that round ended.
                    let at = at.max(self.now());
                    let settles = Plan::Deadline {
                        fault,
                        at: at.as_nanos(),
                    };
                    self.enqueue(at, Scheduled::Control(control::Event::Plan(settles)))?;
                }
                // Immutable receipt ownership transferred in invoke_plans.
                continue;
            }
            if self.execution.control.controller.is_some() {
                if let Plan::Reply {
                    boot,
                    source,
                    id,
                    at,
                    payload,
                } = &plan
                {
                    let target = self
                        .execution
                        .control
                        .reply_target(source)
                        .map_err(Error::Control)?;
                    let boot = boot.ok_or_else(|| {
                        Error::Control("service reply lacks its caller boot".into())
                    })?;
                    self.enqueue(
                        Timestamp::from_nanos(*at),
                        Scheduled::Control(control::Event::Reply {
                            target,
                            boot,
                            id: *id,
                            payload: payload.clone(),
                        }),
                    )?;
                    continue;
                }
            }
            let at = match &plan {
                Plan::Effect { at, .. }
                | Plan::Wake { at, .. }
                | Plan::Deadline { at, .. }
                | Plan::Reply { at, .. }
                | Plan::DeclareBreaks { at, .. }
                | Plan::ResumeBreak { at, .. }
                | Plan::BreakOnBlockRequest { at, .. } => Timestamp::from_nanos(*at),
                Plan::Settled(_) => unreachable!(),
            };
            self.enqueue(at, Scheduled::Control(control::Event::Plan(plan)))?;
        }
        Ok(())
    }

    fn step_inner(
        &mut self,
        upto: Timestamp,
        host_now: Instant,
        external_work: bool,
    ) -> Result<StepOutcome, Error<M::Error>> {
        if let Some(hold) = self.apply_due(host_now)? {
            return Ok(StepOutcome::held(self.now(), hold));
        }
        if self.execution.finished.is_some()
            || upto == self.now()
            || (self.is_quiescent() && !external_work)
        {
            return Ok(self.outcome());
        }

        // The quantum paces playback: it caps a round only while playback is
        // paced or a single quantum is admitted. Otherwise a round runs to
        // where the simulation needs a barrier, and no stop changes a result.
        let cap = if self.playback.unattended() {
            upto
        } else {
            let quantum_end = self
                .execution
                .quantum_end(self.now())
                .ok_or(Error::TimeOverflow)?;
            upto.min(quantum_end)
        };

        // Known events limit the whole round, and so do frames for receivers
        // that take them only at a boundary. Every other machine takes its
        // timers and frames inside its lane. Intermediate progress stays private.
        let receivers = self.lane_receivers();
        let boundary = self
            .execution
            .events
            .first_key_value()
            .map(|(&at, _)| at)
            .into_iter()
            .chain(
                self.execution
                    .network
                    .next_arrival_to(|to| !receivers[to.0])
                    .map(Timestamp::from_nanos),
            )
            .chain(self.causal_bound(&receivers))
            .chain(self.execution.finishing.map(|(at, _)| at))
            .fold(cap, Timestamp::min);
        // A test's stop policy may end the round earlier, never later.
        let boundary = self.stops.end(self.now(), boundary);

        let initial = self.now();
        let (ran, arrived) = self.run_lanes(boundary, &receivers)?;

        // Finish early if all machines exited or became indefinitely blocked.
        // A queued input still keeps time moving toward its own barrier, and
        // so does a frame a lane took, even one its exited receiver dropped.
        let at = if self.is_quiescent() && !external_work {
            self.execution
                .machines
                .iter()
                .map(|entry| entry.reached)
                .chain(arrived)
                .max()
                .unwrap_or(self.now())
                .max(self.now())
        } else {
            boundary
        };
        if at != initial {
            self.execution.needed = None;
        }
        self.execution.clock.set(at.as_nanos());
        if at != initial || ran {
            // A barrier nothing needs commits only what no machine can still
            // emit before (C2); a needed one commits everything first.
            if self.barrier_needed(at) {
                self.commit_boundary()?;
            } else {
                self.commit_before(self.watermark())?;
            }
        }
        if let Some(hold) = self.apply_due(host_now)? {
            return Ok(StepOutcome::held(at, hold));
        }
        Ok(self.outcome())
    }

    /// Offer every frame arriving at `now` to its receiver's current boot, in
    /// (sender, sequence, receiver) order. A receiver whose boot has exited,
    /// or that is not switched on until after `now`, drops the frame. A
    /// running receiver takes its frames at the start of its next run, which
    /// starts at `now`, so a blocked one becomes runnable here; one held at a
    /// breakpoint gets that run without a budget. A paused receiver has no
    /// next run, so it admits them now with one zero-budget batch and commit.
    /// Returns whether any frame was due, so that newly generated timeline
    /// items at `now` are processed next.
    fn deliver_frames(&mut self, now: Timestamp) -> Result<bool, Error<M::Error>> {
        let due = self.execution.network.take_due(now.as_nanos());
        if due.is_empty() {
            return Ok(false);
        }
        // Facts of the previous item belong to the current barrier.
        self.flush_events()?;
        let mut receivers = BTreeSet::new();
        let mut offered = Vec::new();
        let position = self.position();
        for delivery in due {
            let entry = &mut self.execution.machines[delivery.to.0];
            if entry.drops_frame(now) {
                self.execution.network.delivery_result(
                    position,
                    delivery.from,
                    delivery.to,
                    delivery.sent,
                    delivery.bytes.len(),
                    true,
                    &mut self.observations.frames,
                );
                continue;
            }
            offered.push((
                delivery.from,
                delivery.to,
                delivery.sent,
                delivery.bytes.len(),
            ));
            entry.inbox.push_back(Input {
                at: now,
                payload: Request::ReceiveFrame {
                    bytes: delivery.bytes,
                },
            });
            receivers.insert(delivery.to);
        }
        // A zero-budget run would only store the frames and report the stop
        // state; the next run, from `now`, does the same before executing.
        let mut admitting = Vec::new();
        for id in receivers {
            let entry = &mut self.execution.machines[id.0];
            if entry.lifecycle.paused() {
                admitting.push(id);
            } else if let StopReason::Blocked { .. } = entry.stopped {
                entry.stopped = StopReason::BoundaryReached;
                entry.reached = now;
                entry.timer = None;
            }
        }
        if let Err(error) = self.run_batch(&admitting, now) {
            self.uncertain_failure();
            return Err(error);
        }
        for (from, to, sent, bytes) in offered {
            self.execution.network.delivery_result(
                position,
                from,
                to,
                sent,
                bytes,
                false,
                &mut self.observations.frames,
            );
        }
        if !admitting.is_empty() {
            self.commit_boundary()?;
        }
        Ok(true)
    }

    /// Apply a partition or its heal to the network at its FIFO turn and
    /// settle it Applied. Links bind to no boot; frames in flight are kept.
    fn apply_links(
        &mut self,
        fault: u32,
        left: &[String],
        right: &[String],
        effect: &crate::oracle::service::Effect,
        handle: Option<String>,
    ) -> Result<(), Error<M::Error>> {
        use crate::oracle::service::Effect;
        let now = self.now().as_nanos();
        let handle = handle.ok_or_else(|| Error::Control("link effect lacks a handle".into()))?;
        let ids = |names: &[String]| {
            names
                .iter()
                .map(|name| self.execution.control.reply_target(name))
                .collect::<Result<Vec<_>, _>>()
        };
        let (left, right) = (
            ids(left).map_err(Error::Control)?,
            ids(right).map_err(Error::Control)?,
        );
        let (changed, network) = match effect {
            Effect::Partition => (
                self.execution.network.partition(handle, &left, &right),
                None,
            ),
            Effect::Unpartition => (self.execution.network.heal(&handle), None),
            Effect::Shape(policy, faults) => (
                self.execution
                    .network
                    .shape(fault, handle, &left, &right, *policy, *faults),
                None,
            ),
            Effect::Unshape => {
                let stats = self.execution.network.unshape(&handle);
                (stats.is_some(), stats)
            }
            _ => (false, None),
        };
        if !changed {
            let _ = self.execution.control.service.execution_failed(
                fault,
                None,
                now,
                "network link state disagrees with its handle".into(),
            );
            self.uncertain_failure();
            return Err(Error::Control("network link effect failed".into()));
        }
        let plans = self
            .execution
            .control
            .invoke_plans(&self.execution.machines, |service, _| {
                service.applied_network(fault, now, network)
            })
            .map_err(Error::Control)?;
        self.control_plans(plans)
    }

    fn apply_connection(
        &mut self,
        fault: u32,
        connection: &Connection,
        effect: &crate::oracle::service::Effect,
        handle: Option<String>,
    ) -> Result<(), Error<M::Error>> {
        use crate::oracle::service::Effect;
        let now = self.now().as_nanos();
        let handle =
            handle.ok_or_else(|| Error::Control("connection effect lacks handle".into()))?;
        if *effect == Effect::Select {
            if let Err(message) = self
                .execution
                .network
                .select(fault, handle, connection.clone())
            {
                let plans = self
                    .execution
                    .control
                    .service
                    .failed_without_effect(fault, now, message)
                    .map_err(|e| Error::Control(e.message))?;
                return self.control_plans(plans);
            }
        } else if *effect == Effect::Unselect {
            if !self.execution.network.unselect(&handle) {
                return Err(Error::Control("selection disagrees with its handle".into()));
            }
        } else {
            return Err(Error::Control(
                "nonconnection effect bound to connection".into(),
            ));
        }
        let plans = self
            .execution
            .control
            .service
            .applied_network(fault, now, None)
            .map_err(|e| Error::Control(e.message))?;
        self.control_plans(plans)
    }

    /// Admit one due host input through the ordinary-control path. A
    /// rejection publishes `InputRejected` and releases the key; admission
    /// publishes `FaultAdmitted` through service notices and queues the
    /// generated effects at the FIFO tail.
    fn admit_input(
        &mut self,
        key: InputKey,
        action: Action,
        handle: Option<FaultHandle>,
        now: Timestamp,
    ) -> Result<(), Error<M::Error>> {
        // Settlements confirmed earlier update the live-key handles first.
        self.stage_notices();
        match Self::input_admission_with_handle(
            &mut self.execution.control,
            &self.execution.machines,
            Some(&self.execution.network),
            &self.execution.inputs,
            &key,
            &action,
            handle.as_ref(),
            now,
        )? {
            Ok((_, plans)) => self.control_plans(plans),
            Err(rejection) => {
                self.execution.inputs.remove(&key);
                self.stage(now, EventKind::InputRejected { key, rejection });
                Ok(())
            }
        }
    }

    /// The provided definition for a reserved spawn, if the host supplied one.
    fn spawn_definition(&self, name: &str) -> Option<usize> {
        self.execution
            .definitions
            .iter()
            .position(|d| d.definition.name == name)
    }

    fn spawn(&mut self, name: &str, fault: u32) -> Result<(), Error<M::Error>> {
        let index = self
            .spawn_definition(name)
            .ok_or_else(|| Error::Control("spawn lacks a provided definition".into()))?;
        let reservation = self
            .execution
            .control
            .reservation(name)
            .ok_or_else(|| Error::Control("unreserved spawn".into()))?;
        if reservation.spec != self.execution.definitions[index].spec {
            return Err(Error::Control(format!(
                "spawn {name} requested a spec that differs from its provided definition"
            )));
        }
        let id = reservation.id;
        if id.0 != self.execution.machines.len() {
            return Err(Error::Control(
                "spawn identity out of insertion order".into(),
            ));
        }
        let machine = (self.factory)(&self.execution.definitions[index].definition)
            .map_err(Error::Construction)?;
        let mut bytes = [0; 8];
        self.execution.rng.fill_bytes(&mut bytes);
        let now = self.now();
        let seed = u64::from_le_bytes(bytes);
        let mut entry = Entry::new(id, machine, seed, now);
        let names = self.execution.control.service.breaks.declared();
        if !names.is_empty() {
            entry.inbox.push_back(Input {
                at: now,
                payload: Request::DeclareBreaks { names },
            });
        }
        self.execution.machines.push(entry);
        let definition = &self.execution.definitions[index].definition;
        let mac = definition.network.as_ref().map(|i| i.mac());
        self.execution
            .network
            .admit(id, &definition.name, seed, definition.network.as_ref());
        self.execution
            .control
            .spawned(name, seed, mac.is_some())
            .map_err(Error::Control)?;
        if self.execution.definitions[index].allow_crashes {
            self.execution.properties.allow_crashes(name.to_owned());
        }
        self.execution.definitions.remove(index);
        self.stage(
            self.now(),
            EventKind::MachineAdded {
                machine: id,
                cause: Cause::Fault(FaultId(fault)),
            },
        );
        Ok(())
    }

    fn next(&self) -> Option<(MachineId, Timestamp)> {
        self.execution
            .machines
            .iter()
            .enumerate()
            .filter_map(|(index, entry)| entry.next().map(|at| (MachineId(index), at)))
            .min_by_key(|&(id, at)| (at, id))
    }

    /// Whether nothing can advance the run: no machine can execute, nothing
    /// is due, no frame is in flight and no finish is pending.
    fn is_quiescent(&self) -> bool {
        self.next().is_none()
            && self.execution.events.is_empty()
            && self.execution.network.is_idle()
            && self.execution.finishing.is_none()
    }

    /// Whether every schedule cuts every machine at `at`: a timeline item or
    /// the end of the run is due then, or a frame arrives then for a paused
    /// receiver, which takes it only at a barrier. At such a barrier
    /// everything staged commits before what is due (C2).
    fn barrier_needed(&self, at: Timestamp) -> bool {
        let receivers = self.lane_receivers();
        self.execution
            .events
            .first_key_value()
            .is_some_and(|(&due, _)| due == at)
            || self.execution.finishing.is_some_and(|(end, _)| end == at)
            || self
                .execution
                .network
                .next_arrival_to(|to| !receivers[to.0])
                .is_some_and(|arrival| arrival == at.as_nanos())
    }

    /// The earliest time anything can still emit output: a machine's next
    /// start, a frame's arrival at a receiver that has not exited, or a
    /// timeline item. Output stamped before it is final in its order; output
    /// at or after it may yet be preceded by another machine's. `None` when
    /// nothing can emit again.
    fn watermark(&self) -> Option<Timestamp> {
        let machines = &self.execution.machines;
        let (limit, needed) = (self.stamp_limit(), self.execution.needed.is_some());
        let started = machines
            .iter()
            .enumerate()
            .filter_map(|(index, entry)| entry.earliest(MachineId(index), limit, needed))
            .min();
        let arrival = self
            .execution
            .network
            .next_arrival_to(|to| !matches!(machines[to.0].stopped, StopReason::Exited { .. }))
            .map(Timestamp::from_nanos);
        let due = self.execution.events.first_key_value().map(|(&at, _)| at);
        started.into_iter().chain(arrival).chain(due).min()
    }

    /// Whether output or an exit waits to be committed.
    fn holds_output(&self) -> bool {
        self.execution.machines.iter().any(|entry| {
            !entry.staged.is_empty()
                || matches!(entry.stopped, StopReason::Exited { .. })
                    && entry
                        .lifecycle
                        .facts()
                        .is_ok_and(|facts| !facts.physically_ended)
        })
    }

    /// The committed-output frontier: the earliest of the watermark and of
    /// every output and exit still held. Everything stamped before it is
    /// committed, and without a new input nothing can still be stamped
    /// before it. `None` when nothing is held and nothing can emit again. It
    /// is read from the machines' positions and staged output, which a
    /// checkpoint carries, so a restored Driver gives the same answer.
    fn committed_before(&self) -> Option<Timestamp> {
        let held = self.execution.machines.iter().flat_map(|entry| {
            let exit = match entry.stopped {
                StopReason::Exited { reached, .. }
                    if entry
                        .lifecycle
                        .facts()
                        .is_ok_and(|facts| !facts.physically_ended) =>
                {
                    Some(reached)
                }
                _ => None,
            };
            entry.staged.iter().map(|output| output.at).chain(exit)
        });
        self.watermark().into_iter().chain(held).min()
    }

    /// Make the current barrier a needed one: every machine is cut here in
    /// every schedule, and what is held commits before anything due or
    /// admitted here (C2).
    fn need_barrier(&mut self) -> Result<(), Error<M::Error>> {
        self.execution.needed = Some(self.now());
        if self.holds_output() {
            self.commit_boundary()?;
        }
        Ok(())
    }

    /// The earliest time a machine can execute in the round: its own next
    /// start, or the arrival of a frame that wakes it inside its lane.
    fn earliest_producer(&self, receivers: &[bool]) -> Option<Timestamp> {
        let (limit, needed) = (self.stamp_limit(), self.execution.needed.is_some());
        let started = self
            .execution
            .machines
            .iter()
            .enumerate()
            .filter_map(|(index, entry)| entry.earliest(MachineId(index), limit, needed))
            .min();
        let woken = self
            .execution
            .network
            .next_arrival_to(|to| {
                receivers[to.0]
                    && !matches!(
                        self.execution.machines[to.0].stopped,
                        StopReason::Exited { .. }
                    )
            })
            .map(Timestamp::from_nanos);
        let earliest = started.into_iter().chain(woken).min()?;
        debug_assert!(
            earliest >= self.stamp_limit(),
            "eligible producer behind now"
        );
        Some(earliest)
    }

    /// The earliest time a run starting now may stamp: what it stamps then
    /// has consequences one floor later, after now. Only a slow clock maps a
    /// continuing run's machine time before now (see `Entry::lower_for`).
    fn stamp_limit(&self) -> Timestamp {
        let back = self.execution.network.latency_ns().saturating_sub(1);
        Timestamp::from_nanos(self.now().as_nanos().saturating_sub(back))
    }

    /// The latest round boundary at which nothing that follows from an
    /// output of the round can be due yet: the earliest time any machine can
    /// execute, or the earliest output staged and not yet committed, plus the
    /// floor. A frame arrives, and every other consequence is scheduled, at
    /// least one floor after its output (C1), so a commit is never late for
    /// either. Positive-budget runs start only at `Entry::next` or at an
    /// arrival in the receiver's lane, so every output in the round is at or
    /// after the earliest of them. Blocked machines that no frame wakes,
    /// paused and exited machines impose none, even with frames arriving for
    /// them. An unrepresentable bound imposes none: no such consequence exists.
    ///
    /// A controller's latency is never below the floor, so this also covers
    /// the guest calls and replies it times.
    fn causal_bound(&self, receivers: &[bool]) -> Option<Timestamp> {
        let staged = self
            .execution
            .machines
            .iter()
            .flat_map(|entry| entry.staged.iter().map(|output| output.at));
        self.earliest_producer(receivers)
            .into_iter()
            .chain(staged)
            .min()?
            .as_nanos()
            .checked_add(self.execution.network.latency_ns())
            .map(Timestamp::from_nanos)
    }

    fn outcome(&self) -> StepOutcome {
        if let Some((at, reason)) = self.execution.finished {
            return StepOutcome::Finished { at, reason };
        }
        let at = self.now();
        if self.is_quiescent() {
            StepOutcome::Blocked { at }
        } else {
            StepOutcome::BarrierReached { at }
        }
    }

    /// Unknown partial effects leave no trustworthy committed lifecycle.
    fn uncertain_failure(&mut self) {
        for entry in &mut self.execution.machines {
            entry.lifecycle.uncertain_failure();
        }
    }

    /// Allow crashes and out-of-memory kills on the named machines (their
    /// `allowCrashes`), which otherwise violate [`DEFAULT_NO_CRASH`] and
    /// [`DEFAULT_NO_OOM`]. Only before the first committed boundary, so every
    /// piece of evidence is judged alike; checkpoints retain them.
    ///
    /// [`DEFAULT_NO_CRASH`]: seedbox_engine_protocol::property::DEFAULT_NO_CRASH
    /// [`DEFAULT_NO_OOM`]: seedbox_engine_protocol::property::DEFAULT_NO_OOM
    pub fn allow_crashes(
        &mut self,
        machines: std::collections::BTreeSet<String>,
    ) -> Result<(), Error<M::Error>> {
        self.check_valid()?;
        if self.execution.boundary_index != 0 {
            return Err(Error::Properties(
                "allowed crashes are set before execution".into(),
            ));
        }
        for name in &machines {
            let control = &self.execution.control;
            if control.target(name).is_err() {
                return Err(Error::UnknownName(name.clone()));
            }
        }
        self.execution.properties = seedbox_engine_core::properties::Ledger::new(machines);
        Ok(())
    }

    /// Stagger the first boots of the machines present before execution,
    /// except the oracle: each waits, switched off, until a time below
    /// `spread` after the start, chosen by its machine seed, and then boots.
    /// Machines therefore start in a seeded order with their monotonic and
    /// boot clocks apart, as machines powered on together never quite are.
    /// A switched-off machine drops the frames that arrive for it. A request
    /// admitted for it earlier (a fault, a guest command) or a resume after a
    /// pause boots it then instead. Delays draw nothing from any stream, so
    /// no other seeded value moves; a zero spread changes nothing. Only once,
    /// before the first committed boundary; checkpoints retain the state.
    // The oracle drives the workload and decides the verdict; it is not one
    // of the replicas whose boot order is being varied, and a delay would only
    // postpone every control call and scheduled fault it makes.
    pub fn stagger_boots(&mut self, spread: Duration) -> Result<(), Error<M::Error>> {
        self.check_valid()?;
        let spread_ns = u64::try_from(spread.as_nanos()).map_err(|_| Error::TimeOverflow)?;
        let now = self.now();
        if self.execution.boundary_index != 0
            || self.execution.machines.iter().any(|entry| {
                entry.powered_on_at.is_some()
                    || entry.position != now
                    || !matches!(entry.stopped, StopReason::BoundaryReached)
            })
        {
            return Err(Error::Control(
                "boots are staggered once, before execution".into(),
            ));
        }
        let oracle = self.execution.oracle;
        for (index, entry) in self.execution.machines.iter_mut().enumerate() {
            let id = MachineId(index);
            let delay = entry
                .rng
                .as_ref()
                .map_or(0, |rng| rng.boot_delay(spread_ns));
            if id == oracle || delay == 0 {
                continue;
            }
            let at = now
                .as_nanos()
                .checked_add(delay)
                .ok_or(Error::TimeOverflow)?;
            entry.power_on_at(id, Timestamp::from_nanos(at))?;
        }
        Ok(())
    }

    /// The identities admitted spawns reserved, with their names, until each
    /// machine joins. A spawn's fault records target its reserved identity
    /// before `MachineAdded` commits it.
    pub fn reserved_machines(&self) -> impl Iterator<Item = (MachineId, &str)> {
        self.execution.control.reserved()
    }

    /// The property findings reduced from every committed boundary so far;
    /// `None` when there are none.
    pub fn properties(&self) -> Option<seedbox_engine_protocol::property::Assessment> {
        self.execution.properties.assessment()
    }

    /// The oracle's exit, once the simulation has completed.
    pub fn finished(&self) -> Option<ExitReason> {
        self.execution.finished.map(|(_, reason)| reason)
    }

    fn check_valid(&self) -> Result<(), Error<M::Error>> {
        if self.execution.failed {
            Err(Error::Failed)
        } else {
            Ok(())
        }
    }

    fn entry(&self, id: MachineId) -> Result<&Entry<M>, Error<M::Error>> {
        self.execution
            .machines
            .get(id.0)
            .ok_or(Error::UnknownMachine(id))
    }
}

/// Scoped access granted by the driver while all machines are stopped.
///
/// This handle cannot be constructed by callers or retained after its callback.
/// It exposes observation and mediated operations, never unrestricted mutable
/// machine access that could invalidate the driver's scheduling state.
pub struct Barrier<'a, M: Machine> {
    driver: &'a mut Driver<M>,
}

impl<M> Barrier<'_, M>
where
    M: Machine,
{
    /// Observe playback and the committed simulation position without progress.
    pub fn playback(&self) -> PlaybackStatus {
        self.driver
            .playback
            .status(self.driver.position(), self.driver.execution.stopped)
    }

    /// Select host pacing from this boundary. This cancels a pending single
    /// quantum and a one-shot pre-fault arm. It never advances simulation time.
    /// An explicit stop cannot be resumed by selecting a running rate.
    pub fn set_rate(&mut self, rate: PlaybackRate) -> Result<(), Error<M::Error>> {
        self.check_running()?;
        let position = self.driver.position();
        self.driver
            .playback
            .set_rate(rate, position, Instant::now());
        Ok(())
    }

    /// While paused, admit execution through exactly the next fixed quantum
    /// boundary. Intermediate barriers, including zero-time actions, do not
    /// consume this admission. Completion becomes visible in `playback()` after
    /// the boundary commits. Early finish cancels the admission; blocking keeps
    /// it pending until input arrives or the caller cancels it with `set_rate`.
    /// A second pending admission is rejected. This clears a pre-fault arm.
    pub fn step_quantum(&mut self) -> Result<(), Error<M::Error>> {
        self.check_running()?;
        if matches!(self.driver.outcome(), StepOutcome::Finished { .. }) {
            return Err(Error::Completed);
        }
        let position = self.driver.position();
        self.driver.playback.step(position)
    }

    /// Run at a positive rate until just before the next effective fault
    /// effect, from any origin: a guest control call or a host input. An
    /// effect is effective when its dispatch check passes at its FIFO turn,
    /// immediately before the driver applies it; this includes
    /// process command dispatch, throttle, heal and spawn. Effects rejected or
    /// made stale (for example by a reboot) at their turn, admissions,
    /// replies, wakes and settlements do not consume the arm.
    ///
    /// The held fault is already admitted, so its record has a fault ID. It
    /// stays at the FIFO front, with all following same-time items pending.
    /// Repeated `step` calls return the same [`StepOutcome::BeforeFault`]
    /// without progress. While held, only observation and playback controls
    /// are allowed through this handle. Selecting a running rate or admitting
    /// a quantum applies the held effect exactly once; rearming while held
    /// applies it and stops before the next effective fault, including at the
    /// same timestamp. The arm is consumed once, even at the current time.
    pub fn pause_before_next_fault(&mut self, rate: PlaybackRate) -> Result<(), Error<M::Error>> {
        self.check_running()?;
        if rate == PlaybackRate::Paused {
            return Err(Error::InvalidRate);
        }
        self.set_rate(rate)?;
        self.driver.playback.before_next = true;
        Ok(())
    }

    /// Permanently stop this driver at its current barrier. This is idempotent
    /// and performs no machine work, crash, or cleanup of committed state.
    /// A running synchronous `step` cannot receive controls through this handle;
    /// callers cooperate by checking cancellation between calls. There is no
    /// promise to interrupt a hung `Machine::run`.
    pub fn stop(&mut self) {
        self.driver.execution.stopped = true;
        self.driver.playback.finish();
        self.driver.playback.before_next = false;
    }

    fn check_running(&self) -> Result<(), Error<M::Error>> {
        if self.driver.execution.finished.is_some() {
            Err(Error::Completed)
        } else if self.driver.execution.stopped {
            Err(Error::Stopped)
        } else {
            Ok(())
        }
    }

    fn check_mutation(&self) -> Result<(), Error<M::Error>> {
        self.check_running()?;
        if self.driver.playback.held.is_some() {
            Err(Error::BeforeFault)
        } else {
            Ok(())
        }
    }

    /// Observe machines in their stable insertion order.
    pub fn machines(&self) -> impl ExactSizeIterator<Item = (MachineId, &M)> {
        self.driver
            .execution
            .machines
            .iter()
            .enumerate()
            .map(|(index, entry)| {
                (
                    MachineId(index),
                    entry.machine.as_ref().expect("stopped machine"),
                )
            })
    }

    pub fn machine(&self, id: MachineId) -> Result<&M, Error<M::Error>> {
        Ok(self
            .driver
            .entry(id)?
            .machine
            .as_ref()
            .expect("stopped machine"))
    }

    /// Read actual stopped-state evidence without granting mutable machine access.
    ///
    /// Works at final `Finished` and permanently stopped boundaries, but never
    /// after a failed step: a machine execution error promises no resumable
    /// stopped state. `None` is unavailable evidence, not a full-state success.
    /// This does not execute work, drain output, or change clocks or RNG state.
    // Evidence transports need a mutable stopped backend; a dedicated
    // operation keeps the barrier's no-execution boundary.
    pub fn state_evidence(
        &mut self,
        id: MachineId,
    ) -> Result<Option<seedbox_machine::machine::StateEvidence>, Error<M::Error>> {
        self.driver.check_valid()?;
        self.driver
            .execution
            .machines
            .get_mut(id.0)
            .ok_or(Error::UnknownMachine(id))?
            .machine
            .as_mut()
            .ok_or(Error::Failed)?
            .state_evidence()
            .map_err(|source| Error::Machine { id, source })
    }

    /// The machine's last stop projected into simulation time. Unlike a
    /// `Machine::run` result, a `Blocked` deadline may equal `reached`. A
    /// machine whose timer came due at the current barrier, or that frames
    /// arrived for, reports `BoundaryReached`: its next run starts there and
    /// takes them first.
    // The projection rounds machine times up to whole
    // simulation nanoseconds so nothing fires early; keeping the strict
    // inequality would need delaying the timer, so the Driver relaxes it here
    // instead of in the machine contract.
    pub fn stopped(&self, id: MachineId) -> Result<StopReason, Error<M::Error>> {
        Ok(self.driver.entry(id)?.stopped)
    }

    /// Observe whether the driver is withholding this machine's execution.
    /// This is separate from its last `StopReason`: paused machines receive no
    /// positive execution budget, but due requests can update their state and
    /// adopt time through zero-budget runs. Exited machines are
    /// never logically paused. Pause and resume are faults: they take effect
    /// at their FIFO turn after admission (see [`Barrier::schedule`]).
    pub fn paused(&self, id: MachineId) -> Result<bool, Error<M::Error>> {
        Ok(self.driver.entry(id)?.lifecycle.paused())
    }

    /// The machines' states and every active fault handle at this barrier:
    /// what the oracle's `inspect` reports, typed. A host that must end
    /// whatever is in force reads it here; handles installed by guest calls
    /// are listed with its own. This reads committed state only: it runs no
    /// machine, draws no RNG and changes no evidence.
    // The oracle can ask the world what is in force; a host deciding a
    // recovery had no way to, short of tracking every origin's settlements.
    pub fn view(&self) -> Result<WorldView, Error<M::Error>> {
        self.driver.check_valid()?;
        self.driver
            .execution
            .control
            .world_view(&self.driver.execution.machines)
            .map_err(Error::Control)
    }

    /// Observe open TCP incarnations observed on the simulated network from
    /// `from` to `to` with incarnation strictly greater than `after`. Reads
    /// committed state only: runs no machine and draws no RNG.
    pub fn connections(
        &self,
        from: &str,
        to: &str,
        after: u64,
    ) -> Result<Vec<Connection>, Error<M::Error>> {
        self.driver.check_valid()?;
        Ok(self.driver.execution.network.connections(from, to, after))
    }

    /// Observe all open TCP incarnations across every distinct pair of named
    /// machines in identity order. Reads committed state only.
    pub fn all_connections(&self) -> Result<Vec<Connection>, Error<M::Error>> {
        let view = self.view()?;
        let names: Vec<&str> = view
            .machines
            .iter()
            .filter_map(|m| m.name.as_deref())
            .collect();
        let mut out = Vec::new();
        for &from in &names {
            for &to in &names {
                if from != to {
                    out.extend(self.driver.execution.network.connections(from, to, 0));
                }
            }
        }
        Ok(out)
    }

    /// Observe committed network counts, open connection count, in-flight
    /// frames, per-machine tx counters, and AFL-style wire-protocol edge
    /// coverage. Strictly observational: runs no machine and draws no RNG.
    pub fn world_footprint(&self) -> Result<WorldFootprint, Error<M::Error>> {
        let open_conns = self.all_connections()?.len();
        let mut fp = self.driver.execution.network.footprint(open_conns);
        fp.per_machine_active_cpu_ns = self
            .driver
            .execution
            .machines
            .iter()
            .map(|e| e.active_cpu_ns)
            .collect();
        fp.per_machine_boundary_hits = self
            .driver
            .execution
            .machines
            .iter()
            .map(|e| e.boundary_hits)
            .collect();
        fp.per_machine_exited = self
            .driver
            .execution
            .machines
            .iter()
            .map(|e| matches!(e.stopped, StopReason::Exited { .. }))
            .collect();
        Ok(fp)
    }

    /// Observe committed per-pair network delivery and drop counters.
    /// Strictly observational: reads checkpointed state without running
    /// machines or drawing RNG.
    pub fn network_pair_counts(&self) -> Result<NetworkPairCountMap, Error<M::Error>> {
        Ok(self.driver.execution.network.pair_counts())
    }

    /// Observe directed machine pairs currently cut by one or more active
    /// partitions. Strictly observational: reads checkpointed state only.
    pub fn active_partition_cuts(
        &self,
    ) -> Result<BTreeSet<(MachineId, MachineId)>, Error<M::Error>> {
        Ok(self.driver.execution.network.active_cuts())
    }

    /// Observe the global network latency floor in nanoseconds. Strictly
    /// observational: reads configured state without running machines or
    /// drawing RNG.
    pub fn network_latency_ns(&self) -> Result<u64, Error<M::Error>> {
        self.driver.check_valid()?;
        Ok(self.driver.execution.network.latency_ns())
    }

    /// Raw per-edge wire-coverage hit counts at this barrier, for computing
    /// exact per-step wire-edge deltas. Strictly observational.
    pub fn wire_edge_counts(&self) -> Result<BTreeMap<u16, u8>, Error<M::Error>> {
        self.driver.check_valid()?;
        Ok(self.driver.execution.network.wire_edge_counts())
    }

    /// Per-handle frame match counts for active network shaping layers.
    /// Strictly observational.
    pub fn layer_match_counts(&self) -> Result<BTreeMap<String, u64>, Error<M::Error>> {
        self.driver.check_valid()?;
        Ok(self.driver.execution.network.layer_match_counts())
    }

    /// Read-only disk epoch telemetry for `id` at this stopped barrier.
    pub fn disk_telemetry(
        &mut self,
        id: MachineId,
    ) -> Result<Option<seedbox_machine::machine::DiskTelemetry>, Error<M::Error>> {
        self.driver.check_valid()?;
        let entry = self
            .driver
            .execution
            .machines
            .get_mut(id.0)
            .ok_or(Error::UnknownMachine(id))?;
        let Some(machine) = entry.machine.as_mut() else {
            return Ok(None);
        };
        machine
            .disk_telemetry()
            .map_err(|source| Error::Machine { id, source })
    }

    /// Preview `(mode, lost_sectors, surviving_state_digest)` for each crash
    /// mode against `id`'s stopped or just-crashed disk store.
    #[allow(clippy::type_complexity)]
    pub fn preview_crash_modes(
        &mut self,
        id: MachineId,
        modes: &[crate::pv::CrashDiskMode],
    ) -> Result<Option<Vec<(crate::pv::CrashDiskMode, u64, String)>>, Error<M::Error>> {
        self.driver.check_valid()?;
        let entry = self
            .driver
            .execution
            .machines
            .get_mut(id.0)
            .ok_or(Error::UnknownMachine(id))?;
        let Some(machine) = entry.machine.as_mut() else {
            return Ok(None);
        };
        machine
            .preview_crash_modes(modes)
            .map_err(|source| Error::Machine { id, source })
    }

    /// How far committed output reaches at this barrier, exclusively: every
    /// output and exit stamped before the returned time has been committed
    /// and published ([`Driver::drain_observations`] returns it), and no
    /// machine can still stamp anything before it unless the host gives the
    /// Driver an input due earlier. Output stamped at it or later may be
    /// held, uncommitted, until a later barrier, also when it is stamped
    /// before the barrier's own time. `None` when nothing is held and,
    /// without another input, nothing can emit again.
    ///
    /// At a barrier every schedule shares (a timeline item or the end of the
    /// run due there, a frame for a paused receiver, an input or
    /// [`Barrier::host_break`] the host gave it) everything emitted so far is
    /// committed, and the frontier is the barrier's time or later. At any
    /// other barrier it is the barrier's time, or the nanosecond before when
    /// a machine with a slow clock has reached the barrier inside a machine
    /// nanosecond that the previous simulation nanosecond shares: what it
    /// emits next may still be stamped there, so every machine's output
    /// stamped there waits. It never trails the barrier by more.
    // A host comparing what two runs published by a time must know how far
    // each run's published output is complete; the barrier's time is not it.
    pub fn committed_before(&self) -> Option<Timestamp> {
        self.driver.committed_before()
    }

    /// Hit the breakpoint `name` from the host. The oracle receives the hit
    /// from `wait_break` like any other, with source `host` and no machine:
    /// a parked `wait_break` returns it at this barrier, otherwise the next
    /// one does, in break ID order with machine hits. It suspends nothing,
    /// publishes no event and ends when it is returned; `resume_break`
    /// refuses its ID as already ended.
    ///
    /// Returns false, and queues nothing, when no oracle has declared `name`
    /// (always on an engine without breakpoints). A waiting host hit is part
    /// of checkpoints and does not prevent one.
    // A host that schedules the faults itself has no other way to tell the
    // oracle that its part is over: the oracle's own deadline is fixed at
    // launch and restored with every checkpoint.
    pub fn host_break(&mut self, name: &str) -> Result<bool, Error<M::Error>> {
        self.check_mutation()?;
        let driver = &mut *self.driver;
        driver.check_valid()?;
        // The hit is an input admitted here: output held at this barrier
        // precedes it.
        let held = driver.need_barrier();
        driver.finish_execution(held)?;
        let now = driver.now().as_nanos();
        let plans = driver
            .execution
            .control
            .service
            .host_break(name, now)
            .map_err(|failure| Error::Control(failure.message))?;
        match plans {
            Some(plans) => {
                driver.control_plans(plans)?;
                Ok(true)
            }
            None => Ok(false),
        }
    }

    /// Arm a one-shot block-request breakpoint on `target` from the host.
    /// Returns `false` when the engine does not support breakpoints or `nth == 0`.
    pub fn break_on_block_request(
        &mut self,
        target: &Target,
        op: crate::pv::DiskOp,
        nth: u64,
    ) -> Result<bool, Error<M::Error>> {
        self.check_mutation()?;
        let driver = &mut *self.driver;
        driver.check_valid()?;
        if nth == 0 {
            return Ok(false);
        }
        let held = driver.need_barrier();
        driver.finish_execution(held)?;
        let view = driver
            .execution
            .control
            .world_view(&driver.execution.machines)
            .map_err(Error::Control)?;
        let machine_id = match target {
            Target::Machine(id) => {
                view.machines
                    .iter()
                    .find(|m| m.id == *id)
                    .ok_or(Error::UnknownMachine(*id))?
                    .id
            }
            Target::Name(name) => {
                view.machines
                    .iter()
                    .find(|m| m.name.as_deref() == Some(name.as_str()))
                    .ok_or_else(|| Error::UnknownName(name.clone()))?
                    .id
            }
        };
        let machine = control::Control::source(machine_id);
        let now = driver.now().as_nanos();
        let plans = driver
            .execution
            .control
            .service
            .host_break_on_block_request(machine, op, nth, now)
            .map_err(|failure| Error::Control(failure.message))?;
        match plans {
            Some(plans) => {
                driver.control_plans(plans)?;
                Ok(true)
            }
            None => Ok(false),
        }
    }

    /// Release a suspended machine/block breakpoint hit from the host.
    pub fn resume_break(&mut self, break_id: u32) -> Result<bool, Error<M::Error>> {
        self.check_mutation()?;
        let driver = &mut *self.driver;
        driver.check_valid()?;
        let held = driver.need_barrier();
        driver.finish_execution(held)?;
        let now = driver.now().as_nanos();
        match driver.execution.control.service.resume_break(break_id, now) {
            Ok((_, plans)) => {
                driver.control_plans(plans)?;
                Ok(true)
            }
            Err(_) => Ok(false),
        }
    }

    /// Supply the definition a [`StepOutcome::NeedsMachine`] requested. Its
    /// name and spec must match an admitted spawn that has none yet, and its
    /// MAC must be new. Nothing is constructed here and no time passes: the
    /// spawn is applied at its FIFO turn by the next step. The definition is
    /// part of checkpoints until then.
    pub fn provide(&mut self, prepared: SpawnDefinition) -> Result<(), Error<M::Error>> {
        self.check_running()?;
        let driver = &mut *self.driver;
        let name = &prepared.definition.name;
        let reservation = driver
            .execution
            .control
            .reservation(name)
            .ok_or_else(|| Error::UnknownName(name.clone()))?;
        if reservation.spec != prepared.spec {
            return Err(Error::Control(format!(
                "provided definition for {name} answers a different spec"
            )));
        }
        if driver.spawn_definition(name).is_some() {
            return Err(Error::DuplicateName(name.clone()));
        }
        if let Some(interface) = &prepared.definition.network {
            if network::reserved(interface.mac(), interface.ipv4().octets()) {
                return Err(Error::ReservedNameserver(name.clone()));
            }
            let others = || {
                driver
                    .execution
                    .definitions
                    .iter()
                    .filter_map(|d| d.definition.network.as_ref())
            };
            let network = &driver.execution.network;
            if network.has_mac(interface.mac()) || others().any(|o| o.mac() == interface.mac()) {
                return Err(Error::DuplicateMac(interface.mac()));
            }
            if network.has_address(interface.ipv4())
                || others().any(|o| o.ipv4() == interface.ipv4())
            {
                return Err(Error::DuplicateAddress(interface.ipv4()));
            }
        }
        driver.execution.definitions.push(prepared);
        Ok(())
    }

    /// Construct and admit a machine at this barrier's time. Construction
    /// failure leaves the existing set unchanged. The returned identity follows
    /// all earlier additions; removal and identity reuse are not supported.
    /// While a guest spawn identity is reserved but not yet dispatched, returns
    /// `Error::SpawnPending` without invoking the factory, drawing a seed or
    /// changing state. Drive the pending spawn before attempting a host addition.
    /// Success publishes `EventKind::MachineAdded` with `Cause::Host`
    /// immediately, so it survives a later error from the same callback.
    pub fn add(
        &mut self,
        machine: impl FnOnce() -> Result<M, M::Error>,
    ) -> Result<MachineId, Error<M::Error>> {
        self.check_mutation()?;
        if self.driver.execution.control.spawn_pending() {
            return Err(Error::SpawnPending);
        }
        let machine = machine().map_err(Error::Construction)?;
        let mut bytes = [0; 8];
        self.driver.execution.rng.fill_bytes(&mut bytes);
        let id = MachineId(self.driver.execution.machines.len());
        let now = self.driver.now();
        let seed = u64::from_le_bytes(bytes);
        self.driver
            .execution
            .machines
            .push(Entry::new(id, machine, seed, now));
        // Host additions have no definition and therefore no interface.
        self.driver.execution.network.admit(id, "", seed, None);
        self.driver.execution.control.add_unnamed(seed);
        self.driver.stage(
            self.driver.now(),
            EventKind::MachineAdded {
                machine: id,
                cause: Cause::Host,
            },
        );
        self.driver.flush_events()?;
        Ok(id)
    }

    /// Capture one machine without changing its scheduling state or running it,
    /// including while paused. The snapshot is in the machine's own time base.
    /// Reconstructing a whole simulation also requires its environment and
    /// driver-owned scheduling/lifecycle state, including each machine's
    /// execution configuration and pause flag observed through `paused`, its
    /// time-base mapping (a pure function of its addition time and its
    /// `Transition::ClockRate` events), its last accepted position and pending
    /// timer in machine time, frames that arrived for it and wait for its next
    /// run, global RNG cursor, the independently continuing RNG cursor and
    /// clock-fault stream cursor of every machine, and the
    /// control timeline: host inputs
    /// scheduled but not yet admitted, live input keys (with the handles they
    /// own), and admitted faults awaiting their effect or settlement. It also
    /// requires the external network: frames in flight with their arrivals,
    /// each ordered pair's loss and jitter cursors and FIFO clock, each
    /// sender's frame sequence, and active partition cuts with their handles.
    /// Use [`Driver::checkpoint`] for that whole-simulation state when the
    /// Driver was constructed with [`Driver::new_seeded`]. A machine-only
    /// snapshot does not supply it: `stopped` exposes rounded simulation-time
    /// conversions, not the exact private machine-time position and timer.
    pub fn snapshot(&mut self, id: MachineId) -> Result<M::Snapshot, Error<M::Error>> {
        if self.driver.execution.finished.is_none() {
            self.check_mutation()?;
        }
        self.driver.entry(id)?;
        self.driver.execution.machines[id.0]
            .machine
            .as_mut()
            .expect("stopped machine")
            .snapshot()
            .map_err(|source| Error::Machine { id, source })
    }

    /// Private test mechanics: queue a raw rate change in the FIFO timeline,
    /// bypassing control policy, for mock machines without control facts.
    #[cfg(test)]
    pub(crate) fn schedule_clock_rate(
        &mut self,
        at: Timestamp,
        id: MachineId,
        rate: ClockRate,
    ) -> Result<(), Error<M::Error>> {
        self.check_mutation()?;
        if at < self.driver.now() {
            return Err(Error::PastTime {
                now: self.driver.now(),
                requested: at,
            });
        }
        self.driver.entry(id)?;
        self.driver
            .execution
            .events
            .entry(at)
            .or_default()
            .push_back(Scheduled::Driver(DriverEvent::SetClockRate {
                machine: id,
                rate,
            }));
        Ok(())
    }

    /// Enqueue a host input: `action` is admitted through the control policy
    /// at `at`, identified by `key`.
    ///
    /// # Enqueue
    ///
    /// This only queues the input. It executes nothing, publishes nothing and
    /// reserves no fault ID, handle or application command ID, so not-yet-due
    /// inputs never shift the IDs guest faults receive. It is allowed only at
    /// a barrier that permits mutation, and checks the request's shape:
    ///
    /// - `at` is not before the current time ([`Error::PastTime`]);
    /// - a [`Target::Machine`] exists ([`Error::UnknownMachine`]); a
    ///   [`Target::Name`] names exactly one machine ([`Error::UnknownName`]);
    ///   a spawn names a declared machine that is not yet admitted
    ///   ([`Error::UnknownName`]);
    /// - a process command's `deadline` is positive and `at + deadline` is
    ///   representable ([`Error::InvalidDeadline`]);
    /// - a realtime step's magnitude is at most 365 days
    ///   ([`Error::InvalidClockStep`]);
    /// - `key` is not live ([`Error::LiveInputKey`]). A key is live while its
    ///   input is pending, while its admitted fault is unsettled, and while the
    ///   handle its admission created is active. The driver keeps only live
    ///   keys; the host owns their history and any wider uniqueness rule.
    ///
    /// An error leaves the queue unchanged. To act "now", schedule at the
    /// current instant: the input is admitted by the next `step`, before any
    /// machine runs.
    ///
    /// # Admission
    ///
    /// When the input reaches the front of the timeline at `at`, in FIFO order
    /// with guest calls and earlier inputs, the control policy admits it
    /// exactly as it admits an ordinary guest control call,
    /// including the availability preflight that rejects pause, resume,
    /// shutdown and process commands for a physically exited, uncrashed target.
    /// Targets resolve and the target's current boot is bound at admission.
    /// No guest call, reply or message is fabricated.
    ///
    /// - Admitted: allocates a fault ID (and a handle for a throttle, drift or
    ///   realtime step) from the
    ///   shared owners and publishes [`EventKind::FaultAdmitted`] with
    ///   [`FaultOrigin::Input`] carrying `key`.
    /// - Rejected: publishes [`EventKind::InputRejected`] with `key`; no fault
    ///   ID is allocated. (A rejected throttle still consumes the handle
    ///   number it drew, as for guest calls.)
    ///
    /// # Execution and completion
    ///
    /// Generated effects join the FIFO tail at the admission time and are
    /// revalidated at their turn, like guest-call effects. Consequently a later
    /// same-time input is admitted before an earlier input's effect applies:
    /// Crash then Reboot of one machine at the same time admits the Crash and
    /// rejects the Reboot (the target is not yet down). Schedule dependent
    /// inputs at a later time, or after observing the settlement. Driver
    /// changes publish [`EventKind::Transition`] with [`Cause::Fault`]. Only
    /// [`SettlementStatus::Applied`] in [`EventKind::FaultSettled`] proves the
    /// change. Every effect is bound to the target's boot at admission; if that
    /// boot ends before the effect's turn (for example, a same-time Reboot
    /// effect applies first), it settles Unavailable or Rejected without
    /// mutating the machine, and its key is released. Process commands and
    /// realtime steps wait for the guest's readiness, are dispatched with a
    /// driver-allocated command ID and settle on acknowledgment; a process
    /// command's `deadline`, or the default 5 s for a realtime step, measured
    /// from admission, bounds dispatch and acknowledgment, and expiry fails the
    /// driver with a Failed settlement, as for guest controls. A guest refusal
    /// of a realtime step settles Rejected without failing the driver (Linux
    /// may refuse an admissible step); a refused process command, or a
    /// malformed, missing or late acknowledgment, is fatal. Accepted work
    /// survives caller loss.
    ///
    /// After oracle completion, a permanent stop or a driver failure, pending
    /// inputs are never admitted and no per-key event is published.
    pub fn schedule(
        &mut self,
        at: Timestamp,
        key: InputKey,
        action: Action,
    ) -> Result<(), Error<M::Error>> {
        self.schedule_as(at, key, action, None)
    }
    /// Queue an explicitly named handle-installing input. The name is carried
    /// through authored admission/prepare/commit; it is not installed afterward.
    /// Active collision is checked at admission and again before effects; named
    /// inputs never consume guest pN numbers. Pending same-text inputs coexist.
    /// Admission rejects a text already Active/Healing/Lost. An apply-time
    /// collision settles Failed without effects or poison, removing only the
    /// losing Pending record; an allocated loser never gets its pN back.
    pub fn schedule_with_handle(
        &mut self,
        at: Timestamp,
        key: InputKey,
        action: Action,
        handle: FaultHandle,
    ) -> Result<(), Error<M::Error>> {
        self.schedule_as(at, key, action, Some(handle))
    }
    fn schedule_as(
        &mut self,
        at: Timestamp,
        key: InputKey,
        action: Action,
        handle: Option<FaultHandle>,
    ) -> Result<(), Error<M::Error>> {
        self.check_mutation()?;
        let driver = &mut *self.driver;
        driver.check_valid()?;
        driver.check_schedule_shape(at, &key, &action)?;
        Driver::<M>::check_named_action(&action, handle.as_ref())?;
        driver
            .execution
            .inputs
            .insert(key.clone(), LiveInput::Pending);
        driver
            .execution
            .events
            .entry(at)
            .or_default()
            .push_back(Scheduled::Control(control::Event::Input {
                key,
                action,
                handle,
            }));
        Ok(())
    }
}

/// Driver setup, execution, or contract failure.
#[derive(Debug)]
pub enum Error<E> {
    /// Invalid named baseline, bandwidth or queue setup.
    NetworkConfiguration(String),
    /// A machine factory failed before its machines were admitted.
    Construction(E),
    /// Definition names must be unique across oracle, initial and provided spawn
    /// definitions.
    DuplicateName(String),
    /// A reserved guest spawn identity prevents host machine addition until dispatch.
    SpawnPending,
    /// Simulation-control policy or correlation failed.
    Control(String),
    /// Property expectations were invalid or set too late.
    Properties(String),
    /// Quantum must be positive and representable in u64 nanoseconds.
    InvalidQuantum,
    /// Committed position counters cannot represent another boundary, or a
    /// sender's frame sequence cannot order another routed frame.
    PositionOverflow,
    /// A quantum can only be admitted while playback is paused.
    NotPaused,
    /// A previously admitted quantum has not completed.
    StepPending,
    /// A pre-fault arm requires a positive playback rate.
    InvalidRate,
    /// Oracle termination was committed; further scheduling is prohibited.
    Completed,
    /// A permanent stop prohibits execution and scheduling changes.
    Stopped,
    /// Only observation and playback controls are allowed before a held fault.
    BeforeFault,
    /// Drain existing zero-time work before proposing or committing a live input.
    DueWorkPending,
    /// A policy-rejected live proposal cannot be committed.
    InvalidRequest,
    /// The exact prepared position or projected admission outcome changed.
    PreparedInputMismatch,
    /// No machine (or admitted spawn) has exactly this name.
    UnknownName(String),
    /// A process command deadline must be positive and representable after
    /// its scheduled time.
    InvalidDeadline(Duration),
    /// A realtime step's magnitude exceeds 365 days (including `i64::MIN`).
    InvalidClockStep(std::num::NonZeroI64),
    /// This input key is live: pending, unsettled or owning an active handle.
    LiveInputKey(InputKey),
    /// The next full quantum boundary, or a frame's arrival, cannot be
    /// represented.
    TimeOverflow,
    /// The execution context factory failed.
    Context(E),
    /// Execution panicked; the machine is not resumable.
    Panicked {
        id: MachineId,
    },
    PastTime {
        now: Timestamp,
        requested: Timestamp,
    },
    UnknownMachine(MachineId),
    BootOverflow {
        id: MachineId,
    },
    Machine {
        id: MachineId,
        source: E,
    },
    InvalidStop {
        id: MachineId,
        stopped: StopReason,
    },
    /// A machine emitted beyond the stop it returned. The driver discards the
    /// failed batch's staged outputs and prohibits further execution.
    InvalidOutput {
        id: MachineId,
        at: Timestamp,
        reached: Timestamp,
    },
    /// A machine's time base cannot represent a required simulation time.
    ClockOverflow {
        id: MachineId,
    },
    /// Two definitions share one MAC address.
    DuplicateMac(crate::definition::MacAddress),
    /// Two definitions share one IPv4 address, which the nameserver answers.
    DuplicateAddress(std::net::Ipv4Addr),
    /// A definition's interface claims the simulated nameserver's MAC or address.
    ReservedNameserver(String),
    /// A machine emitted a frame without a network interface, or outside the
    /// frame bounds. The failed batch publishes nothing.
    InvalidFrame {
        id: MachineId,
    },
    /// The arbitrary simulation RNG supplied to new has no capture contract.
    CheckpointUnsupported,
    /// Stopped-boundary bookkeeping is inconsistent; no callbacks were invoked.
    InvalidCheckpoint(&'static str),
    /// A backend's boot-end payload violated committed identity or lifecycle.
    InvalidBootEnd {
        id: MachineId,
        detail: &'static str,
    },
    /// A scheduler bug: something new would be due at `at`, before now or
    /// before the time `machine` has already reached (`reached`). The run
    /// fails instead of silently diverging.
    Causality {
        machine: Option<MachineId>,
        at: Timestamp,
        reached: Timestamp,
    },
    /// A previous step failed; further execution is prohibited.
    Failed,
}

impl<E: fmt::Display> fmt::Display for Error<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::DuplicateName(name) => write!(f, "duplicate machine definition name: {name}"),
            Self::SpawnPending => {
                f.write_str("host addition must wait for pending guest spawn dispatch")
            }
            Self::Control(message) => write!(f, "simulation control: {message}"),
            Self::Properties(message) => write!(f, "guest properties: {message}"),
            Self::InvalidQuantum => {
                f.write_str("quantum must be positive and fit in u64 nanoseconds")
            }
            Self::PositionOverflow => f.write_str("simulation position counter overflow"),
            Self::NotPaused => f.write_str("playback must be paused before admitting a quantum"),
            Self::StepPending => f.write_str("a quantum admission is already pending"),
            Self::InvalidRate => f.write_str("pre-fault playback rate must be positive"),
            Self::Completed => f.write_str("simulation has completed"),
            Self::Stopped => f.write_str("driver has been permanently stopped"),
            Self::BeforeFault => {
                f.write_str("only playback controls are allowed before the held fault")
            }
            Self::UnknownName(name) => write!(f, "no unique machine named {name:?}"),
            Self::InvalidClockStep(nanoseconds) => {
                write!(f, "realtime step {nanoseconds} ns exceeds 365 days")
            }
            Self::InvalidDeadline(deadline) => {
                write!(f, "process command deadline {deadline:?} is invalid")
            }
            Self::NetworkConfiguration(message) => write!(f, "network configuration: {message}"),
            Self::LiveInputKey(key) => write!(f, "input key {key} is still live"),
            Self::TimeOverflow => f.write_str("quantum boundary exceeds the simulation time range"),
            Self::Context(source) => write!(f, "execution context: {source}"),
            Self::Panicked { id } => write!(f, "machine {} panicked during execution", id.0),
            Self::Construction(source) => write!(f, "machine construction: {source}"),
            Self::PastTime { now, requested } => write!(
                f,
                "time {} precedes current time {}",
                requested.as_nanos(),
                now.as_nanos()
            ),
            Self::BootOverflow { id } => write!(f, "machine {id:?} boot generation overflow"),
            Self::UnknownMachine(id) => write!(f, "unknown machine {}", id.0),
            Self::Machine { id, source } => write!(f, "machine {}: {source}", id.0),
            Self::InvalidStop { id, stopped } => {
                write!(f, "machine {} returned an invalid stop: {stopped:?}", id.0)
            }
            Self::InvalidOutput { id, at, reached } => write!(
                f,
                "machine {} emitted output at {} beyond returned stop {}",
                id.0,
                at.as_nanos(),
                reached.as_nanos()
            ),
            Self::ClockOverflow { id } => {
                write!(
                    f,
                    "machine {} time base exceeds its representable range",
                    id.0
                )
            }
            Self::DuplicateMac(mac) => write!(f, "duplicate machine MAC address: {mac}"),
            Self::DuplicateAddress(address) => {
                write!(f, "duplicate machine IPv4 address: {address}")
            }
            Self::ReservedNameserver(name) => write!(
                f,
                "machine {name} uses the simulated nameserver's MAC or IPv4 address"
            ),
            Self::InvalidFrame { id } => write!(
                f,
                "machine {} emitted a frame without an interface or outside frame bounds",
                id.0
            ),
            Self::CheckpointUnsupported => f.write_str(
                "driver checkpoint requires new_seeded; arbitrary RNG state cannot be captured",
            ),
            Self::InvalidCheckpoint(message) => write!(f, "invalid driver checkpoint: {message}"),
            Self::DueWorkPending => {
                f.write_str("work due now must be drained before live admission")
            }
            Self::InvalidRequest => f.write_str("cannot commit a rejected input proposal"),
            Self::PreparedInputMismatch => {
                f.write_str("prepared input differs from current admission")
            }
            Self::InvalidBootEnd { id, detail } => {
                write!(f, "machine {}: invalid boot-end evidence: {detail}", id.0)
            }
            Self::Causality {
                machine,
                at,
                reached,
            } => {
                write!(f, "scheduler bug: work due at {}", at.as_nanos())?;
                match machine {
                    Some(id) => write!(f, " after machine {} reached {}", id.0, reached.as_nanos()),
                    None => write!(f, " before current time {}", reached.as_nanos()),
                }
            }
            Self::Failed => f.write_str("driver cannot execute after a failed step"),
        }
    }
}

impl<E: std::error::Error + 'static> std::error::Error for Error<E> {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Construction(source) | Self::Machine { source, .. } | Self::Context(source) => {
                Some(source)
            }
            _ => None,
        }
    }
}

/// Why a driver returned control at a simulation-wide barrier.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StepOutcome {
    /// Playback withholds execution because it is paused or a limited rate is
    /// waiting for host time. `Barrier::playback` distinguishes those states.
    /// The suggested delay is bounded for servicing controls; `step` never sleeps.
    Waiting { at: Timestamp, delay: Duration },
    /// This admitted fault's effect is held and has not been applied: either
    /// the arm was consumed, or due-only admission held an unarmed paused effect.
    /// Repeated calls while paused return the same position and fault.
    BeforeFault {
        at: Timestamp,
        fault: Box<FaultRecord>,
    },
    /// An admitted spawn reached its effect turn without a definition. Time
    /// has not advanced past `at` and the spawn has not been applied. Prepare
    /// the requested spec, pass it to [`Barrier::provide`] and step again.
    /// Repeated calls return the same request until then.
    NeedsMachine {
        at: Timestamp,
        request: Box<SpawnRequest>,
    },
    /// A permanent stop was requested at a barrier. No machine has been crashed.
    Stopped { at: Timestamp },
    /// Further work is runnable or has a known future scheduling time.
    BarrierReached { at: Timestamp },
    /// Unfinished machines can make no progress without new external input.
    /// Frames in flight are pending work, so they prevent this outcome.
    Blocked { at: Timestamp },
    /// Oracle termination was committed: its main application produced an
    /// outcome or a successful Stop acknowledgment, or its machine exited.
    /// An application outcome reports ProgramExit while its guest may remain alive. A confirmed
    /// application Stop reports Shutdown without claiming that its machine exited.
    /// Other machines and queued work remain stopped. This result is permanent;
    /// committed events remain available through `Driver::drain_observations`.
    Finished { at: Timestamp, reason: ExitReason },
}

impl StepOutcome {
    fn held(at: Timestamp, hold: due::Hold) -> Self {
        match hold {
            due::Hold::Fault(fault) => Self::BeforeFault {
                at,
                fault: Box::new(fault),
            },
            due::Hold::Machine(request) => Self::NeedsMachine {
                at,
                request: Box::new(request),
            },
        }
    }
}

#[cfg(test)]
mod boot_stagger_tests;
#[cfg(test)]
mod break_tests;
#[cfg(test)]
mod external_work_tests;
#[cfg(test)]
mod network_tests;
#[cfg(test)]
mod queue_tests;
#[cfg(test)]
mod spawn_tests;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod view_tests;

#[cfg(test)]
mod execution_tests;

#[cfg(test)]
pub(crate) mod fixture;

#[cfg(test)]
mod clock_fault_tests;
#[cfg(test)]
mod clock_tests;
#[cfg(test)]
mod control_failure_tests;
#[cfg(test)]
mod control_timer_tests;
#[cfg(test)]
mod device_fault_tests;
#[cfg(test)]
mod evidence_tests;
#[cfg(test)]
mod guest_command_tests;
#[cfg(test)]
mod oracle_correlation_tests;
#[cfg(test)]
mod properties_tests;

mod persist;
