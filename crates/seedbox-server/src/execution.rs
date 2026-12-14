//! Server-owned application preparation and execution. Platform discovery is
//! injected by the executable; clients never own worker lifetimes or leases.

mod bundles;
pub(crate) mod content;
mod diagnostics;
mod spawn;

use crate::{catalogue, manager::Manager};
use seedbox_api::{ExecutionTermination, InputSource, Phase, SimulationId, Stage};
use seedbox_application::{
    config::Simulation,
    execution::{
        CancellationToken, ExecutionBackend, PreparationBackend, PreparedInputs, StopReason,
    },
    orchestration::{Orchestrator, Run, RunOptions, RunProgress},
    preparation::PreparationContext,
    store::ContentStore,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::Write,
    num::NonZeroUsize,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex, RwLock,
    },
    time::Duration,
};
use tokio::{sync::mpsc, task::JoinSet};

/// Prepared inputs survive failed preparation/execution. The attempt pointer
/// is persisted before its worker starts, so recovery can find durable actions.
#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct RetainedInputs {
    #[serde(default)]
    checkpoint: Option<PathBuf>,
    prepared: PreparedInputs,
    attempt: Option<PathBuf>,
}

/// What one input source contributes to an execution before its definition is canonicalized.
struct SourceInputs {
    inputs: PreparedInputs,
    checkpoint: Option<PathBuf>,
    executor: Box<dyn ExecutionBackend>,
}

pub struct Backends {
    pub preparation: Box<dyn PreparationBackend>,
    pub execution: Box<dyn ExecutionBackend>,
}

