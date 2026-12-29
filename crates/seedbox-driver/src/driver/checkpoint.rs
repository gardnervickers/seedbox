//! Typed, in-memory stopped-boundary continuation. No persistence format.
use super::*;
mod codec;

#[cfg(test)]
mod checkpoint_tests;
#[cfg(test)]
mod controller_tests;

/// An independently owned, stopped simulation capture.
///
/// This retains all Driver-owned deterministic state,
/// plus each machine's opaque snapshot. It does not retain execution
/// contexts, factories, wall-clock anchors or any observation history, buffers,
/// capacities, omissions or stream cursors. Restore starts a fresh, empty
/// observer session; capture leaves the source session intact.
/// Captures can be borrowed repeatedly after the source Driver is destroyed;
/// machine snapshots need not implement Clone or a serialization trait.
/// This type is not a persistence/export format.
// Machine captures cannot retain private scheduler state. This opaque
// aggregate supplies continuation without exposing fields or expanding the
// Machine contract with Driver or persistence requirements.
pub struct Checkpoint<S> {
    now: Timestamp,
    rng: SeededRng,
    quantum_ns: u64,
    origin: Timestamp,
    machines: Vec<Entry<S>>,
    events: BTreeMap<Timestamp, VecDeque<Scheduled>>,
    boundary_index: u64,
    stopped: bool,
    playback: playback::PlaybackIntent,
    oracle: MachineId,
    needed: Option<Timestamp>,
    finishing: Option<(Timestamp, ExitReason)>,
    finished: Option<(Timestamp, ExitReason)>,
    oracle_stops: BTreeSet<(u64, NonZeroU32)>,
    control: control::Control,
    inputs: BTreeMap<InputKey, LiveInput>,
    definitions: Vec<SpawnDefinition>,
    network: network::Network,
    properties: seedbox_engine_core::properties::Ledger,
}

impl<S> Checkpoint<S> {
    /// The immutable simulated timeslice retained by this capture.
    // Restore adapters validate their requested timeslice against this before
    // native work; envelope metadata alone cannot establish agreement.
    pub fn quantum(&self) -> Duration {
        Duration::from_nanos(self.quantum_ns)
    }

    /// Machines whose crashes and out-of-memory kills the capture allows,
    /// including spawned ones. A restored Driver cannot change this set.
    pub fn allowed_crashes(&self) -> &BTreeSet<String> {
        self.properties.allowed_crashes()
    }

    /// Captured guest-control authority and latency. None is the SDK contract;
    /// an explicit absent controller disables all guest callers.
    pub fn controller_setup(&self) -> Option<ControllerSetup> {
        self.control.controller
    }

    /// Captured Driver identities and declared names, in machine insertion order.
    /// Anonymous machines added through the low-level SDK have no name. This
    /// borrows only the retained control ledger: it never touches native
    /// snapshots or requires them to implement Clone or a serialization trait.
    // Restore adapters validate their name bindings against this before native
    // callbacks; the service envelope is not authority for the captured ledger.
    pub fn machine_names(&self) -> impl ExactSizeIterator<Item = (MachineId, Option<&str>)> {
        self.control.machine_names()
    }

    /// Transform each machine snapshot in parallel (preserving exact Driver state
    /// and machine insertion order), e.g. to detach retained worker snapshots for
    /// lock-free cross-lane restores.
    pub fn try_map_snapshots_parallel<U, E>(
        &self,
        f: impl Fn(&S) -> Result<U, E> + Sync,
    ) -> Result<Checkpoint<U>, E>
    where
        S: Sync,
        U: Send,
        E: Send,
    {
        let mapped: Vec<Result<U, E>> = if self.machines.len() <= 1 {
            self.machines
                .iter()
                .map(|entry| f(entry.machine.as_ref().expect("validated snapshot")))
                .collect()
        } else {
            std::thread::scope(|scope| {
                let f = &f;
                let mut entries = self.machines.iter();
                let first = entries.next().expect("len > 1");
                let handles: Vec<_> = entries
                    .map(|entry| {
                        scope.spawn(move || f(entry.machine.as_ref().expect("validated snapshot")))
                    })
                    .collect();
                let first_res = f(first.machine.as_ref().expect("validated snapshot"));
                let mut results = Vec::with_capacity(handles.len() + 1);
                results.push(first_res);
                for handle in handles {
                    results.push(
                        handle
                            .join()
                            .unwrap_or_else(|payload| std::panic::resume_unwind(payload)),
                    );
                }
                results
            })
        };
        let mapped: Vec<U> = mapped.into_iter().collect::<Result<_, _>>()?;
        let machines = self
            .machines
            .iter()
            .zip(mapped)
            .map(|(entry, snap)| entry.with_machine(snap))
            .collect();
        Ok(Checkpoint {
            now: self.now,
            rng: self.rng.clone(),
            quantum_ns: self.quantum_ns,
            origin: self.origin,
            machines,
            events: self.events.clone(),
            boundary_index: self.boundary_index,
            stopped: self.stopped,
            playback: self.playback.clone(),
            oracle: self.oracle,
            needed: self.needed,
            finishing: self.finishing,
            finished: self.finished,
            oracle_stops: self.oracle_stops.clone(),
            control: self.control.clone(),
            inputs: self.inputs.clone(),
            definitions: self.definitions.clone(),
            network: self.network.clone(),
            properties: self.properties.clone(),
        })
    }
}

