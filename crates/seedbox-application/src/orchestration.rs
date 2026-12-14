//! Run lifecycle, independent of how machines execute.

use crate::{config::Simulation, execution::*, store::ContentStore, Error, Result};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
};

pub use seedbox_artifacts::record::*;

#[derive(Clone, Debug, Default)]
pub struct RunOptions {
    /// Optional active host-time budget. Never part of the experiment identity.
    pub wall_time_ns: Option<u64>,
    /// An explicit override wins over the resolved seed.
    pub seed: Option<u64>,
    pub cancellation: CancellationToken,
}

pub enum RunProgress<'a> {
    /// Materialized inputs are ready; execution will use this attempt directory.
    Starting { directory: &'a Path },
    /// Preserve any oracle report before fallible artifact finalization.
    Finalizing { report: Option<&'a ExecutionReport> },
}

#[derive(Clone, Debug)]
pub struct Orchestrator {
    pub(crate) start_paused: bool,
    pub(crate) stop_policy: Option<u64>,
    pub(crate) no_timed_inbox: bool,
    pub(crate) resume_checkpoint: Option<PathBuf>,
    pub(crate) observations: Option<PathBuf>,
    pub(crate) program: Vec<seedbox_engine_protocol::input_program::TimedInput>,
    pub(crate) store: ContentStore,
    pub(crate) runs: PathBuf,
    pub(crate) executables: Option<PathBuf>,
    pub(crate) log_policy: LogPolicy,
    pub(crate) spawner: Option<SharedSpawner>,
}

/// Prepares machines the oracle spawns during a run.
#[derive(Clone)]
pub struct SharedSpawner(pub std::sync::Arc<dyn Spawner>);
// The orchestrator only calls a spawner; a panic in it leaves nothing the
// orchestrator reads afterwards half-updated.
impl std::panic::RefUnwindSafe for SharedSpawner {}
impl std::panic::UnwindSafe for SharedSpawner {}
impl std::fmt::Debug for SharedSpawner {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("SharedSpawner")
    }
}

impl Orchestrator {
    /// Hold execution at its first scheduler boundary until resumed by a client.
    pub fn with_start_paused(mut self, paused: bool) -> Self {
        self.start_paused = paused;
        self
    }

    /// End the Driver's rounds at times drawn from `seed`, which must change
    /// no result; see [`ExecutionRequest::stop_policy`].
    pub fn with_stop_policy(mut self, seed: Option<u64>) -> Self {
        self.stop_policy = seed;
        self
    }

    /// Give no machine a timed inbox when `off`, which must change no
    /// result; see [`ExecutionRequest::no_timed_inbox`].
    pub fn with_no_timed_inbox(mut self, off: bool) -> Self {
        self.no_timed_inbox = off;
        self
    }

    /// Continue a saved engine position using the source simulation inputs.
    pub fn with_checkpoint(mut self, path: PathBuf) -> Self {
        self.resume_checkpoint = Some(path);
        self
    }

    pub fn with_observations(mut self, socket: PathBuf) -> Self {
        self.observations = Some(socket);
        self
    }

    pub fn new(store: ContentStore, runs: impl Into<PathBuf>) -> Self {
        Self {
            start_paused: false,
            stop_policy: None,
            no_timed_inbox: false,
            resume_checkpoint: None,
            observations: None,
            program: Vec::new(),
            store,
            runs: runs.into(),
            executables: None,
            log_policy: LogPolicy::default(),
            spawner: None,
        }
    }

    /// Prepare machines the oracle spawns that the prepared inputs do not
    /// retain. The run then retains them, so its replay needs no preparation.
    pub fn with_spawner(mut self, spawner: std::sync::Arc<dyn Spawner>) -> Self {
        self.spawner = Some(SharedSpawner(spawner));
        self
    }

    /// Materialize the retained engine into `directory`, shared by the runs
    /// of this orchestrator and its clones, instead of into each attempt's
    /// inputs. The engine is then copied once and keeps one path, so macOS
    /// assesses it on its first launch only. The caller owns the directory:
    /// it removes or prunes it only while no execution can use it.
    pub fn with_executables(mut self, directory: PathBuf) -> Self {
        self.executables = Some(directory);
        self
    }