pub trait BackendProvider: Send + Sync + 'static {
    /// Resolve project backends cooperatively with stop and preparation-deadline cancellation.
    fn project(
        &self,
        configuration: &Simulation,
        backend: seedbox_spec::backend::CpuBackend,
        store: &ContentStore,
        cancellation: &CancellationToken,
    ) -> seedbox_application::Result<Backends>;
    fn retained(
        &self,
        inputs: &PreparedInputs,
        store: &ContentStore,
    ) -> seedbox_application::Result<Box<dyn ExecutionBackend>>;
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Catalogue(#[from] catalogue::Error),
    #[error("simulation storage: {0}")]
    Storage(#[from] std::io::Error),
    #[error("simulation evidence: {0}")]
    Evidence(#[from] seedbox_application::Error),
    #[error("simulation bundle: {0}")]
    Bundle(String),
    #[error("simulation worker task failed: {0}")]
    Task(#[from] tokio::task::JoinError),
}

pub struct ExecutionService {
    manager: Arc<Manager>,
    root: PathBuf,
    executables: PathBuf,
    store: ContentStore,
    backends: Arc<dyn BackendProvider>,
    preparation_limit: Duration,
    evidence: Mutex<()>,
    /// Read while creating owned content until something names it and while
    /// admitting a submission; written by deletion and reclamation
    /// (`content.rs`).
    references: RwLock<()>,
    pins: Mutex<content::Pins>,
    /// Signalled with `pins` each time a streaming checkpoint file drops its pin.
    transfer_ended: std::sync::Condvar,
    admission: Mutex<(usize, BTreeMap<tokio::task::Id, SimulationId>)>,
}

// A started spawn_blocking task cannot be aborted with its JoinSet. The loop
// owner must request cooperative cancellation even when its future is dropped
// at an await point; those blocking tasks then join their owned processes before
// returning. Do not kill monitors or remove their inputs from this destructor.
struct CancelExecutionsOnDrop {
    manager: Arc<Manager>,
    shutdown: CancellationToken,
    armed: bool,
}
impl Drop for CancelExecutionsOnDrop {
    fn drop(&mut self) {
        if self.armed {
            self.shutdown.cancel();
            // cancel_active broadcasts every token before fallible catalogue
            // updates. A dropped owner cannot return persistence errors; the
            // normal graceful path still reports them. Cleanup authority stays
            // with each backend's receipt, including on a persistence failure.
            let _ = self.manager.cancel_active();
        }
    }
}

impl ExecutionService {
    pub fn new(
        manager: Arc<Manager>,
        root: PathBuf,
        store: ContentStore,
        backends: Arc<dyn BackendProvider>,
    ) -> Result<Self, Error> {
        fs::create_dir_all(root.join("inputs"))?;
        fs::create_dir_all(root.join("runs"))?;
        Ok(Self {
            manager,
            executables: root.join("executables"),
            root,
            store,
            backends,
            preparation_limit: crate::preparation_budget::DEFAULT_LIMIT,
            evidence: Mutex::new(()),
            references: RwLock::new(()),
            pins: Mutex::default(),
            transfer_ended: std::sync::Condvar::new(),
            admission: Mutex::new((0, BTreeMap::new())),
        })
    }

    /// Materialize the engine into `directory` instead of this service's
    /// root, which a session removes. A directory that outlives the session
    /// (beside the content store) keeps the engine the same file from one
    /// server to the next, so macOS assesses it once, not on every server's
    /// first run. Monitors hold the session lease, so session cleanup never
    /// removes the default directory under a running execution. The caller
    /// prunes a directory it supplies (`ContentStore::remove_unheld_executables`)
    /// while no execution runs; a new process hashes a file it finds there
    /// before reusing it.
    pub fn with_executables(mut self, directory: PathBuf) -> Self {
        self.executables = directory;
        self
    }

    /// Reservations cover preparation, paused RAM and final worker cleanup.
    pub fn capacity(&self) -> Result<seedbox_api::ExecutionCapacity, Error> {
        let admission = self
            .admission
            .lock()
            .map_err(|_| catalogue::Error::StorageFailed)?;
        let occupying: BTreeSet<_> = admission.1.values().cloned().collect();
        Ok(self.manager.capacity(admission.0, &occupying)?)
    }

    /// Foreground deletion of one resource: stop it, wait for execution
    /// cleanup, remove its files and catalogue entry, and finally the owned
    /// content no remaining resource references.
    pub fn delete(&self, id: &SimulationId) -> Result<(), Error> {
        let _evidence = self
            .evidence
            .lock()
            .map_err(|_| catalogue::Error::StorageFailed)?;
        let worker = self.manager.begin_delete(id)?;
        // Join control transport and journal I/O without holding the catalogue
        // mutex. Retirement prevents already cloned handles from starting later.
        if let Some(worker) = &worker {
            crate::worker::lock_for_retirement(worker)
                .map_err(|_| Error::Catalogue(catalogue::Error::StorageFailed))?
                .retire();
        }
        loop {
            match self.manager.describe(id) {
                Ok(resource) if resource.status.phase != Phase::Completed => {
                    std::thread::sleep(Duration::from_millis(50));
                }
                Ok(_) | Err(catalogue::Error::NotFound(_)) => break,
                Err(error) => return Err(error.into()),
            }
        }
        // Read before its files go: what it named can release its upload pin.
        let named = self
            .resource_digests(Some(id))?
            .remove(id)
            .unwrap_or_default();
        // Paths are derived from validated IDs, never from retained metadata.
        let directory = self.root.join("runs").join(id.as_str());
        // Unlinking an attempt's linked inputs through the store keeps the
        // server's trust in those objects, so later runs do not hash them.
        seedbox_application::orchestration::Orchestrator::remove_inputs(
            &self.store,
            &directory.join("attempts"),
        )?;
        match fs::remove_dir_all(directory) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            result => result?,
        }
        match fs::remove_file(self.root.join("inputs").join(format!("{id}.json"))) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            result => result?,
        }
        // Removing the entry and reclaiming are one step for imports and
        // admissions: an import that saw this resource never lets it release
        // the upload, and a submission is either a root or refused as reclaimed.
        let references = self.write_references()?;
        self.manager.delete(id)?;
        self.reclaim_unreferenced(&references, Some((id, named)))?;
        Ok(())
    }

    /// Admit a submission while no deletion is reclaiming (`content.rs`).
    pub fn submit(
        &self,
        request: seedbox_api::SubmitRequest,
    ) -> Result<(seedbox_api::Simulation, bool), Error> {
        let _references = self
            .references
            .read()
            .map_err(|_| catalogue::Error::StorageFailed)?;
        Ok(self.manager.submit(request)?)
    }

    /// Admit a seed range while no deletion is reclaiming (`content.rs`).
    pub fn submit_seeds(
        &self,
        request: seedbox_api::SeedRangeRequest,
    ) -> Result<(seedbox_api::Simulation, bool), Error> {
        let _references = self
            .references
            .read()
            .map_err(|_| catalogue::Error::StorageFailed)?;
        Ok(self.manager.submit_seeds(request)?)
    }

    /// Snapshot the atomically published semantic journal using owned paths.
    /// Reading never acquires the writer lock or mutates the source simulation.
    pub fn timeline(&self, id: &SimulationId) -> Result<seedbox_api::FaultTimeline, Error> {
        let (resource, history) = self.recorded_snapshot(id)?;
        let world = self.manager.world(id)?;
        Ok(crate::timeline::project(&resource, &history, &world))
    }

    /// Return the immutable submitted inputs enriched with recorded external overrides
    /// and the Driver closure the run retained, which names the machines its spawns
    /// prepared. This is an export projection; the catalogue's admitted definition
    /// stays immutable, so a seed-range member gets the submitted definition.
    pub fn describe(&self, id: &SimulationId) -> Result<seedbox_api::Simulation, Error> {
        self.recorded_snapshot(id).map(|(resource, _)| resource)
    }

    fn recorded_snapshot(
        &self,
        id: &SimulationId,
    ) -> Result<
        (
            seedbox_api::Simulation,
            seedbox_engine_protocol::intervention::History,
        ),
        Error,
    > {
        let mut resource = self.manager.describe(id)?;
        let path = self.root.join("inputs").join(format!("{id}.json"));
        let history = match fs::File::open(&path) {
            Ok(file) => {
                let retained: RetainedInputs =
                    serde_json::from_reader(file).map_err(seedbox_application::Error::from)?;
                if let InputSource::Resolved { definition } = &mut resource.spec.inputs {
                    seedbox_application::definition::with_run_closure(
                        definition,
                        &retained.prepared,
                    )?;
                }
                if let Some(attempt) = retained.attempt {
                    // Published attempts always have an explicit journal; missing
                    // input here is an error, never an empty timeline.
                    seedbox_artifacts::interventions::read(&attempt.join("interventions.json"))?
                } else {
                    seedbox_engine_protocol::intervention::History::default()
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                seedbox_engine_protocol::intervention::History::default()
            }
            Err(error) => return Err(error.into()),
        };
        resource.spec.program = crate::timeline::merge_external(&resource.spec.program, &history)?;
        Ok((resource, history))
    }

    /// Resolve an edited recording on the server. Clients select stable entries;
    /// the server owns retained input reuse and action scheduling semantics.
    pub fn derive_request(
        &self,
        id: &SimulationId,
        request: seedbox_api::DeriveRequest,
    ) -> Result<seedbox_api::SubmitRequest, Error> {
        let (resource, history) = self.recorded_snapshot(id)?;
        let world = self.manager.world(id)?;
        let timeline = crate::timeline::project(&resource, &history, &world);
        crate::timeline::derive(resource, timeline, request).map_err(Error::Catalogue)
    }

    /// Export checkpoint state and its binary closure independently of the source resource.
    pub fn checkpoint_definition(
        &self,
        id: &SimulationId,
        name: &str,
    ) -> Result<seedbox_api::Simulation, Error> {
        self.checkpoint_definition_observed(id, name, &mut |_| Ok(()))
    }

    pub(crate) fn checkpoint_definition_observed(
        &self,
        id: &SimulationId,
        name: &str,
        progress: &mut impl FnMut(u64) -> std::io::Result<()>,
    ) -> Result<seedbox_api::Simulation, Error> {
        // Deleting the source reclaims under this lock; an export must not
        // return state a concurrent deletion is removing.
        let _evidence = self
            .evidence
            .lock()
            .map_err(|_| catalogue::Error::StorageFailed)?;
        self.checkpoint_definition_locked(id, name, progress)
    }

    /// `checkpoint_definition_observed` for a caller that holds the evidence lock.
    pub(crate) fn checkpoint_definition_locked(
        &self,
        id: &SimulationId,
        name: &str,
        progress: &mut impl FnMut(u64) -> std::io::Result<()>,
    ) -> Result<seedbox_api::Simulation, Error> {
        progress(0)?;
        self.manager.captured_checkpoint(id, name)?;
        let mut resource = self.describe(id)?;
        let seedbox_api::InputSource::Resolved { definition } = &mut resource.spec.inputs else {
            return Err(Error::Evidence(seedbox_application::Error::Setup(
                "simulation has no resolved definition".into(),
            )));
        };
        let inputs: RetainedInputs = serde_json::from_reader(fs::File::open(
            self.root.join("inputs").join(format!("{id}.json")),
        )?)
        .map_err(std::io::Error::other)?;
        let attempt = inputs
            .attempt
            .ok_or_else(|| std::io::Error::other("checkpoint has no execution attempt"))?;
        let path = attempt
            .join("output")
            .join(seedbox_application::execution::MACHINE_OUTPUT_DIR)
            .join(format!("checkpoint-{name}.json"));
        let _references = self
            .references
            .read()
            .map_err(|_| catalogue::Error::StorageFailed)?;
        let (start, bodies) = seedbox_application::definition::capture_start_observed(
            &path,
            &attempt,
            &self.store,
            progress,
        )?;
        definition.start = start;
        self.pin_export(id, name, &definition.start)?;
        // Pinned while the source remains, so the worker's copies of the
        // checkpoint's bodies can go: a later fetch finds the objects. Before
        // the pin they stay, for a retry to copy again; a failed removal only
        // leaves a second copy. The source's log retention skips bodies
        // directories, so it never walks what this removes.
        let mut directories = BTreeSet::new();
        for file in bodies {
            let _ = fs::remove_file(&file);
            directories.extend(file.parent().map(Path::to_path_buf));
        }
        for directory in directories {
            // Only an emptied directory goes.
            let _ = fs::remove_dir(directory);
        }
        progress(0)?;
        resource
            .metadata
            .annotations
            .insert("derived-from".into(), id.to_string());
        Ok(resource)
    }

    /// Compare completed server-owned records. Resolved execution semantics are
    /// the sole input comparability rule; private record identities are not a
    /// second gate. Missing evidence is NOT_COMPARABLE, and result comparison
    /// never changes either simulation's verdict.
    pub fn compare(
        &self,
        baseline: &SimulationId,
        simulation: &SimulationId,
    ) -> Result<seedbox_api::SimulationComparison, Error> {
        let _evidence = self
            .evidence
            .lock()
            .map_err(|_| catalogue::Error::StorageFailed)?;
        let (Some(first), Some(second)) = (
            self.manager.result_evidence(baseline)?,
            self.manager.result_evidence(simulation)?,
        ) else {
            return Ok(seedbox_api::SimulationComparison {
                baseline: baseline.clone(),
                simulation: simulation.clone(),
                status: seedbox_api::ComparisonStatus::NotComparable,
                outcome_matches: false,
                witness_matches: None,
                full_state_matches: None,
                fault_history_matches: false,
            });
        };
        let mut comparison = seedbox_artifacts::record::compare(
            (baseline, &first.record),
            (simulation, &second.record),
        );
        if bundles::semantic_definition(first.definition)?
            != bundles::semantic_definition(second.definition)?
        {
            comparison.status = seedbox_api::ComparisonStatus::NotComparable;
        }
        Ok(comparison)
    }

    /// The owner waits for every active task during graceful shutdown. Dropping
    /// this owning future also cancels active executions: started blocking tasks
    /// must observe cancellation and finish their owned cleanup before returning.
    /// Dropping a CLI connection has no path to this cancellation token.
    pub async fn run(
        self: Arc<Self>,
        mut queue: mpsc::Receiver<SimulationId>,
        capacity: NonZeroUsize,
        shutdown: CancellationToken,
    ) -> Result<(), Error> {
        // Establish ownership before any await can suspend.
        let mut cancel_on_drop = CancelExecutionsOnDrop {
            manager: self.manager.clone(),
            shutdown: shutdown.clone(),
            armed: true,
        };
        self.admission
            .lock()
            .map_err(|_| catalogue::Error::StorageFailed)?
            .0 = capacity.get();
        let mut tasks = JoinSet::new();
        let mut stopping = false;
        let mut cleanup_started = false;
        let mut failure = None;
        loop {
            stopping |= shutdown.is_cancelled();
            if stopping && !cleanup_started {
                cleanup_started = true;
                shutdown.cancel();
                queue.close();
                if let Err(error) = self.manager.cancel_active() {
                    failure.get_or_insert(Error::Catalogue(error));
                }
            }
            if stopping && tasks.is_empty() {
                // Graceful cancellation was requested above and every blocking
                // task has joined. No destructor-time persistence is needed.
                cancel_on_drop.armed = false;
                return failure.map_or(Ok(()), Err);
            }
            tokio::select! {
                result = tasks.join_next_with_id(), if !tasks.is_empty() => {
                    let task_id = match &result {
                        Some(Ok((id, _))) => Some(*id),
                        Some(Err(error)) => Some(error.id()),
                        None => None,
                    };
                    if let Some(id) = task_id {
                        self.admission.lock().map_err(|_| catalogue::Error::StorageFailed)?.1.remove(&id);
                    }
                    let error = match result {
                        Some(Ok((_, Err(error)))) => Some(error),
                        Some(Err(error)) => Some(Error::Task(error)),
                        _ => None,
                    };
                    if let Some(error) = error {
                        failure.get_or_insert(error);
                        stopping = true;
                    }
                }
                id = queue.recv(), if !stopping && tasks.len() < capacity.get() => {
                    match id {
                        Some(id) => {
                            let service = self.clone();
                            let mut admission = self.admission.lock().map_err(|_| catalogue::Error::StorageFailed)?;
                            let admitted = id.clone();
                            let task = tasks.spawn_blocking(move || service.execute(id));
                            admission.1.insert(task.id(), admitted);
                        }
                        None => stopping = true,
                    }
                }
                _ = tokio::time::sleep(std::time::Duration::from_millis(50)), if !stopping => {}
            }
        }
    }

    fn execute(&self, id: SimulationId) -> Result<(), Error> {
        let Some((resource, cancellation)) = self.manager.begin(&id)? else {
            return Ok(());
        };
        let preparation_expired = Arc::new(AtomicBool::new(false));
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            self.execute_inner(
                &id,
                &resource.spec,
                &cancellation,
                preparation_expired.clone(),
            )
        }))
        .unwrap_or_else(|_| {
            Err(seedbox_application::Error::Execution(
                "simulation worker panicked".into(),
            ))
        });
        // No completed resource may lose its final manager-owned control handle
        // while that connection still has transport or journal work in flight.
        self.manager.retire_worker(&id)?;
        let result = result.and_then(|run| {
            // Freeze the portable semantics while the execution owner still has
            // its journal and checkpoint files. Later comparisons read only the
            // manager-owned record. A missing journal is an explicit completion
            // error, never an empty history or a failed owner task.
            // Recapturing a start checkpoint stays owned until the result names it.
            let _references = self.references.read().map_err(|_| {
                seedbox_application::Error::Setup("content reference lock failed".into())
            })?;
            let simulation = self.portable_simulation(&id)?;
            let InputSource::Resolved { definition } = simulation.spec.inputs else {
                return Err(seedbox_application::Error::Integrity(
                    "completed execution has no resolved definition".into(),
                ));
            };
            self.manager
                .retain_result(&id, definition, run.record.clone())
                .map_err(|e| seedbox_application::Error::Setup(e.to_string()))?;
            Ok(run)
        });
        match result {
            Ok(run) => {
                let report = run.record.report.as_ref();
                // Ignore legacy record.outcome: it mixes evidence errors with
                // test outcomes and historically allowed configurable success codes.
                let exit = report
                    .and_then(|r| r.workload_exit.as_ref())
                    .filter(|e| e.service == resource.spec.configuration.check.service)
                    .map(|e| e.code);
                let termination = if let Some(message) = &run.record.error {
                    ExecutionTermination::Error {
                        message: message.clone(),
                    }
                } else {
                    match report.map(|r| &r.reason) {
                        Some(StopReason::Completed) if exit.is_some() => {
                            ExecutionTermination::OracleExited
                        }
                        Some(StopReason::Cancelled) => ExecutionTermination::Stopped,
                        Some(StopReason::WallTimeLimit) => ExecutionTermination::WallTimeLimit,
                        Some(StopReason::SimulatedTimeLimit) => {
                            ExecutionTermination::SimulatedTimeLimit
                        }
                        Some(StopReason::Quiescent) => ExecutionTermination::Quiescent,
                        _ => ExecutionTermination::Error {
                            message: run
                                .record
                                .error
                                .clone()
                                .or_else(|| report.and_then(|r| r.detail.clone()))
                                .unwrap_or_else(|| "execution ended without an oracle exit".into()),
                        },
                    }
                };
                self.manager.update(&id, |s| {
                    merge_report_observation(
                        &mut s.status,
                        exit,
                        report.and_then(|r| r.simulated_time_ns),
                        report.and_then(|r| r.properties.as_ref()),
                    );
                    s.status.termination = Some(termination);
                    s.status.phase = Phase::Completed;
                    s.status.stage = None;
                })?;
            }
            Err(error) => {
                self.manager.update(&id, |s| {
                    s.status.phase = Phase::Completed;
                    s.status.stage = None;
                    s.status.termination = Some(if cancellation.is_cancelled() {
                        ExecutionTermination::Stopped
                    } else if preparation_expired.load(Ordering::Acquire) {
                        ExecutionTermination::PreparationTimeLimit
                    } else {
                        ExecutionTermination::Error {
                            message: error.to_string(),
                        }
                    });
                })?;
            }
        }
        Ok(())
    }

    fn execute_inner(
        &self,
        id: &SimulationId,
        spec: &seedbox_api::SimulationSpec,
        cancellation: &CancellationToken,
        preparation_expired: Arc<AtomicBool>,
    ) -> seedbox_application::Result<Run> {
        let options = self
            .manager
            .describe(id)
            .map_err(|e| seedbox_application::Error::Setup(e.to_string()))?
            .options;
        let architecture = seedbox_driver_execution::driver_world::platform::Host::current()
            .project_architecture(options.backend.unwrap_or_default());
        let mut resolved_spec = spec.clone();
        resolved_spec
            .resolve_project_architecture(architecture)
            .map_err(seedbox_application::Error::Setup)?;
        let spec = &resolved_spec;
        let program = crate::catalogue::resolve_program(spec)
            .map_err(|error| seedbox_application::Error::Setup(error.to_string()))?;
        // A run from its project can prepare machines the oracle spawns, and
        // so can a seed-range member of that project; a replay of a resolved
        // definition has every one it needs retained. A member prepares from
        // the project directory as it is when it spawns, so an edit during a
        // long range can make it differ from a fresh run of its seed (its own
        // replay still matches).
        let project = match &spec.inputs {
            InputSource::Resolved { .. } => self
                .manager
                .read(|catalogue| Ok(catalogue.range_project(id)?.cloned()))
                .map_err(|e| seedbox_application::Error::Setup(e.to_string()))?
                .map(|mut configuration| {
                    seedbox_api::resolve_architecture(&mut configuration, architecture)
                        .map(|()| configuration)
                        .map_err(seedbox_application::Error::Setup)
                })
                .transpose()?,
            _ => Some(spec.configuration.clone()),
        };
        let budget = crate::preparation_budget::Budget::start(
            cancellation,
            preparation_expired,
            self.preparation_limit,
        )
        .map_err(|error| {
            seedbox_application::Error::Setup(format!("preparation deadline: {error}"))
        })?;
        let directory = self.root.join("runs").join(id.as_str());
        fs::create_dir(&directory)?;
        let SourceInputs {
            inputs,
            checkpoint,
            executor,
        } = self.source_inputs(id, spec, &options, &budget.cancellation, &directory)?;
        let (mut definition, inputs) = self.canonical_definition(spec, &inputs)?;
        // Resolving per-machine RAM chooses the oracle's RAM as the legacy
        // default. Bind execution to that canonical profile as well.
        let executor = if executor.profile() == inputs.profile {
            executor
        } else {
            self.backends.retained(&inputs, &self.store)?
        };
        bind_prepared_inputs(&mut definition, &inputs)?;
        let resolved_spec = seedbox_api::SimulationSpec::resolved(definition)
            .map_err(seedbox_application::Error::Setup)?;
        let configuration = resolved_spec.configuration.clone();
        let mut retained = RetainedInputs {
            checkpoint: checkpoint.clone(),
            prepared: inputs.clone(),
            attempt: None,
        };
        save_inputs(&self.root.join("inputs"), id, &retained, false)?;
        if budget.finish() || cancellation.is_cancelled() {
            return Err(seedbox_application::Error::PreparationCancelled);
        }
        self.manager
            .update(id, |s| {
                s.spec = resolved_spec;
                s.status.phase = Phase::Running;
                s.status.stage = Some(Stage::Booting);
            })
            .map_err(|e| seedbox_application::Error::Execution(e.to_string()))?;
        let mut observations =
            crate::observations::Receiver::start(self.manager.clone(), id.clone())?;
        // The runs share one engine copy (see `Orchestrator::with_executables`
        // and `ExecutionService::with_executables`).
        let mut orchestrator = Orchestrator::new(self.store.clone(), directory.join("attempts"))
            .with_executables(self.executables.clone());
        if let Some(checkpoint) = checkpoint {
            orchestrator = orchestrator.with_checkpoint(checkpoint);
        }
        if let Some(project) = project {
            orchestrator = orchestrator.with_spawner(Arc::new(spawn::ProjectSpawner::new(
                self.backends.clone(),
                project,
                options.backend.unwrap_or_default(),
                self.store.clone(),
                cancellation.clone(),
            )));
        }
        let run = orchestrator
            .with_start_paused(options.start_paused)
            .with_stop_policy(options.stop_policy)
            .with_no_timed_inbox(options.no_timed_inbox)
            .with_observations(observations.path())
            .with_program(program)
            .run_prepared_observed(
                &configuration,
                RunOptions {
                    seed: spec.seed,
                    wall_time_ns: options.wall_time_ns,
                    cancellation: cancellation.clone(),
                },
                inputs,
                executor.as_ref(),
                |progress| {
                    // The worker has finished; what it committed is published
                    // before the run finalizes, whatever the host's timing.
                    if matches!(progress, RunProgress::Finalizing { .. }) {
                        observations.drain();
                    }
                    self.observe_run_progress(id, spec, &mut retained, progress)
                },
            )?;
        // Machines the run's spawns prepared join its own retained inputs, so
        // its described definition replays without preparing them again. The
        // catalogue keeps the submitted definition (see `describe`).
        if run.record.identity.inputs != retained.prepared {
            retained.prepared = run.record.identity.inputs.clone();
            save_inputs(&self.root.join("inputs"), id, &retained, true)?;
        }
        Ok(run)
    }

    /// Prepared inputs, start checkpoint and executor for
    /// the submission's input source. `cancellation` is the preparation budget's token.
    fn source_inputs(
        &self,
        id: &SimulationId,
        spec: &seedbox_api::SimulationSpec,
        options: &seedbox_api::ExecutionOptions,
        cancellation: &CancellationToken,
        directory: &Path,
    ) -> seedbox_application::Result<SourceInputs> {
        match &spec.inputs {
            InputSource::Resolved { definition } => {
                let inputs = seedbox_application::definition::prepared(definition, &self.store)?;
                let executor = self.backends.retained(&inputs, &self.store)?;
                let checkpoint = seedbox_application::definition::materialize_start(
                    definition,
                    &self.store,
                    directory,
                )?;
                Ok(SourceInputs {
                    inputs,
                    checkpoint,
                    executor,
                })
            }
            InputSource::Project => {
                self.prepare_project(id, spec, options, cancellation, directory)
            }
            InputSource::Prepared { simulation } => {
                let path = self.root.join("inputs").join(format!("{simulation}.json"));
                let file = fs::File::open(&path).map_err(|error| {
                    seedbox_application::Error::Setup(format!(
                        "retained inputs {}: {error}",
                        path.display()
                    ))
                })?;
                let retained: RetainedInputs = serde_json::from_reader(file)?;
                let inputs = retained.prepared;
                let executor = self.backends.retained(&inputs, &self.store)?;
                Ok(SourceInputs {
                    inputs,
                    checkpoint: None,
                    executor,
                })
            }
        }
    }

    /// Prepare a project submission's images and guests, publishing per-machine progress.
    fn prepare_project(
        &self,
        id: &SimulationId,
        spec: &seedbox_api::SimulationSpec,
        options: &seedbox_api::ExecutionOptions,
        cancellation: &CancellationToken,
        directory: &Path,
    ) -> seedbox_application::Result<SourceInputs> {
        let backends = self.backends.project(
            &spec.configuration,
            options.backend.unwrap_or_default(),
            &self.store,
            cancellation,
        )?;
        backends.preparation.validate_runtime_inputs()?;
        backends.execution.preflight(None)?;
        let observer = self.manager.clone();
        let simulation = id.clone();
        let context = PreparationContext::new(directory.join("preparation"), cancellation.clone())?
            .with_progress(move |machine, stage| {
                use seedbox_application::preparation::PreparationStage as Source;
                let stage = match stage {
                    Source::Image => seedbox_api::PreparationStage::Image,
                    Source::Guest => seedbox_api::PreparationStage::Guest,
                    Source::Ready => seedbox_api::PreparationStage::Ready,
                };
                observer.publish_engine_event(
                    &simulation,
                    0,
                    seedbox_api::EventKind::PreparationProgress {
                        machine: machine.to_owned(),
                        stage,
                    },
                );
            });
        let inputs =
            backends
                .preparation
                .prepare_cancellable(&spec.configuration, &self.store, &context)?;
        Ok(SourceInputs {
            inputs,
            checkpoint: None,
            executor: backends.execution,
        })
    }

    /// Resolve the submission's canonical definition and the prepared inputs it names.
    fn canonical_definition(
        &self,
        spec: &seedbox_api::SimulationSpec,
        inputs: &PreparedInputs,
    ) -> seedbox_application::Result<(seedbox_spec::definition::Definition, PreparedInputs)> {
        let overrides = spec.program.clone();
        let seed = spec.seed.ok_or_else(|| {
            seedbox_application::Error::Integrity("unresolved submission seed".into())
        })?;
        let definition = if let InputSource::Resolved { definition } = &spec.inputs {
            let mut d = definition.as_ref().clone();
            d.seed = seed;
            d.overrides = overrides;
            d
        } else {
            seedbox_application::definition::resolve(&spec.configuration, inputs, seed, overrides)?
        };
        // The first run and every resubmission use the same resolved private representation.
        // Source paths, image transport manifests and human metadata never enter experiment identity.
        let inputs = seedbox_application::definition::prepared(&definition, &self.store)?;
        Ok((definition, inputs))
    }

    /// Persist the attempt before its worker starts, and publish the final
    /// report's observations before fallible finalization.
    fn observe_run_progress(
        &self,
        id: &SimulationId,
        spec: &seedbox_api::SimulationSpec,
        retained: &mut RetainedInputs,
        progress: RunProgress<'_>,
    ) -> seedbox_application::Result<()> {
        let report = match progress {
            RunProgress::Starting { directory } => {
                retained.attempt = Some(directory.to_owned());
                save_inputs(&self.root.join("inputs"), id, retained, true)?;
                return self
                    .manager
                    .attach_worker(id, directory)
                    .map_err(|e| seedbox_application::Error::Execution(e.to_string()));
            }
            RunProgress::Finalizing { report } => report,
        };
        let exit = report
            .and_then(|r| r.workload_exit.as_ref())
            .filter(|e| e.service == spec.configuration.check.service)
            .map(|e| e.code);
        self.manager
            .update(id, |s| {
                s.status.phase = Phase::Finalizing;
                s.status.stage = Some(Stage::Finalizing);
                merge_report_observation(
                    &mut s.status,
                    exit,
                    report.and_then(|r| r.simulated_time_ns),
                    report.and_then(|r| r.properties.as_ref()),
                );
            })
            .map_err(|e| seedbox_application::Error::Execution(e.to_string()))?;
        Ok(())
    }
}