/// A failed streaming capture, preserving the machine or mapper error type.
/// No partial checkpoint is returned. External mapper side effects remain owned
/// by the caller; this error does not imply rollback of files or publication.
#[derive(Debug)]
pub enum CheckpointMapError<C, E> {
    /// Boundary validation or machine snapshot capture failed.
    Capture(Error<C>),
    /// The caller's snapshot mapper failed.
    Map(E),
}

impl<C: fmt::Display, E: fmt::Display> fmt::Display for CheckpointMapError<C, E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Capture(error) => write!(f, "checkpoint capture: {error}"),
            Self::Map(error) => write!(f, "checkpoint snapshot mapping: {error}"),
        }
    }
}

impl<C: std::error::Error + 'static, E: std::error::Error + 'static> std::error::Error
    for CheckpointMapError<C, E>
{
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Capture(error) => Some(error),
            Self::Map(error) => Some(error),
        }
    }
}

impl<T> Entry<T> {
    /// Copy only stopped bookkeeping, supplying the independently owned machine.
    pub(super) fn with_machine<U>(&self, machine: U) -> Entry<U> {
        Entry {
            machine: Some(machine),
            rng: self.rng.clone(),
            lifecycle: self.lifecycle.clone(),
            time: self.time,
            position: self.position,
            timer: self.timer,
            reached: self.reached,
            stopped: self.stopped,
            inbox: self.inbox.clone(),
            staged: self.staged.clone(),
            last_ended_published: self.last_ended_published,
            powered_on_at: self.powered_on_at,
            active_cpu_ns: self.active_cpu_ns,
            boundary_hits: self.boundary_hits,
        }
    }
}

/// Typed captures have no external decoder or public mutation. Check the
/// stopped structural invariants before any user callback; nested policy state
/// is copied intact, not reconstructed from presentation events.
fn validate<T>(
    now: Timestamp,
    quantum_ns: u64,
    origin: Timestamp,
    oracle: MachineId,
    machines: &[Entry<T>],
    control: &control::Control,
    network: &network::Network,
) -> Result<(), &'static str> {
    if quantum_ns == 0 || origin > now {
        return Err("invalid quantum boundary");
    }
    if oracle.0 >= machines.len() {
        return Err("missing oracle");
    }
    if !control.checkpoint_size(machines.len()) || !network.checkpoint_size(machines.len()) {
        return Err("machine identity tables differ");
    }
    if control.service.breaks.any_suspended() {
        return Err("machine suspended at a breakpoint");
    }
    for entry in machines {
        // A hit held at a barrier nothing needs has not reached the service
        // yet, but its machine is already suspended.
        if entry.staged.iter().any(|output| {
            matches!(
                output.payload,
                Response::Break { .. } | Response::BlockRequestHeld { .. }
            )
        }) {
            return Err("machine suspended at a breakpoint");
        }
        if entry.machine.is_none() || entry.rng.is_none() {
            return Err("machine or RNG is still owned by a run");
        }
        // Paused, blocked and exited machines may lag shared time so far that
        // mapping `now` into their time base is no longer representable. No run
        // requires that conversion yet; capture must not reject a valid source.
        if entry
            .last_ended_published
            .is_some_and(|boot| boot > entry.lifecycle.boot())
        {
            return Err("retired boot exceeds committed lifecycle ordinal");
        }
        if entry.reached > now || entry.time.anchor() > now.as_nanos() {
            return Err("invalid stopped machine position");
        }
    }
    Ok(())
}