    /// Before removing the attempts an orchestrator over `runs` made, remove
    /// their inputs linked to `store`'s objects, so this process need not hash
    /// those objects again ([`ContentStore::remove_inputs`]).
    pub fn remove_inputs(store: &ContentStore, runs: &Path) -> Result<()> {
        let attempts = match fs::read_dir(runs) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            attempts => attempts?,
        };
        for attempt in attempts {
            store.remove_inputs(&attempt?.path().join("inputs"))?;
        }
        Ok(())
    }

    pub fn with_log_policy(mut self, policy: LogPolicy) -> Self {
        self.log_policy = policy;
        self
    }

    pub fn with_program(
        mut self,
        program: Vec<seedbox_engine_protocol::input_program::TimedInput>,
    ) -> Self {
        self.program = program;
        self
    }

    /// Synchronous and runtime-independent: an async caller may use a blocking
    /// task/thread and cancel through the shared token. Calls own no global state.
    pub fn run(
        &self,
        simulation: &Simulation,
        options: RunOptions,
        preparer: &dyn PreparationBackend,
        executor: &dyn ExecutionBackend,
    ) -> Result<Run> {
        let seed = options
            .seed
            .or(simulation.seed)
            .ok_or_else(|| Error::Validation {
                path: "seed".into(),
                message: "provide a seed in RunOptions".into(),
            })?;
        preparer.validate_runtime_inputs()?;
        executor.preflight(None)?;
        // No preflight resource survives preparation.
        let inputs = preparer.prepare(simulation, &self.store)?;
        self.run_prepared(
            simulation,
            RunOptions {
                seed: Some(seed),
                ..options
            },
            inputs,
            executor,
        )
    }

    /// Execute a complete retained closure without consulting preparation sources.
    /// The ordinary execution path still verifies profile, placement and bytes.
    pub fn run_prepared(
        &self,
        simulation: &Simulation,
        options: RunOptions,
        inputs: PreparedInputs,
        executor: &dyn ExecutionBackend,
    ) -> Result<Run> {
        self.run_prepared_observed(simulation, options, inputs, executor, |_| Ok(()))
    }

    /// Publish attempt readiness and the report before fallible finalization. A
    /// server can durably preserve the oracle exit even if a later record write
    /// fails. Finalizing includes None when the backend failed without a report.
    /// A callback failure stops orchestration.
    pub fn run_prepared_observed(
        &self,
        simulation: &Simulation,
        options: RunOptions,
        inputs: PreparedInputs,
        executor: &dyn ExecutionBackend,
        progress: impl FnMut(RunProgress<'_>) -> Result<()>,
    ) -> Result<Run> {
        let seed = options
            .seed
            .or(simulation.seed)
            .ok_or_else(|| Error::Validation {
                path: "seed".into(),
                message: "provide a seed in RunOptions".into(),
            })?;
        let configuration = simulation.clone();
        let identity = RunIdentity {
            program: self.program.clone(),
            version: FORMAT_VERSION,
            seed,
            configuration,
            inputs,
        };
        self.execute(identity, executor, &options, progress)
    }

    fn execute(
        &self,
        identity: RunIdentity,
        executor: &dyn ExecutionBackend,
        options: &RunOptions,
        mut progress: impl FnMut(RunProgress<'_>) -> Result<()>,
    ) -> Result<Run> {
        let cancellation = &options.cancellation;
        let run_id = self.store.put_unsynced(&serde_json::to_vec(&identity)?)?;
        fs::create_dir_all(&self.runs)?;
        let directory = tempfile::Builder::new()
            .prefix(&format!("{}-", &run_id.hex()[..16]))
            .tempdir_in(&self.runs)?
            .keep();
        let mut record = RunRecord {
            run_id,
            attempt: directory
                .file_name()
                .unwrap()
                .to_string_lossy()
                .into_owned(),
            identity,
            log_policy: self.log_policy.clone(),
            omitted_logs: BTreeMap::new(),
            outcome: Outcome::Incomplete,
            report: None,
            error: None,
            logs: BTreeMap::new(),
        };
        // A killed process leaves a durable INCOMPLETE record, never a PASS.
        write_record(&directory, &record)?;
        let output = directory.join("output");
        let execution = (|| -> Result<ExecutionReport> {
            executor.preflight_resume(
                self.resume_checkpoint.as_deref(),
                record.identity.configuration.control.as_ref(),
            )?;
            // Publish an explicit empty live journal before exposing this attempt.
            // Interactive admissions append here; replay inputs come from the program.
            seedbox_artifacts::interventions::Journal::initialize(
                &directory.join("interventions.json"),
            )?;
            executor.validate_retained(&record.identity.inputs)?;
            validate_inputs(&record.identity, executor)?;
            fs::create_dir(&output)?;
            executor.preflight(Some(&output))?;
            let mut artifacts = BTreeMap::new();
            for digest in executor.runtime_inputs(&record.identity.inputs) {
                if !artifacts.contains_key(digest) {
                    let inputs = directory.join("inputs");
                    // The retained engine is the one host-executed input; guest
                    // inputs are only read (see Runtime::select), so they are
                    // linked where they can be and runs share their page cache.
                    let executable = record
                        .identity
                        .inputs
                        .executable()
                        .is_ok_and(|engine| digest == engine);
                    let path = if executable {
                        let directory = self.executables.as_deref().unwrap_or(&inputs);
                        self.store.materialize_executable(digest, directory)?
                    } else {
                        self.store.materialize_input(digest, &inputs)?
                    };
                    artifacts.insert(digest.clone(), path);
                }
            }
            if cancellation.is_cancelled() {
                return Ok(ExecutionReport {
                    host_wait_ns: 0,
                    simulated_time_ns: None,
                    reason: StopReason::Cancelled,
                    workload_exit: None,
                    witness: None,
                    full_state: None,
                    faults: vec![],
                    machines: vec![],
                    detail: Some("cancelled before execution".into()),
                    properties: None,
                });
            }
            let start = seedbox_engine_protocol::host_clock::Instant::now()?;
            progress(RunProgress::Starting {
                directory: &directory,
            })?;
            let limits = crate::config::Limits {
                simulated_time_ns: record.identity.configuration.limits.simulated_time_ns,
                wall_time_ns: options.wall_time_ns.unwrap_or(u64::MAX),
            };
            let allow_crashes = record
                .identity
                .configuration
                .services
                .iter()
                .filter(|(_, service)| service.allow_crashes)
                .map(|(name, _)| name.clone())
                .collect();
            let mut report = executor.execute(ExecutionRequest {
                quantum_ns: record.identity.configuration.simulator.quantum_ns,
                progress_budget: record.identity.configuration.simulator.progress_budget,
                allow_crashes: &allow_crashes,
                start_paused: self.start_paused,
                stop_policy: self.stop_policy,
                no_timed_inbox: self.no_timed_inbox,
                resume_checkpoint: self.resume_checkpoint.as_deref(),
                intervention_history: Some(&directory.join("interventions.json")),
                observations: self.observations.as_deref(),
                seed: record.identity.seed,
                program: &record.identity.program,
                limits: &limits,
                network: &record.identity.configuration.network,
                schedule: &record.identity.configuration.schedule,
                control: record.identity.configuration.control.as_ref(),
                check: &record.identity.configuration.check,
                prepared: &record.identity.inputs,
                artifacts: &artifacts,
                output: &output,
                cancellation,
                spawner: self.spawner.as_ref().map(|spawner| &*spawner.0),
            })?;
            // A backend must enforce its own deadline so blocking calls terminate.
            // This additional guard prevents a late return from being a success.
            // Keep explicit backend/cleanup failures visible even when a
            // cancellation or deadline races with the completed report.
            apply_final_deadline(&mut report, cancellation, limits.wall_time_ns, || {
                Ok(start.elapsed()?)
            })?;
            Ok(report)
        })();
        progress(RunProgress::Finalizing {
            report: execution.as_ref().ok(),
        })?;
        match execution {
            Ok(report) => {
                match classify(&record.identity, &report, self.resume_checkpoint.is_some()) {
                    Ok(outcome) => record.outcome = outcome,
                    Err(error) => {
                        record.outcome = Outcome::Error;
                        record.error = Some(error.to_string());
                    }
                }
                record.report = Some(report);
            }
            Err(error) => {
                record.outcome = Outcome::Error;
                record.error = Some(error.to_string());
            }
        }
        // Preserve backend logs even when execute returned an error.
        if output.symlink_metadata().is_ok() {
            if let Err(error) = retain_logs(&output, &output, &self.store, &mut record, &mut 0) {
                record.outcome = Outcome::Error;
                record.error = Some(match record.error.take() {
                    Some(previous) => format!("{previous}; retaining logs: {error}"),
                    None => format!("retaining logs: {error}"),
                });
            }
        }
        // Seal semantic inputs independently of optional logs. The attempt path
        // stays stable while its completed identity includes interactive actions
        // and the machines its spawns prepared.
        let mut sealed = false;
        if let Some(history) =
            seedbox_artifacts::interventions::read_optional(&directory.join("interventions.json"))?
        {
            if !history.entries.is_empty() {
                seedbox_engine_protocol::input_program::merge_interventions(
                    &mut record.identity.program,
                    &history,
                )
                .map_err(Error::Integrity)?;
                sealed = true;
            }
        }
        if output.is_dir() {
            sealed |= executor.retain_spawned(&mut record.identity.inputs, &output, &self.store)?;
        }
        if sealed {
            record.run_id = self
                .store
                .put_unsynced(&serde_json::to_vec(&record.identity)?)?;
        }
        write_record(&directory, &record)?;
        Ok(Run { directory, record })
    }
}

fn validate_inputs(identity: &RunIdentity, executor: &dyn ExecutionBackend) -> Result<()> {
    crate::fault_inputs::validate_input_program(&identity.configuration, &identity.program)?;
    let inputs = &identity.inputs;
    let machines: BTreeSet<_> = inputs.placement.values().collect();
    if inputs
        .placement
        .keys()
        .ne(identity.configuration.services.keys())
        || machines.iter().copied().ne(inputs.guests.keys())
        || inputs.guests.keys().any(|name| name.is_empty())
    {
        return Err(Error::Integrity(
            "placement must map every service to exactly the prepared machines".into(),
        ));
    }
    if identity.version != FORMAT_VERSION {
        return Err(Error::Integrity("unsupported run format".into()));
    }
    if identity.inputs.profile != executor.profile() {
        return Err(Error::Integrity(
            "execution profile does not match the recorded backend/engine/settings".into(),
        ));
    }
    if identity
        .configuration
        .services
        .keys()
        .ne(identity.inputs.images.keys())
    {
        return Err(Error::Integrity(
            "prepared images must exactly match configured services".into(),
        ));
    }
    if !identity
        .configuration
        .services
        .contains_key(&identity.configuration.check.service)
        || identity.configuration.limits.simulated_time_ns == 0
    {
        return Err(Error::Integrity(
            "invalid check or limits in prepared simulation".into(),
        ));
    }
    Ok(())
}

/// The recorded outcome follows the verdict policy
/// (`seedbox_engine_core::properties::verdict`), with one precedence: a
/// violated property fails the run whatever else happened (a time limit,
/// cancellation, quiescence, an error or a missing oracle exit), as the
/// status verdict does; then the termination rules below apply, an unmet
/// requirement fails a run whose oracle exited, and lost property evidence
/// leaves a passing oracle's run incomplete. `resumed` says whether the run
/// continues from its checkpoint, whose earlier spawns it has no record of.
fn classify(identity: &RunIdentity, report: &ExecutionReport, resumed: bool) -> Result<Outcome> {
    use seedbox_engine_core::properties::{verdict, Findings, Verdict};
    let findings = report.properties.as_ref().map(Findings::from);
    if verdict(Verdict::Incomplete, false, true, findings) == Verdict::Failed {
        return Ok(Outcome::Fail);
    }
    let simulation = &identity.configuration;
    // A backend stopping early may not have a complete effect transcript.
    // Preserve its termination reason and its specific diagnostic first.
    match report.reason {
        StopReason::Cancelled | StopReason::WallTimeLimit | StopReason::Quiescent => {
            return Ok(Outcome::Incomplete)
        }
        StopReason::Error => {
            return Err(Error::Execution(
                report
                    .detail
                    .clone()
                    .unwrap_or("backend reported an error".into()),
            ))
        }
        StopReason::SimulatedTimeLimit => return Ok(Outcome::Timeout),
        StopReason::Completed => {}
    }
    // A spawned machine is not configured; the machines present at stop
    // name it. Its spawn record is in this transcript unless the machine
    // already existed at the checkpoint this run resumed from, and effects
    // on it in this run follow that record. A run from boot spawned every
    // machine it was not prepared with.
    let present = report.machines(&identity.inputs.guests);
    let spawns: BTreeSet<&str> = report
        .faults
        .iter()
        .filter(|fault| fault.action == SPAWN_ACTION)
        .map(|fault| fault.service.as_str())
        .collect();
    let mut spawned = BTreeSet::new();
    for fault in &report.faults {
        let service = fault.service.as_str();
        if fault.applied_at_ns < fault.requested_at_ns {
            return Err(Error::Execution(
                "fault effect must be acknowledged at or after its request time".into(),
            ));
        }
        let configured = simulation.services.contains_key(service);
        let added = !configured && present.contains(service);
        if fault.action == SPAWN_ACTION {
            if !added || !spawned.insert(service) {
                return Err(Error::Execution(format!(
                    "spawn of {service:?} must add a new machine, once, that is present when the run stops"
                )));
            }
        } else if !(configured
            || (added && (spawned.contains(service) || !spawns.contains(service)))
            || (service.is_empty()
                && matches!(
                    fault.action.as_str(),
                    "partition" | "shape" | "drop_connection" | "heal"
                )))
        {
            return Err(Error::Execution(format!(
                "{} effect on {service:?} must name a configured machine, or a spawned machine after its spawn",
                fault.action
            )));
        }
    }
    if !resumed {
        if let Some(machine) = report.machines.iter().find(|machine| {
            !identity.inputs.guests.contains_key(*machine)
                && !simulation.services.contains_key(*machine)
                && !spawned.contains(machine.as_str())
        }) {
            return Err(Error::Execution(format!(
                "machine {machine:?} present when the run stops must be prepared or spawned in this run"
            )));
        }
    }
    let Some(exit) = &report.workload_exit else {
        return Ok(Outcome::Incomplete);
    };
    if exit.service != simulation.check.service {
        return Err(Error::Execution(
            "result is for a different workload service".into(),
        ));
    }
    if report.witness.is_none() {
        return Err(Error::Execution(
            "completed workload is missing its execution witness".into(),
        ));
    }
    if identity.inputs.profile.witness_mode == WitnessMode::FullState && report.full_state.is_none()
    {
        return Err(Error::Execution(
            "requested full-state evidence is missing".into(),
        ));
    }
    if report.full_state.is_some() && !report.full_state_covers(&identity.inputs.guests) {
        return Err(Error::Execution(
            "full-state digests must cover exactly the machines present when the run stops".into(),
        ));
    }
    // Property findings qualify the oracle's exit as the run's verdict does.
    Ok(
        match verdict(Verdict::of_exit(exit.code), true, true, findings) {
            Verdict::Passed => Outcome::Pass,
            Verdict::Failed => Outcome::Fail,
            Verdict::Incomplete | Verdict::Pending => Outcome::Incomplete,
        },
    )
}

fn retain_logs(
    base: &Path,
    directory: &Path,
    store: &ContentStore,
    record: &mut RunRecord,
    retained_bytes: &mut u64,
) -> Result<()> {
    if !fs::symlink_metadata(directory)?.file_type().is_dir() {
        return Err(Error::Integrity(
            "backend output must be a real directory".into(),
        ));
    }
    let entries = fs::read_dir(directory)?
        .map(|entry| entry.map(|e| e.path()))
        .collect::<std::io::Result<BTreeSet<_>>>()?;
    let machines = directory == base.join(MACHINE_OUTPUT_DIR);
    for path in entries {
        if machines && is_bodies_directory(&path)? {
            continue;
        }
        let kind = fs::symlink_metadata(&path)?.file_type();
        if kind.is_dir() {
            retain_logs(base, &path, store, record, retained_bytes)?;
        } else if kind.is_file() {
            let relative = path
                .strip_prefix(base)
                .unwrap()
                .to_str()
                .ok_or_else(|| Error::Integrity("non-UTF-8 log path".into()))?
                .to_owned();
            let size = fs::metadata(&path)?.len();
            if size > record.log_policy.max_file_bytes
                || size
                    > record
                        .log_policy
                        .max_total_bytes
                        .saturating_sub(*retained_bytes)
            {
                record.omitted_logs.insert(
                    relative,
                    format!(
                        "{size} bytes exceeds retention policy; file remains in attempt output"
                    ),
                );
            } else {
                record
                    .logs
                    .insert(relative, store.put_file_unsynced(&path)?);
                *retained_bytes += size;
            }
        } else {
            return Err(Error::Integrity(format!(
                "backend output is not a regular file/directory: {}",
                path.display()
            )));
        }
    }
    Ok(())
}

/// Whether `path`, an entry of the output's machine directory, is a
/// checkpoint's bodies directory. Those are not logs: a fetch retains them as
/// owned objects and then removes them, possibly while the log walk runs, so
/// one that is gone by the time it is examined is skipped too. A file with the
/// same shape of name, such as the manifest of a checkpoint whose ID contains
/// `-bodies-`, is a log.
fn is_bodies_directory(path: &Path) -> Result<bool> {
    if !path
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(seedbox_artifacts::checkpoint::is_bodies_directory)
    {
        return Ok(false);
    }
    match fs::symlink_metadata(path) {
        Ok(metadata) => Ok(metadata.file_type().is_dir()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(true),
        Err(error) => Err(error.into()),
    }
}

// Keep the fallible elapsed read lazy: an explicit error or cancellation must
// retain its existing precedence without consulting the clock at all.
fn apply_final_deadline(
    report: &mut ExecutionReport,
    cancellation: &CancellationToken,
    wall_time_ns: u64,
    elapsed: impl FnOnce() -> Result<std::time::Duration>,
) -> Result<()> {
    if report.reason != StopReason::Error {
        if cancellation.is_cancelled() {
            report.reason = StopReason::Cancelled;
        } else if elapsed()?
            .saturating_sub(std::time::Duration::from_nanos(report.host_wait_ns))
            .as_nanos()
            >= u128::from(wall_time_ns)
        {
            report.reason = StopReason::WallTimeLimit;
        }
    }
    Ok(())
}

#[cfg(test)]
fn incomplete(reason: crate::execution::StopReason) -> crate::execution::ExecutionReport {
    crate::execution::ExecutionReport {
        reason,
        workload_exit: None,
        machines: vec![],
        detail: None,
        witness: None,
        full_state: None,
        host_wait_ns: 0,
        simulated_time_ns: None,
        faults: vec![],
        properties: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use seedbox_test_time::ControlledClock;
    use std::time::Duration;

    #[test]
    fn a_bodies_directory_that_a_fetch_removed_is_still_skipped() {
        let machines = tempfile::tempdir().unwrap();
        let bodies = machines.path().join("checkpoint-saved-bodies-x");
        fs::create_dir(&bodies).unwrap();
        assert!(is_bodies_directory(&bodies).unwrap());
        // Listed by the walk, then removed by a fetch before it is examined.
        fs::remove_dir(&bodies).unwrap();
        assert!(is_bodies_directory(&bodies).unwrap());
        let manifest = machines.path().join("checkpoint-save-bodies-now.json");
        fs::write(&manifest, b"{}").unwrap();
        assert!(!is_bodies_directory(&manifest).unwrap());
        assert!(!is_bodies_directory(&machines.path().join("vmm.stderr")).unwrap());
    }

    #[test]
    fn final_deadline_excludes_accounted_wait_and_keeps_the_exact_boundary() {
        let elapsed = ControlledClock::default();
        elapsed.advance_by(Duration::from_millis(150)).unwrap();
        for (waited_ms, expected) in [
            (150, StopReason::Completed),
            (51, StopReason::Completed),
            (50, StopReason::WallTimeLimit),
            (0, StopReason::WallTimeLimit),
            (200, StopReason::Completed),
        ] {
            let waited = ControlledClock::new(Duration::from_millis(waited_ms));
            let mut report = incomplete(StopReason::Completed);
            report.host_wait_ns = waited.now().as_nanos().try_into().unwrap();
            report.detail = Some("preserved backend report".into());
            apply_final_deadline(
                &mut report,
                &CancellationToken::default(),
                100_000_000,
                || Ok(elapsed.now()),
            )
            .unwrap();
            assert_eq!(report.reason, expected, "accounted wait: {waited_ms}ms");
            assert_eq!(report.detail.as_deref(), Some("preserved backend report"));
            assert_eq!(report.host_wait_ns, waited_ms * 1_000_000);
        }
    }

    #[test]
    fn final_deadline_preserves_error_and_cancellation_without_sampling_elapsed() {
        for (reason, cancelled, expected) in [
            (StopReason::Error, false, StopReason::Error),
            (StopReason::Error, true, StopReason::Error),
            (StopReason::Completed, true, StopReason::Cancelled),
            (StopReason::WallTimeLimit, true, StopReason::Cancelled),
        ] {
            let cancellation = CancellationToken::default();
            if cancelled {
                cancellation.cancel();
            }
            let mut report = incomplete(reason);
            report.detail = Some("preserved backend report".into());
            report.host_wait_ns = 123;
            apply_final_deadline(&mut report, &cancellation, 0, || {
                panic!("error/cancellation must not sample the elapsed clock")
            })
            .unwrap();
            assert_eq!(report.reason, expected);
            assert_eq!(report.detail.as_deref(), Some("preserved backend report"));
            assert_eq!(report.host_wait_ns, 123);
        }
    }

    #[test]
    fn a_violated_property_fails_the_recorded_outcome_whatever_else_happened() {
        use seedbox_engine_protocol::property::Assessment;
        #[derive(Clone, Copy, Debug)]
        enum Found {
            Violated,
            Unmet,
            Lost,
            Nothing,
        }
        let record = seedbox_artifacts::test_support::fixture();
        let base = record.report.clone().unwrap();
        let assessment = |found| {
            let mut assessment = Assessment::default();
            match found {
                Found::Violated => {
                    assessment
                        .violations
                        .push(seedbox_engine_protocol::property::Violation {
                            id: "p".into(),
                            kind: seedbox_engine_protocol::property::Kind::Always,
                            example: seedbox_engine_protocol::property::Example {
                                origin: seedbox_engine_protocol::property::Origin {
                                    machine: "workload".into(),
                                    incarnation: 0,
                                    session: 1,
                                    seq: 1,
                                    time_ns: 0,
                                },
                                details: None,
                                details_truncated: false,
                            },
                        })
                }
                Found::Unmet => assessment.unmet_requirements.push("p".into()),
                Found::Lost => assessment.lost_count = 1,
                Found::Nothing => {}
            }
            assessment
        };
        let classified = |reason, exit: Option<u8>, found: Option<Found>| {
            let mut report = base.clone();
            report.reason = reason;
            report.workload_exit = exit.map(|code| crate::execution::WorkloadExit {
                service: "workload".into(),
                code,
            });
            report.properties = found.map(assessment);
            classify(&record.identity, &report, false).ok()
        };
        use Found::*;
        use StopReason::*;
        for (reason, exit, found, expected) in [
            // A violation decides first, as the status verdict does.
            (SimulatedTimeLimit, None, Some(Violated), Outcome::Fail),
            (Quiescent, None, Some(Violated), Outcome::Fail),
            (Cancelled, Some(0), Some(Violated), Outcome::Fail),
            (Error, None, Some(Violated), Outcome::Fail),
            (Completed, None, Some(Violated), Outcome::Fail),
            (Completed, Some(0), Some(Violated), Outcome::Fail),
            // Otherwise the termination rules apply.
            (SimulatedTimeLimit, None, Some(Lost), Outcome::Timeout),
            (SimulatedTimeLimit, None, Some(Unmet), Outcome::Timeout),
            (Quiescent, None, Some(Nothing), Outcome::Incomplete),
            (Completed, None, Some(Unmet), Outcome::Incomplete),
            (Completed, Some(0), Some(Unmet), Outcome::Fail),
            (Completed, Some(3), Some(Unmet), Outcome::Fail),
            (Completed, Some(0), Some(Lost), Outcome::Incomplete),
            (Completed, Some(0), Some(Nothing), Outcome::Pass),
            (Completed, Some(0), None, Outcome::Pass),
            (Completed, Some(1), Some(Nothing), Outcome::Fail),
            // An oracle that could not decide leaves the run incomplete.
            (Completed, Some(3), None, Outcome::Incomplete),
        ] {
            assert_eq!(
                classified(reason.clone(), exit, found),
                Some(expected),
                "{reason:?} {exit:?} {found:?}"
            );
        }
        assert_eq!(classified(Error, None, Some(Nothing)), None);
    }

    #[test]
    fn final_deadline_propagates_elapsed_failure_without_rewriting_the_report() {
        let mut report = incomplete(StopReason::Completed);
        let error = apply_final_deadline(
            &mut report,
            &CancellationToken::default(),
            100_000_000,
            || Err(Error::Execution("elapsed sample failed".into())),
        )
        .unwrap_err();
        assert!(error.to_string().contains("elapsed sample failed"));
        assert_eq!(report.reason, StopReason::Completed);
    }
}