/// Name the prepared execution settings and guest archives in the definition.
fn bind_prepared_inputs(
    definition: &mut seedbox_spec::definition::Definition,
    inputs: &PreparedInputs,
) -> seedbox_application::Result<()> {
    definition.runtime.execution =
        seedbox_application::definition::execution_settings_with_inputs(inputs)?;
    for (name, machine) in &mut definition.machines {
        machine.boot_archive =
            seedbox_spec::definition::Asset(format!("sha256:{}", inputs.guests[name].hex()));
    }
    let oracle_name = definition.oracle_name().to_owned();
    definition.oracle.boot_archive =
        seedbox_spec::definition::Asset(format!("sha256:{}", inputs.guests[&oracle_name].hex()));
    Ok(())
}

fn save_inputs(
    directory: &Path,
    id: &SimulationId,
    inputs: &RetainedInputs,
    replace: bool,
) -> seedbox_application::Result<()> {
    let mut file = tempfile::NamedTempFile::new_in(directory)?;
    file.write_all(&serde_json::to_vec(inputs)?)?;
    let path = directory.join(format!("{id}.json"));
    if replace {
        file.persist(path).map_err(|e| e.error)?;
    } else {
        file.persist_noclobber(path).map_err(|e| e.error)?;
    }
    Ok(())
}