impl<M> Driver<M>
where
    M: Machine,
{
    /// Construct a capturable Driver using the existing deterministic seeded stream.
    ///
    /// All construction, seed-assignment and execution semantics are those of
    /// [`Self::new`]; the simulation RNG is owned concretely so its exact byte
    /// cursor can be captured. The same seed and subsequent inputs produce the
    /// same results as new supplied with the same SeededRng algorithm. A plain
    /// [`NetworkConfig`] uses default queue policies without frame observation;
    /// a [`NetworkSetup`] supplies validated baseline/queue policies and opt-in
    /// bounded frame observation, and invalid prepared endpoint membership fails
    /// before context/factory work.
    // An arbitrary RngStream has no capture contract; owning the seeded stream
    // enables exact continuation without changing RngStream, guessing its
    // algorithm, or recording/replaying random requests. `new` keeps that
    // generality for scripted test and example streams only.
    #[allow(clippy::too_many_arguments)]
    pub fn new_seeded(
        start: Timestamp,
        quantum: Duration,
        seed: u64,
        context: impl FnOnce() -> Result<M::Context, M::Error>,
        oracle: MachineDefinition,
        machines: Vec<MachineDefinition>,
        prepared: Vec<SpawnDefinition>,
        network: impl Into<NetworkSetup>,
        factory: impl FnMut(&MachineDefinition) -> Result<M, M::Error> + Send + 'static,
    ) -> Result<Self, Error<M::Error>> {
        Self::construct(
            start,
            quantum,
            SimulationRng::Seeded(SeededRng::new(seed)),
            context,
            oracle,
            machines,
            prepared,
            network.into(),
            factory,
        )
    }

    /// Capture the current valid stopped boundary without executing simulation work.
    ///
    /// Paused, held-before-fault, permanently stopped and completed simulations
    /// retain their logical state; capture never resumes them. The capture owns
    /// exact scheduling, control, network and RNG state. Observation
    /// history and external construction authority remain the caller's concern.
    ///
    /// Drivers constructed with an arbitrary RNG through [`Self::new`] return
    /// [`Error::CheckpointUnsupported`] before invoking any machine. A poisoned
    /// Driver rejects capture. If any machine capture fails, no whole capture is
    /// returned; partial captures are dropped and the valid source remains at
    /// the same simulation state, as required by [`Machine::snapshot`]. Capture
    /// does not flush, drain or republish observations and is not persistence.
    // Only the Driver owns the exact private continuation state; capturing it
    // here avoids rounded reconstruction from observations or a second
    // scheduler above Machine.
    pub fn checkpoint(&mut self) -> Result<Checkpoint<M::Snapshot>, Error<M::Error>> {
        match self.checkpoint_map(Ok::<_, std::convert::Infallible>) {
            Ok(checkpoint) => Ok(checkpoint),
            Err(CheckpointMapError::Capture(error)) => Err(error),
            Err(CheckpointMapError::Map(never)) => match never {},
        }
    }

    /// Like [`Self::checkpoint`], capturing machine snapshots concurrently when
    /// there is more than one machine.
    ///
    /// Preserves the exact validity checks, machine index order, and lowest-index
    /// error reporting of [`Self::checkpoint`]. Useful when machines are backed
    /// by independent worker processes whose snapshots can overlap in host time.
    pub fn checkpoint_parallel(&mut self) -> Result<Checkpoint<M::Snapshot>, Error<M::Error>>
    where
        M: Send,
        M::Snapshot: Send,
        M::Error: Send,
    {
        if self.execution.machines.len() <= 1 {
            return self.checkpoint();
        }
        self.check_valid()?;
        let SimulationRng::Seeded(rng) = &self.execution.rng else {
            return Err(Error::CheckpointUnsupported);
        };
        validate(
            self.now(),
            self.execution.quantum_ns,
            self.execution.origin,
            self.execution.oracle,
            &self.execution.machines,
            &self.execution.control,
            &self.execution.network,
        )
        .map_err(Error::InvalidCheckpoint)?;
        let rng = rng.clone();
        let snapshots: Vec<Result<M::Snapshot, Error<M::Error>>> = std::thread::scope(|scope| {
            let mut entries = self.execution.machines.iter_mut().enumerate();
            let first = entries.next().expect("len > 1");
            let handles: Vec<_> = entries
                .map(|(index, entry)| {
                    scope.spawn(move || {
                        entry
                            .machine
                            .as_mut()
                            .expect("validated stopped machine")
                            .snapshot()
                            .map_err(|source| Error::Machine {
                                id: MachineId(index),
                                source,
                            })
                    })
                })
                .collect();
            let first_res = first
                .1
                .machine
                .as_mut()
                .expect("validated stopped machine")
                .snapshot()
                .map_err(|source| Error::Machine {
                    id: MachineId(first.0),
                    source,
                });
            let mut results = Vec::with_capacity(handles.len() + 1);
            results.push(first_res);
            for handle in handles {
                results.push(
                    handle
                        .join()
                        .unwrap_or_else(|payload| std::panic::resume_unwind(payload)),
                );
            }
            results
        });
        let snapshots: Vec<M::Snapshot> = snapshots.into_iter().collect::<Result<_, _>>()?;
        let machines = self
            .execution
            .machines
            .iter()
            .zip(snapshots)
            .map(|(entry, snapshot)| entry.with_machine(snapshot))
            .collect();
        Ok(Checkpoint {
            now: self.now(),
            rng,
            machines,
            quantum_ns: self.execution.quantum_ns,
            origin: self.execution.origin,
            events: self.execution.events.clone(),
            boundary_index: self.execution.boundary_index,
            stopped: self.execution.stopped,
            playback: self.playback.checkpoint(),
            oracle: self.execution.oracle,
            needed: self.execution.needed,
            finishing: self.execution.finishing,
            finished: self.execution.finished,
            oracle_stops: self.execution.oracle_stops.clone(),
            control: self.execution.control.clone(),
            inputs: self.execution.inputs.clone(),
            definitions: self.execution.definitions.clone(),
            network: self.execution.network.clone(),
            properties: self.execution.properties.clone(),
        })
    }

    /// Capture and immediately map each machine snapshot at the current boundary.
    ///
    /// All validity checks used by [`Self::checkpoint`] precede the first capture
    /// or mapper call. Machines are captured in insertion order; each successful
    /// snapshot moves into `map` exactly once, before the next machine is captured.
    /// The Driver retains only the mapped results, not earlier native snapshots.
    /// A mapper that serializes and drops its input can therefore limit retained
    /// backend snapshots to one. A snapshot may itself allocate; mapped results
    /// may retain snapshots, and Rust metadata/future definitions still take space.
    /// This is not a bound on whole-process memory or an allocation-free operation.
    ///
    /// The result owns the same exact continuing state as
    /// `checkpoint`, without Clone or serialization bounds on snapshots. No guest
    /// runs, RNG draws, factory calls, admission or source execution changes occur.
    /// Paused, held, stopped and completed boundaries are preserved, not resumed.
    ///
    /// Capture and mapper failures are distinguished by [`CheckpointMapError`].
    /// Either failure stops further captures/mappings and drops partial mapped
    /// results and owned capture bookkeeping; no partial checkpoint is returned
    /// and there is no retry. A capture error preserves the source under
    /// [`Machine::snapshot`]'s contract; a mapper error leaves the source at the
    /// same boundary. This does not permit resuming a failed [`Machine::run`].
    /// External I/O side effects, rollback and manifest publication belong entirely
    /// to the caller: this operation neither publishes nor removes their artifacts.
    // Mapping inside the capture loop lets caller-owned codecs stream each
    // snapshot instead of retaining every native RAM image until capture ends,
    // without expanding Machine or imposing a resource admission ceiling.
    pub fn checkpoint_map<S, E>(
        &mut self,
        mut map: impl FnMut(M::Snapshot) -> Result<S, E>,
    ) -> Result<Checkpoint<S>, CheckpointMapError<M::Error, E>> {
        let capture = CheckpointMapError::Capture;
        self.check_valid().map_err(capture)?;
        let SimulationRng::Seeded(rng) = &self.execution.rng else {
            return Err(capture(Error::CheckpointUnsupported));
        };
        validate(
            self.now(),
            self.execution.quantum_ns,
            self.execution.origin,
            self.execution.oracle,
            &self.execution.machines,
            &self.execution.control,
            &self.execution.network,
        )
        .map_err(|error| capture(Error::InvalidCheckpoint(error)))?;
        let rng = rng.clone();
        let machines = self
            .execution
            .machines
            .iter_mut()
            .enumerate()
            .map(|(index, entry)| {
                let snapshot = entry
                    .machine
                    .as_mut()
                    .expect("validated stopped machine")
                    .snapshot()
                    .map_err(|source| {
                        capture(Error::Machine {
                            id: MachineId(index),
                            source,
                        })
                    })?;
                let mapped = map(snapshot).map_err(CheckpointMapError::Map)?;
                Ok(entry.with_machine(mapped))
            })
            .collect::<Result<_, CheckpointMapError<M::Error, E>>>()?;
        Ok(Checkpoint {
            now: self.now(),
            rng,
            machines,
            quantum_ns: self.execution.quantum_ns,
            origin: self.execution.origin,
            events: self.execution.events.clone(),
            boundary_index: self.execution.boundary_index,
            stopped: self.execution.stopped,
            playback: self.playback.checkpoint(),
            oracle: self.execution.oracle,
            needed: self.execution.needed,
            finishing: self.execution.finishing,
            finished: self.execution.finished,
            oracle_stops: self.execution.oracle_stops.clone(),
            control: self.execution.control.clone(),
            inputs: self.execution.inputs.clone(),
            definitions: self.execution.definitions.clone(),
            network: self.execution.network.clone(),
            properties: self.execution.properties.clone(),
        })
    }

    /// Construct a new stopped Driver by borrowing an independently owned capture.
    ///
    /// The context is constructed as for [`Self::new`]. Structural validation precedes all
    /// callbacks. The restore callback is called once per snapshot in identity
    /// order and must reconstruct it without executing guest work or changing
    /// the capture. No initial machine factory is called and no seed is drawn.
    /// On failure, temporary machines and the context are dropped; the
    /// source and capture are unchanged. Playback keeps its logical gates and
    /// pending step target but starts a new host pacing anchor.
    ///
    /// The caller supplies matching backend executables/resources through the
    /// restore callback, and matching future construction/configuration authority
    /// through the future factory. In particular, a stateful FnMut factory must
    /// be supplied at its captured logical construction position, not restarted
    /// at its original initial-call count. Contexts/factories must not introduce
    /// host timing into simulation behavior. These external
    /// obligations are not serialized or validated by this typed capture.
    /// Observation history is not restored. Service input-program cursors must be retained
    /// separately by the host; this operation alone is not checkpoint export.
    // Opaque backend restore callbacks supply native resources without a
    // common Machine constructor. Building a new Driver makes partial restore
    // failure cleanable without mutating a live Driver in place.
    pub fn from_checkpoint(
        checkpoint: &Checkpoint<M::Snapshot>,
        context: impl FnOnce() -> Result<M::Context, M::Error>,
        mut restore: impl FnMut(&M::Snapshot) -> Result<M, M::Error>,
        factory: impl FnMut(&MachineDefinition) -> Result<M, M::Error> + Send + 'static,
    ) -> Result<Self, Error<M::Error>> {
        validate(
            checkpoint.now,
            checkpoint.quantum_ns,
            checkpoint.origin,
            checkpoint.oracle,
            &checkpoint.machines,
            &checkpoint.control,
            &checkpoint.network,
        )
        .map_err(Error::InvalidCheckpoint)?;
        let host = Host::new(context)?;
        let machines = checkpoint
            .machines
            .iter()
            .enumerate()
            .map(|(index, entry)| {
                let machine = restore(entry.machine.as_ref().expect("validated snapshot"))
                    .map_err(|source| Error::Machine {
                        id: MachineId(index),
                        source,
                    })?;
                Ok(entry.with_machine(machine))
            })
            .collect::<Result<_, Error<M::Error>>>()?;
        Ok(Self {
            execution: ExecutionState {
                clock: Arc::new(SimulationClock::new(checkpoint.now.as_nanos())),
                rng: SimulationRng::Seeded(checkpoint.rng.clone()),
                quantum_ns: checkpoint.quantum_ns,
                origin: checkpoint.origin,
                machines,
                events: checkpoint.events.clone(),
                boundary_index: checkpoint.boundary_index,
                failed: false,
                stopped: checkpoint.stopped,
                oracle: checkpoint.oracle,
                needed: checkpoint.needed,
                finishing: checkpoint.finishing,
                finished: checkpoint.finished,
                oracle_stops: checkpoint.oracle_stops.clone(),
                control: checkpoint.control.clone(),
                inputs: checkpoint.inputs.clone(),
                definitions: checkpoint.definitions.clone(),
                network: checkpoint.network.clone(),
                properties: checkpoint.properties.clone(),
                engine: None,
            },
            host,
            observations: ObservationState::default(),
            playback: Playback::from_intent(checkpoint.playback.clone()),
            factory: Box::new(factory),
            stops: Default::default(),
        })
    }

    /// Like [`Self::from_checkpoint`], invoking `restore` concurrently across
    /// machines when there is more than one machine.
    ///
    /// Preserves the exact validity checks, machine index order, and lowest-index
    /// error reporting of [`Self::from_checkpoint`].
    pub fn from_checkpoint_parallel(
        checkpoint: &Checkpoint<M::Snapshot>,
        context: impl FnOnce() -> Result<M::Context, M::Error>,
        restore: impl Fn(&M::Snapshot) -> Result<M, M::Error> + Sync,
        factory: impl FnMut(&MachineDefinition) -> Result<M, M::Error> + Send + 'static,
    ) -> Result<Self, Error<M::Error>>
    where
        M: Send,
        M::Snapshot: Sync,
        M::Error: Send,
    {
        if checkpoint.machines.len() <= 1 {
            return Self::from_checkpoint(checkpoint, context, restore, factory);
        }
        validate(
            checkpoint.now,
            checkpoint.quantum_ns,
            checkpoint.origin,
            checkpoint.oracle,
            &checkpoint.machines,
            &checkpoint.control,
            &checkpoint.network,
        )
        .map_err(Error::InvalidCheckpoint)?;
        let host = Host::new(context)?;
        let restored: Vec<Result<M, Error<M::Error>>> =
            std::thread::scope(|scope| {
                let restore = &restore;
                let mut entries = checkpoint.machines.iter().enumerate();
                let first = entries.next().expect("len > 1");
                let handles: Vec<_> = entries
                    .map(|(index, entry)| {
                        scope.spawn(move || {
                            restore(entry.machine.as_ref().expect("validated snapshot")).map_err(
                                |source| Error::Machine {
                                    id: MachineId(index),
                                    source,
                                },
                            )
                        })
                    })
                    .collect();
                let first_res = restore(first.1.machine.as_ref().expect("validated snapshot"))
                    .map_err(|source| Error::Machine {
                        id: MachineId(first.0),
                        source,
                    });
                let mut results = Vec::with_capacity(handles.len() + 1);
                results.push(first_res);
                for handle in handles {
                    results.push(
                        handle
                            .join()
                            .unwrap_or_else(|payload| std::panic::resume_unwind(payload)),
                    );
                }
                results
            });
        let restored: Vec<M> = restored.into_iter().collect::<Result<_, _>>()?;
        let machines = checkpoint
            .machines
            .iter()
            .zip(restored)
            .map(|(entry, machine)| entry.with_machine(machine))
            .collect();
        Ok(Self {
            execution: ExecutionState {
                clock: Arc::new(SimulationClock::new(checkpoint.now.as_nanos())),
                rng: SimulationRng::Seeded(checkpoint.rng.clone()),
                quantum_ns: checkpoint.quantum_ns,
                origin: checkpoint.origin,
                machines,
                events: checkpoint.events.clone(),
                boundary_index: checkpoint.boundary_index,
                failed: false,
                stopped: checkpoint.stopped,
                oracle: checkpoint.oracle,
                needed: checkpoint.needed,
                finishing: checkpoint.finishing,
                finished: checkpoint.finished,
                oracle_stops: checkpoint.oracle_stops.clone(),
                control: checkpoint.control.clone(),
                inputs: checkpoint.inputs.clone(),
                definitions: checkpoint.definitions.clone(),
                network: checkpoint.network.clone(),
                properties: checkpoint.properties.clone(),
                engine: None,
            },
            host,
            observations: ObservationState::default(),
            playback: Playback::from_intent(checkpoint.playback.clone()),
            factory: Box::new(factory),
            stops: Default::default(),
        })
    }
}