// Committed observations may be ahead of a late final report. Neither the
// oracle's first exit nor the public timeline may move backwards during cleanup.
// Property results come only with the report.
fn merge_report_observation(
    status: &mut seedbox_api::SimulationStatus,
    exit: Option<u8>,
    time: Option<u64>,
    properties: Option<&seedbox_engine_protocol::property::Assessment>,
) {
    status.oracle_exit_code = status.oracle_exit_code.or(exit);
    if let Some(properties) = properties {
        status.properties = Some(properties.clone().into());
    }
    if let Some(time) = time {
        status.simulated_time_ns = status.simulated_time_ns.max(time);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use seedbox_api::{SimulationSpec, SubmitRequest, TestVerdict};

    struct WaitingProvider(AtomicBool, tokio::sync::Notify);
    impl BackendProvider for WaitingProvider {
        fn project(
            &self,
            _: &Simulation,
            _: seedbox_spec::backend::CpuBackend,
            _: &ContentStore,
            cancellation: &CancellationToken,
        ) -> seedbox_application::Result<Backends> {
            self.1.notify_one();
            seedbox_test_time::HangGuard::new(
                "wait for the fixture cancellation or socket signal",
                Duration::from_secs(60),
            )
            .wait_for(|| cancellation.is_cancelled().then_some(()))
            .unwrap();
            self.0.store(cancellation.is_cancelled(), Ordering::Release);
            Err(seedbox_application::Error::PreparationCancelled)
        }
        fn retained(
            &self,
            _: &PreparedInputs,
            _: &ContentStore,
        ) -> seedbox_application::Result<Box<dyn ExecutionBackend>> {
            panic!("the preparation timeout must not launch retained execution")
        }
    }

    #[tokio::test]
    async fn capacity_api_tracks_real_admission_and_releases_joined_tasks() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let manager = Arc::new(Manager::new(catalogue::Catalogue::in_memory()));
        let provider = Arc::new(WaitingProvider(AtomicBool::new(false), Default::default()));
        let execution = Arc::new(
            ExecutionService::new(
                manager,
                root.into(),
                ContentStore::new(root.join("store")),
                provider.clone(),
            )
            .unwrap(),
        );
        let socket = root.join("api.sock");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let shutdown = CancellationToken::default();
        let owner = tokio::spawn(crate::serve(
            listener,
            execution.manager.clone(),
            execution.clone(),
            NonZeroUsize::MIN,
            shutdown.clone(),
        ));
        let client = seedbox_client::Client::connect_to(&socket).unwrap();
        let mut configuration = seedbox_application::config::parse(
            "name: test\nmachines: {}\noracle:\n  image: example/oracle\n",
            Path::new("/project/seedbox.yaml"),
            &Default::default(),
        )
        .unwrap();
        for service in configuration.services.values_mut() {
            service.platform.clear();
        }
        let request = |name: &str| SubmitRequest {
            metadata: Default::default(),
            options: Default::default(),
            request_id: name.into(),
            spec: SimulationSpec {
                program: Vec::new(),
                seed: Some(1),
                inputs: InputSource::Project,
                configuration: configuration.clone(),
            },
        };
        let first = client.submit(&request("first")).await.unwrap().metadata.id;
        let second = client.submit(&request("second")).await.unwrap().metadata.id;
        tokio::time::timeout(Duration::from_secs(60), provider.1.notified())
            .await
            .expect("first execution enters the provider");
        let capacity = client.capacity().await.unwrap();
        assert!(capacity.occupying.iter().any(|o| o.simulation == first));
        assert_eq!(capacity.slots, 1);
        assert_eq!(capacity.occupying.len(), 1);
        assert_eq!(capacity.queued.len(), 1);
        assert_eq!(capacity.queued[0].simulation, second);
        assert_eq!(
            capacity.queued[0].reason,
            seedbox_api::QueueReason::ResidentCapacity
        );
        client.stop(&first).await.unwrap();
        tokio::time::timeout(Duration::from_secs(60), provider.1.notified())
            .await
            .expect("second execution enters the provider");
        let capacity = client.capacity().await.unwrap();
        assert!(capacity.occupying.iter().any(|o| o.simulation == second));
        assert_eq!(capacity.occupying.len(), 1);
        assert!(capacity.queued.is_empty());
        shutdown.cancel();
        tokio::time::timeout(Duration::from_secs(60), owner)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(execution.capacity().unwrap().occupying.is_empty());
    }

    #[test]
    fn project_execution_preserves_settings_through_canonical_resolution() {
        use seedbox_application::execution::*;
        #[derive(Clone)]
        struct FixtureBackend(PreparedInputs);
        impl PreparationBackend for FixtureBackend {
            fn prepare(
                &self,
                _: &Simulation,
                _: &ContentStore,
            ) -> seedbox_application::Result<PreparedInputs> {
                Ok(self.0.clone())
            }
            fn prepare_cancellable(
                &self,
                simulation: &Simulation,
                store: &ContentStore,
                _: &PreparationContext,
            ) -> seedbox_application::Result<PreparedInputs> {
                self.prepare(simulation, store)
            }
        }
        impl ExecutionBackend for FixtureBackend {
            fn profile(&self) -> ExecutionProfile {
                self.0.profile.clone()
            }
            fn execute(
                &self,
                request: ExecutionRequest<'_>,
            ) -> seedbox_application::Result<ExecutionReport> {
                assert_eq!(request.prepared.profile, self.profile());
                assert_eq!(request.prepared.memory_mb("app").unwrap(), 2048);
                assert_eq!(request.prepared.memory_mb("oracle").unwrap(), 256);
                assert_eq!(request.prepared.memory_mb("helper").unwrap(), 1024);
                assert_eq!(request.quantum_ns.get(), 2_500_000);
                Ok(ExecutionReport {
                    simulated_time_ns: Some(1),
                    host_wait_ns: 0,
                    reason: StopReason::Completed,
                    workload_exit: Some(WorkloadExit {
                        service: "oracle".into(),
                        code: 0,
                    }),
                    witness: Some(self.0.guests["oracle"].clone()),
                    full_state: None,
                    faults: vec![],
                    machines: vec![],
                    detail: None,
                    properties: None,
                })
            }
        }
        struct Provider(FixtureBackend);
        impl BackendProvider for Provider {
            fn project(
                &self,
                _: &Simulation,
                _: seedbox_spec::backend::CpuBackend,
                _: &ContentStore,
                _: &CancellationToken,
            ) -> seedbox_application::Result<Backends> {
                Ok(Backends {
                    preparation: Box::new(self.0.clone()),
                    execution: Box::new(self.0.clone()),
                })
            }
            fn retained(
                &self,
                inputs: &PreparedInputs,
                _: &ContentStore,
            ) -> seedbox_application::Result<Box<dyn ExecutionBackend>> {
                Ok(Box::new(FixtureBackend(inputs.clone())))
            }
        }
        let temporary = tempfile::tempdir().unwrap();
        let store = ContentStore::new(temporary.path().join("store"));
        let (configuration, inputs, architecture) = project_fixture(&store);
        let manager = Arc::new(Manager::new(catalogue::Catalogue::in_memory()));
        let service = ExecutionService::new(
            manager.clone(),
            temporary.path().join("execution"),
            store,
            Arc::new(Provider(FixtureBackend(inputs))),
        )
        .unwrap();
        let spec = SimulationSpec {
            configuration,
            inputs: InputSource::Project,
            seed: Some(1),
            program: vec![],
        };
        let resource = manager
            .submit_seeds(seedbox_api::SeedRangeRequest {
                metadata: Default::default(),
                options: Default::default(),
                request_id: "mixed-memory".into(),
                spec,
                count: 2,
            })
            .unwrap()
            .0;
        service.execute(resource.metadata.id.clone()).unwrap();
        let finished = manager.describe(&resource.metadata.id).unwrap();
        let InputSource::Resolved { definition } = &finished.spec.inputs else {
            panic!("project execution must retain its canonical definition");
        };
        assert_eq!(definition.architecture, architecture);
        assert_eq!(finished.status.oracle_exit_code, Some(0));
        assert_eq!(
            finished.status.termination,
            Some(seedbox_api::ExecutionTermination::OracleExited)
        );

        let second_id = manager.advance_seeds().unwrap().unwrap();
        let second = manager.describe(&second_id).unwrap();
        assert_eq!(second.spec.seed, Some(2));
        service.execute(second_id.clone()).unwrap();
        let finished_second = manager.describe(&second_id).unwrap();
        assert_eq!(finished_second.status.oracle_exit_code, Some(0));
        assert_eq!(
            finished_second.status.termination,
            Some(seedbox_api::ExecutionTermination::OracleExited)
        );
    }

    /// A three-machine project and the inputs a fixture preparation returns
    /// for it, with the architecture the server resolves for PV.
    fn project_fixture(
        store: &ContentStore,
    ) -> (
        Simulation,
        PreparedInputs,
        seedbox_spec::definition::Architecture,
    ) {
        use seedbox_application::{execution::*, image::Launch};
        use seedbox_driver_execution::driver_world::{platform, DriverExecutor};
        let digest = store.put(b"test-only-binary").unwrap();
        let architecture =
            platform::Host::current().project_architecture(seedbox_spec::backend::CpuBackend::Pv);
        let configuration = seedbox_application::config::parse_for_architecture(
            "name: mixed\nmachines:\n  app: {image: example/app, memoryMiB: 2048}\n  helper: {image: example/helper}\noracle: {image: example/oracle, memoryMiB: 256}\nsimulator: {quantum: 2.5ms}\n",
            Path::new("/project/seedbox.yaml"), &Default::default(),
            if cfg!(target_arch = "aarch64") { seedbox_application::guest::Architecture::Arm64 } else { seedbox_application::guest::Architecture::Amd64 },
        ).unwrap();
        let image = PreparedImage {
            manifest: digest.clone(),
            config: digest.clone(),
            layers: vec![],
            launch: Launch {
                argv: vec!["/app".into()],
                environment: BTreeMap::new(),
                working_dir: "/".into(),
                user: "".into(),
                volumes: vec![],
                disk_volumes: vec![],
            },
        };
        let inputs = PreparedInputs {
            wall_clock_epoch: Some(86400),
            images: BTreeMap::from([
                ("app".into(), image.clone()),
                ("helper".into(), image.clone()),
                ("oracle".into(), image),
            ]),
            placement: BTreeMap::from([
                ("app".into(), "app".into()),
                ("helper".into(), "helper".into()),
                ("oracle".into(), "oracle".into()),
            ]),
            guests: BTreeMap::from([
                ("app".into(), digest.clone()),
                ("helper".into(), digest.clone()),
                ("oracle".into(), digest.clone()),
            ]),
            machine_memory_mb: BTreeMap::from([
                ("app".into(), 2048),
                ("oracle".into(), 256),
                ("helper".into(), 1024),
            ]),
            profile: ExecutionProfile {
                backend: "test".into(),
                witness_mode: WitnessMode::Exits,
                semantic_parameters: SemanticParameters {
                    engine: Some(DriverExecutor::descriptor(platform::architecture_name(
                        architecture,
                    ))),
                    ..SemanticParameters::new()
                },
            },
            // Only the fake ExecutionBackend consumes these bytes. Retain the
            // descriptor's closure so canonical resolution preserves its ISA;
            // descriptor-free profiles default to x86-64 even on ARM servers.
            auxiliary: BTreeMap::from([
                ("driver-world/executable".into(), digest.clone()),
                ("driver-world/manifest".into(), digest.clone()),
            ]),
            provenance: BTreeMap::new(),
        };
        (configuration, inputs, architecture)
    }

    // A seed-range member spawns as a fresh run of its range's project would:
    // its spawner prepares from the submitted project file, not from the
    // resolved definition the member runs (which names no project directory).
    #[test]
    fn seed_range_members_spawn_from_their_ranges_submitted_project() {
        use seedbox_application::execution::*;
        use seedbox_engine_protocol::driver_world as wire;
        const REFUSAL: &str = "this run cannot prepare new machines; start it from its project";
        /// Records the project each spawn prepares from. Its preparation
        /// error stands in for a prepared machine: the executor only needs
        /// to know which project answered.
        #[derive(Clone)]
        struct Spawning(PreparedInputs, Arc<Mutex<Vec<PathBuf>>>);
        impl PreparationBackend for Spawning {
            fn prepare(
                &self,
                _: &Simulation,
                _: &ContentStore,
            ) -> seedbox_application::Result<PreparedInputs> {
                Ok(self.0.clone())
            }
            fn prepare_cancellable(
                &self,
                simulation: &Simulation,
                store: &ContentStore,
                _: &PreparationContext,
            ) -> seedbox_application::Result<PreparedInputs> {
                self.prepare(simulation, store)
            }
            fn prepare_spawn(
                &self,
                simulation: &Simulation,
                _: &ContentStore,
                _: &CancellationToken,
                request: &wire::SpawnRequest,
                _: &Path,
            ) -> seedbox_application::Result<(wire::Machine, wire::Environment)> {
                self.1.lock().unwrap().push(simulation.source.clone());
                Err(seedbox_application::Error::Setup(format!(
                    "fixture prepared {} from {}",
                    request.name,
                    simulation.source.display()
                )))
            }
        }
        impl ExecutionBackend for Spawning {
            fn profile(&self) -> ExecutionProfile {
                self.0.profile.clone()
            }
            fn execute(
                &self,
                request: ExecutionRequest<'_>,
            ) -> seedbox_application::Result<ExecutionReport> {
                // As the Driver executor answers a spawn without a spawner.
                let spawner = request
                    .spawner
                    .ok_or_else(|| seedbox_application::Error::Setup(REFUSAL.into()))?;
                let answer = spawner
                    .prepare(
                        &wire::SpawnRequest {
                            name: "replica".into(),
                            spec: "{}".into(),
                            number: 9,
                        },
                        request.output,
                    )
                    .unwrap_err();
                assert_eq!(
                    answer.to_string(),
                    "fixture prepared replica from /project/seedbox.yaml"
                );
                Ok(ExecutionReport {
                    simulated_time_ns: Some(1),
                    host_wait_ns: 0,
                    reason: StopReason::Completed,
                    workload_exit: Some(WorkloadExit {
                        service: "oracle".into(),
                        code: 0,
                    }),
                    witness: Some(self.0.guests["oracle"].clone()),
                    full_state: None,
                    faults: vec![],
                    machines: vec![],
                    detail: None,
                    properties: None,
                })
            }
        }
        struct Provider(Spawning);
        impl BackendProvider for Provider {
            fn project(
                &self,
                _: &Simulation,
                _: seedbox_spec::backend::CpuBackend,
                _: &ContentStore,
                _: &CancellationToken,
            ) -> seedbox_application::Result<Backends> {
                Ok(Backends {
                    preparation: Box::new(self.0.clone()),
                    execution: Box::new(self.0.clone()),
                })
            }
            fn retained(
                &self,
                inputs: &PreparedInputs,
                _: &ContentStore,
            ) -> seedbox_application::Result<Box<dyn ExecutionBackend>> {
                Ok(Box::new(Spawning(inputs.clone(), self.0 .1.clone())))
            }
        }
        let temporary = tempfile::tempdir().unwrap();
        let store = ContentStore::new(temporary.path().join("store"));
        let (configuration, inputs, _) = project_fixture(&store);
        let sources = Arc::new(Mutex::new(Vec::new()));
        let manager = Arc::new(Manager::new(catalogue::Catalogue::in_memory()));
        let service = ExecutionService::new(
            manager.clone(),
            temporary.path().join("execution"),
            store,
            Arc::new(Provider(Spawning(inputs, sources.clone()))),
        )
        .unwrap();
        let source = manager
            .submit_seeds(seedbox_api::SeedRangeRequest {
                metadata: Default::default(),
                options: Default::default(),
                request_id: "spawning-range".into(),
                spec: SimulationSpec {
                    configuration,
                    inputs: InputSource::Project,
                    seed: Some(1),
                    program: vec![],
                },
                count: 2,
            })
            .unwrap()
            .0
            .metadata
            .id;
        service.execute(source.clone()).unwrap();
        let member = manager.advance_seeds().unwrap().unwrap();
        assert!(matches!(
            manager.describe(&member).unwrap().spec.inputs,
            InputSource::Resolved { .. }
        ));
        service.execute(member.clone()).unwrap();
        for id in [&source, &member] {
            assert_eq!(
                manager.describe(id).unwrap().status.termination,
                Some(seedbox_api::ExecutionTermination::OracleExited),
                "{id}"
            );
        }
        assert_eq!(
            *sources.lock().unwrap(),
            vec![PathBuf::from("/project/seedbox.yaml"); 2]
        );
    }

    #[test]
    fn final_report_cannot_regress_a_committed_oracle_observation() {
        let manager = Manager::new(catalogue::Catalogue::in_memory());
        let configuration = seedbox_application::config::parse(
            "name: test\nmachines: {}\noracle:\n  image: example/oracle\n",
            Path::new("/project/seedbox.yaml"),
            &Default::default(),
        )
        .unwrap();
        let id = manager
            .submit(SubmitRequest {
                metadata: Default::default(),
                options: Default::default(),
                request_id: "late-report".into(),
                spec: SimulationSpec {
                    program: Vec::new(),
                    seed: Some(1),
                    inputs: InputSource::Project,
                    configuration,
                },
            })
            .unwrap()
            .0
            .metadata
            .id;
        manager.begin(&id).unwrap().unwrap();
        manager
            .update(&id, |s| {
                s.status.phase = Phase::Running;
            })
            .unwrap();
        manager.publish_engine_event(
            &id,
            100,
            seedbox_api::EventKind::MachineExited {
                machine: "oracle".into(),
                incarnation: 0,
                code: 0,
            },
        );
        for phase in [Phase::Finalizing, Phase::Completed] {
            manager
                .update(&id, |s| {
                    merge_report_observation(&mut s.status, Some(7), Some(50), None);
                    s.status.phase = phase;
                })
                .unwrap();
            let status = manager.describe(&id).unwrap().status;
            assert_eq!(status.simulated_time_ns, 100);
            assert_eq!(status.oracle_exit_code, Some(0));
        }
    }

    #[test]
    fn deletion_drains_control_io_and_retires_stale_handles_before_removing_files() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let manager = Arc::new(Manager::new(catalogue::Catalogue::in_memory()));
        let service = Arc::new(
            ExecutionService::new(
                manager.clone(),
                root.into(),
                ContentStore::new(root.join("store")),
                Arc::new(WaitingProvider(AtomicBool::new(false), Default::default())),
            )
            .unwrap(),
        );
        let configuration = seedbox_application::config::parse(
            "name: test\nmachines: {}\noracle:\n  image: example/oracle\n",
            Path::new("/project/seedbox.yaml"),
            &Default::default(),
        )
        .unwrap();
        let resource = manager
            .submit(SubmitRequest {
                metadata: Default::default(),
                options: Default::default(),
                request_id: "delete-control-io".into(),
                spec: SimulationSpec {
                    program: Vec::new(),
                    seed: Some(1),
                    inputs: InputSource::Project,
                    configuration,
                },
            })
            .unwrap()
            .0;
        let id = resource.metadata.id;
        manager.begin(&id).unwrap().unwrap();
        manager
            .update(&id, |resource| {
                resource.status.phase = Phase::Running;
            })
            .unwrap();
        let attempt = root.join("runs").join(id.as_str()).join("attempt");
        fs::create_dir_all(&attempt).unwrap();
        manager.attach_worker(&id, &attempt).unwrap();
        let stale = manager.worker(&id).unwrap().unwrap();
        // Hold the same mutex that drive owns throughout RPC and checkpoint I/O.
        let active_operation = stale.lock().unwrap();
        let (finished, completion) = std::sync::mpsc::channel();
        let owner = service.clone();
        let deleting_id = id.clone();
        let (blocked, entered) = std::sync::mpsc::channel();
        let deletion = std::thread::spawn(move || {
            crate::worker::observe_retirement_blocked(blocked);
            finished.send(owner.delete(&deleting_id)).unwrap();
        });
        // Hang guard only: correctness follows from the failed acquisition of
        // the actual gate, which active_operation still owns below.
        entered.recv_timeout(Duration::from_secs(60)).unwrap();
        assert!(manager.describe(&id).unwrap().status.stop_requested);
        // Execution can complete before the held control operation finishes.
        manager
            .update(&id, |resource| {
                resource.status.phase = Phase::Completed;
            })
            .unwrap();
        assert!(matches!(
            completion.try_recv(),
            Err(std::sync::mpsc::TryRecvError::Empty)
        ));
        assert!(attempt.is_dir());
        fs::write(attempt.join("checkpoint-history"), b"finished control I/O").unwrap();
        drop(active_operation);
        completion
            .recv_timeout(Duration::from_secs(60))
            .unwrap()
            .unwrap();
        deletion.join().unwrap();
        assert!(!attempt.exists());
        assert!(matches!(
            manager.describe(&id),
            Err(catalogue::Error::NotFound(_))
        ));
        let mut worker = stale.lock().unwrap();
        assert!(worker.is_retired());
        assert!(matches!(
            worker.apply(&seedbox_api::ControlRequest {
                request_id: "stale".into(),
                command: seedbox_api::ControlCommand::Checkpoint,
            }),
            Err(crate::worker::Error::Retired)
        ));
        assert!(worker.inspect().is_err());
        assert!(!attempt.exists());
    }

    #[test]
    fn completion_retires_control_handles_before_later_deletion() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let manager = Arc::new(Manager::new(catalogue::Catalogue::in_memory()));
        let service = Arc::new(
            ExecutionService::new(
                manager.clone(),
                root.into(),
                ContentStore::new(root.join("store")),
                Arc::new(WaitingProvider(AtomicBool::new(false), Default::default())),
            )
            .unwrap(),
        );
        let configuration = seedbox_application::config::parse(
            "name: test\nmachines: {}\noracle:\n  image: example/oracle\n",
            Path::new("/project/seedbox.yaml"),
            &Default::default(),
        )
        .unwrap();
        let resource = manager
            .submit(SubmitRequest {
                metadata: Default::default(),
                options: Default::default(),
                request_id: "delete-control-io".into(),
                spec: SimulationSpec {
                    program: Vec::new(),
                    seed: Some(1),
                    inputs: InputSource::Project,
                    configuration,
                },
            })
            .unwrap()
            .0;
        let id = resource.metadata.id;
        manager.begin(&id).unwrap().unwrap();
        manager
            .update(&id, |resource| {
                resource.status.phase = Phase::Running;
            })
            .unwrap();
        let attempt = root.join("runs").join(id.as_str()).join("attempt");
        fs::create_dir_all(&attempt).unwrap();
        manager.attach_worker(&id, &attempt).unwrap();
        let stale = manager.worker(&id).unwrap().unwrap();
        // Hold the same mutex that drive owns throughout RPC and checkpoint I/O.
        let active_operation = stale.lock().unwrap();
        let (finished, completion) = std::sync::mpsc::channel();
        let owner = manager.clone();
        let completing_id = id.clone();
        let (blocked, entered) = std::sync::mpsc::channel();
        let finalization = std::thread::spawn(move || {
            crate::worker::observe_retirement_blocked(blocked);
            // ExecutionService::execute uses this order after its receiver drains.
            owner.retire_worker(&completing_id).unwrap();
            owner
                .update(&completing_id, |resource| {
                    resource.status.phase = Phase::Completed;
                })
                .unwrap();
            finished.send(()).unwrap();
        });
        // Hang guard only; the probe establishes actual retirement contention
        // while the test retains the control-I/O gate.
        entered.recv_timeout(Duration::from_secs(60)).unwrap();
        assert_eq!(
            completion.try_recv(),
            Err(std::sync::mpsc::TryRecvError::Empty)
        );
        assert_eq!(manager.describe(&id).unwrap().status.phase, Phase::Running);
        fs::write(attempt.join("checkpoint-history"), b"finished control I/O").unwrap();
        drop(active_operation);
        completion.recv_timeout(Duration::from_secs(60)).unwrap();
        finalization.join().unwrap();
        assert_eq!(
            manager.describe(&id).unwrap().status.phase,
            Phase::Completed
        );
        assert!(manager.worker(&id).unwrap().is_none());
        // Deletion begins after completion has dropped Live and its worker handle.
        service.delete(&id).unwrap();
        assert!(!attempt.exists());
        assert!(matches!(
            manager.describe(&id),
            Err(catalogue::Error::NotFound(_))
        ));
        let mut worker = stale.lock().unwrap();
        assert!(worker.is_retired());
        assert!(matches!(
            worker.apply(&seedbox_api::ControlRequest {
                request_id: "stale".into(),
                command: seedbox_api::ControlCommand::Checkpoint,
            }),
            Err(crate::worker::Error::Retired)
        ));
        assert!(worker.inspect().is_err());
        assert!(!attempt.exists());
    }

    #[test]
    fn preparation_timeout_waits_for_cleanup_and_finishes_without_an_oracle_exit() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let manager = Arc::new(Manager::new(catalogue::Catalogue::in_memory()));
        let provider = Arc::new(WaitingProvider(AtomicBool::new(false), Default::default()));
        let mut service = ExecutionService::new(
            manager.clone(),
            root.into(),
            ContentStore::new(root.join("store")),
            provider.clone(),
        )
        .unwrap();
        service.preparation_limit = Duration::from_millis(10);
        let mut configuration = seedbox_application::config::parse(
            "name: test\nmachines: {}\noracle:\n  image: example/oracle\n",
            Path::new("/project/seedbox.yaml"),
            &Default::default(),
        )
        .unwrap();
        for service in configuration.services.values_mut() {
            service.platform.clear();
        }
        let resource = manager
            .submit(SubmitRequest {
                metadata: Default::default(),
                options: Default::default(),
                request_id: "timeout".into(),
                spec: SimulationSpec {
                    program: Vec::new(),
                    seed: Some(1),
                    inputs: InputSource::Project,
                    configuration,
                },
            })
            .unwrap()
            .0;
        service.execute(resource.metadata.id.clone()).unwrap();
        assert!(provider.0.load(Ordering::Acquire));
        let completed = manager.describe(&resource.metadata.id).unwrap();
        assert_eq!(completed.status.phase, Phase::Completed);
        assert_eq!(
            completed.status.termination,
            Some(ExecutionTermination::PreparationTimeLimit)
        );
        assert_eq!(completed.status.verdict(), TestVerdict::Incomplete);
        assert!(!completed.status.stop_requested);
        assert!(completed.status.stage_timings[&Stage::Preparing].complete);
        assert!(!root
            .join("inputs")
            .join(format!("{}.json", resource.metadata.id))
            .exists());
    }
}
