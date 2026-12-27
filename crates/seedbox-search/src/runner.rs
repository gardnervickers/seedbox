//! Host runner connecting real prepared `seedbox.yaml` projects to
//! [`seedbox_branch`], in-place PV snapshot rewind, replay, shrinking, and
//! parameter sweeps.
use crate::{
    add_duration,
    bisect::{bisect_point_of_no_return, BisectConfig, BisectReport},
    chain::{run_chain, ChainConfig, ChainReport},
    coverage::{CoverageConfig, CoverageTracker},
    crash_sweep::{crash_sweep, CrashSweepConfig, CrashSweepReport},
    explore::{explore, ExploreConfig, ExploreReport},
    general_oracles::{
        advance_capturing_quiet_branch, probe_quiet_window, quiet_measurement_gap, CleanBaseline,
        GeneralOracleConfig, QuietWindowReport,
    },
    repro::{mutate_for_sweep, Judging, Reproducer, SweepParam},
    scout::{run_plain, run_scout, ScoutConfig, ScoutReport},
    shrink::{shrink, ShrinkConfig, ShrinkReport},
    sub_duration, triage_failure, wait_ready, Failure, FailureClass, Observation,
};
use seedbox_application::{
    config,
    execution::{CancellationToken, ExecutionBackend, PreparedInputs, WitnessMode},
    preparation::{OciPreparer, PreparationContext},
    store::ContentStore,
};
use seedbox_branch::{Branch, Entry, Program, Restore, Run};
use seedbox_driver::driver::{Checkpoint, Driver, EventKind, MachineId};
use seedbox_driver_execution::{
    driver_world::{
        branch::{Machine as BranchMachine, RestoreStats, Retention, Session, Snapshot},
        platform::{self, Host},
        preparation, retained, DriverExecutor,
    },
    runtime_assets::{Inputs as RuntimeDriverInputs, Runtime},
};
use seedbox_machine::machine::{Machine, Timestamp};
use seedbox_spec::backend::CpuBackend;
use std::{
    fs,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

pub(crate) struct SessionRestore<'a>(pub(crate) &'a mut Session);

impl Restore<BranchMachine> for SessionRestore<'_> {
    fn restore(
        &mut self,
        checkpoint: &Checkpoint<Snapshot>,
    ) -> std::result::Result<Driver<BranchMachine>, seedbox_driver::driver::Error<String>> {
        self.0.restore(checkpoint)
    }
}

/// Result of verifying a discovered failure from a cold boot (time 0, no checkpoints).
#[derive(Clone, Debug)]
pub struct ColdReplayResult {
    pub reproduced: bool,
    pub matched_kind: bool,
    /// What a required check could not measure during the confirmation.
    pub unmeasured: Option<String>,
    pub elapsed: Duration,
    pub failure: Option<Failure>,
}

/// Inputs required to prepare and launch a real Seedbox project for branching.
#[derive(Clone, Debug)]
pub struct ProjectInputs {
    /// Path to `seedbox.yaml` or its directory.
    pub project: PathBuf,
    /// Path to the signed `seedbox` executable (used as the PV worker).
    pub engine: PathBuf,
    /// Path to `driver-runtime.tar.gz`.
    pub runtime_archive: PathBuf,
    /// Content-store cache directory (reused across runs to avoid re-exporting OCI layers).
    pub cache_dir: PathBuf,
    pub seed: u64,
    /// Memory cap (bytes) for retained CoW snapshots per worker.
    pub snapshot_limit_bytes: u64,
    /// Compare full RAM on every snapshot/rewind (slower, for validation).
    pub verify_snapshots: bool,
    /// Enable torn-write crash disk loss (keeps a seeded subset of unflushed sectors on crash).
    pub torn_writes: bool,
}

/// Result of a single advance+rewind cycle in [`RewindBenchReport`].
#[derive(Clone, Debug)]
pub struct RewindCycle {
    pub advance_wall: Duration,
    pub rewind_wall: Duration,
    pub restore: RestoreStats,
}

/// Measured snapshot/rewind performance on a real prepared project.
#[derive(Clone, Debug)]
pub struct RewindBenchReport {
    pub prepare_wall: Duration,
    pub boot_wall: Duration,
    pub save_wall: Duration,
    pub ready_at_ns: u64,
    pub services: Vec<String>,
    pub cycles: Vec<RewindCycle>,
}

/// An OCI-prepared project that can cheaply materialize multiple isolated
/// [`Session`]s in parallel across lanes without re-running Docker preparation.
pub struct PreparedProject {
    prepared_inputs: PreparedInputs,
    driver_inputs: RuntimeDriverInputs,
    control_service: Option<String>,
    engine: PathBuf,
    cache_dir: PathBuf,
    snapshot_limit_bytes: u64,
    verify_snapshots: bool,
    pub prepare_wall: Duration,
    _work: tempfile::TempDir,
}

impl PreparedProject {
    /// Prepare a `seedbox.yaml` project once (exporting/caching OCI layers).
    pub fn prepare(inputs: &ProjectInputs) -> Result<Self, String> {
        let started = Instant::now();
        let yaml = project_file(&inputs.project)?;
        let host = Host::current();
        let arch = host.guest(CpuBackend::Pv).ok_or_else(|| {
            format!(
                "PV branching requires a Driver host: {}",
                platform::hosts_for(CpuBackend::Pv)
            )
        })?;
        let app_arch = match arch {
            seedbox_spec::definition::Architecture::Aarch64 => {
                seedbox_application::guest::Architecture::Arm64
            }
            seedbox_spec::definition::Architecture::X86_64 => {
                seedbox_application::guest::Architecture::Amd64
            }
        };
        let mut simulation =
            config::load_for_architecture(&yaml, &std::env::vars().collect(), app_arch)
                .map_err(|e| format!("load project: {e}"))?;
        simulation.disk.torn_writes = inputs.torn_writes;

        let work = tempfile::tempdir().map_err(|e| format!("tempdir: {e}"))?;
        let runtime_dir = work.path().join("runtime");
        fs::create_dir_all(&runtime_dir).map_err(|e| format!("runtime dir: {e}"))?;
        let runtime = Runtime::from_archive(&inputs.runtime_archive, &runtime_dir)
            .map_err(|e| format!("extract runtime: {e}"))?;
        let driver_inputs = runtime
            .select(CpuBackend::Pv, arch)
            .map_err(|e| format!("select runtime: {e}"))?;

        let executor =
            DriverExecutor::for_preparation(&simulation, WitnessMode::Exits, CpuBackend::Pv)
                .map_err(|e| format!("executor profile: {e}"))?;
        let oci = OciPreparer {
            docker: connect_docker()?,
            engine: inputs.engine.clone(),
            profile: executor.profile(),
        };

        fs::create_dir_all(&inputs.cache_dir).map_err(|e| format!("cache dir: {e}"))?;
        let store = ContentStore::new(&inputs.cache_dir);
        let cancel = CancellationToken::default();
        let prep_ctx = PreparationContext::new(work.path().join("prep"), cancel)
            .map_err(|e| format!("prep context: {e}"))?;
        let digests = oci
            .runtime_digests(&driver_inputs, &store, &prep_ctx)
            .map_err(|e| format!("runtime digests: {e}"))?;
        let transport = seedbox_application::container_images::ContainerTransport {
            docker: oci.docker.clone(),
            cancellation: prep_ctx.cancellation.clone(),
            progress: |_| {},
            export_cache: Some(digests.engine().clone()),
        };
        let mut prepared_inputs = oci
            .prepare_driver_with_transport(&simulation, &store, &prep_ctx, &transport, &digests)
            .map_err(|e| format!("prepare OCI: {e}"))?;
        preparation::retain_oci_prepared(
            &mut prepared_inputs,
            &simulation,
            &digests,
            &store,
            &|| prep_ctx.check(),
        )
        .map_err(|e| format!("retain preparation: {e}"))?;

        let control_service = simulation.control.as_ref().map(|c| c.service.clone());
        Ok(Self {
            prepared_inputs,
            driver_inputs,
            control_service,
            engine: inputs.engine.clone(),
            cache_dir: inputs.cache_dir.clone(),
            snapshot_limit_bytes: inputs.snapshot_limit_bytes,
            verify_snapshots: inputs.verify_snapshots,
            prepare_wall: started.elapsed(),
            _work: work,
        })
    }

    /// Materialize an independent branching [`Session`] in its own temp directory
    /// for a given `seed`. Safe to call concurrently from parallel lane threads.
    pub fn open_session(&self, seed: u64) -> Result<(Session, tempfile::TempDir), String> {
        let lane_dir = tempfile::tempdir().map_err(|e| format!("lane tempdir: {e}"))?;
        let inputs_dir = lane_dir.path().join("inputs");
        let store = ContentStore::new(&self.cache_dir);
        let prepared = retained::materialize_prepared(
            &self.prepared_inputs,
            &store,
            &self.driver_inputs,
            &self.engine,
            seed,
            self.control_service.as_deref(),
            &inputs_dir,
        )
        .map_err(|e| format!("materialize prepared: {e}"))?;

        let session_dir = lane_dir.path().join("session");
        fs::create_dir_all(&session_dir).map_err(|e| format!("session dir: {e}"))?;
        let retention = Retention {
            limit_bytes: self.snapshot_limit_bytes,
            verify: self.verify_snapshots,
        };
        let session = Session::open(
            prepared,
            Some(self.driver_inputs.clone()),
            seed,
            &session_dir,
            Some(retention),
        )
        .map_err(|e| format!("open branch session: {e}"))?;
        Ok((session, lane_dir))
    }
}

fn project_file(path: &Path) -> Result<PathBuf, String> {
    if path.is_dir() {
        Ok(path.join("seedbox.yaml"))
    } else {
        Ok(path.to_path_buf())
    }
}

fn connect_docker() -> Result<bollard::Docker, String> {
    bollard::Docker::connect_with_defaults().map_err(|e| format!("docker connection: {e}"))
}

/// Prepare a `seedbox.yaml` project once and return a branching [`Session`]
/// backed by in-worker retained PV snapshots.
pub fn open_project(
    inputs: &ProjectInputs,
) -> Result<(Session, (PreparedProject, tempfile::TempDir), Duration), String> {
    let prepared = PreparedProject::prepare(inputs)?;
    let prep_wall = prepared.prepare_wall;
    let (session, lane_dir) = prepared.open_session(inputs.seed)?;
    Ok((session, (prepared, lane_dir), prep_wall))
}

/// Measure preparation, boot-to-ready, retained snapshot save, and `cycles`
/// advance+rewind iterations on a real prepared project.
pub fn bench_rewind(
    inputs: &ProjectInputs,
    ready_timeout: Duration,
    step_window: Duration,
    cycles: usize,
) -> Result<RewindBenchReport, String> {
    let (mut session, _work, prepare_wall) = open_project(inputs)?;
    let services = session.service_names();

    let boot_start = Instant::now();
    let driver = session.boot().map_err(|e| format!("boot: {e}"))?;
    let mut run = Run::new(driver, Program::default()).map_err(|e| format!("run: {e}"))?;
    let _ = wait_ready(&mut run, ready_timeout).map_err(|e| format!("wait_ready: {e}"))?;
    let ready_at = run.now();
    let boot_wall = boot_start.elapsed();

    let save_start = Instant::now();
    let root = run.save().map_err(|e| format!("save: {e}"))?;
    let save_wall = save_start.elapsed();
    // Drop the booted run so parked PV workers rewind in place.
    drop(run);

    let mut results = Vec::with_capacity(cycles);
    for _ in 0..cycles {
        let rewind_start = Instant::now();
        let mut restorer = SessionRestore(&mut session);
        let mut branch = root
            .restore(&mut restorer)
            .map_err(|e| format!("restore: {e}"))?;
        let rewind_wall = rewind_start.elapsed();
        let restore = session.last_restore();

        let adv_start = Instant::now();
        let until = add_duration(branch.now(), step_window);
        let _ = branch.advance(until).map_err(|e| format!("advance: {e}"))?;
        let advance_wall = adv_start.elapsed();
        drop(branch);

        results.push(RewindCycle {
            advance_wall,
            rewind_wall,
            restore,
        });
    }

    Ok(RewindBenchReport {
        prepare_wall,
        boot_wall,
        save_wall,
        ready_at_ns: ready_at.as_nanos(),
        services,
        cycles: results,
    })
}

/// Confirm a finding from a cold boot by replaying the reproducer that was
/// saved for it, decoded from its own serialized form.
pub fn verify_cold_replay(
    session: &mut Session,
    repro: &Reproducer,
    services: &[String],
) -> Result<ColdReplayResult, String> {
    let started = Instant::now();
    let report = replay_in_world(&mut SessionRef(session), repro, services, None, None)?;
    Ok(ColdReplayResult {
        reproduced: report.reproduced,
        matched_kind: report.matched_kind,
        unmeasured: report.unmeasured,
        elapsed: started.elapsed(),
        failure: report.failure,
    })
}

pub(crate) use world::*;

/// The evaluation plumbing every reproducer tool runs on: the world it
/// boots and restores, and the measurement plan it shares.
///
/// Crate-private, because nothing outside the crate drives a tool this way;
/// `crate::test_support` re-exports it with the `test-support` feature so the
/// integration tests can evaluate a saved finding in a scripted cluster.
pub(crate) mod world {
    use super::*;

    /// What a reproducer tool needs from a prepared world: a fresh cluster of the
    /// same project, and a rewind of a checkpoint this world took earlier.
    ///
    /// The tools are written against this rather than against a Docker-backed
    /// session so the same evaluation and the same verdict can be driven by a
    /// scripted cluster: what decides a candidate is then the code that decides it
    /// in production, not a hand-assembled copy of it.
    pub trait BranchWorld {
        type Machine: Machine + Send + 'static;

        /// Boot a fresh cluster at time zero.
        fn boot(&mut self) -> Result<Run<Self::Machine>, String>;

        /// This world's service names, in position order. A candidate project can
        /// have renamed one, which is why each world is asked for its own.
        fn service_names(&self) -> Vec<String>;

        /// Restore a checkpoint this world took.
        fn restore(
            &mut self,
            branch: &Branch<<Self::Machine as Machine>::Snapshot>,
        ) -> Result<Run<Self::Machine>, String>;
    }

    /// A prepared Docker-backed session, as a world the tools can evaluate in.
    pub struct SessionWorld {
        pub(crate) session: Session,
        pub(crate) _work: (PreparedProject, tempfile::TempDir),
    }

    impl BranchWorld for SessionWorld {
        type Machine = BranchMachine;

        fn service_names(&self) -> Vec<String> {
            self.session.service_names()
        }

        fn boot(&mut self) -> Result<Run<BranchMachine>, String> {
            let driver = self.session.boot().map_err(|e| format!("boot: {e}"))?;
            Run::new(driver, Program::default()).map_err(|e| format!("run: {e}"))
        }

        fn restore(&mut self, branch: &Branch<Snapshot>) -> Result<Run<BranchMachine>, String> {
            let mut restorer = SessionRestore(&mut self.session);
            branch
                .restore(&mut restorer)
                .map_err(|e| format!("restore: {e}"))
        }
    }

    /// A session borrowed as a world, for a confirmation inside a session its
    /// caller keeps using.
    pub struct SessionRef<'a>(pub &'a mut Session);

    impl BranchWorld for SessionRef<'_> {
        type Machine = BranchMachine;

        fn service_names(&self) -> Vec<String> {
            self.0.service_names()
        }

        fn boot(&mut self) -> Result<Run<BranchMachine>, String> {
            let driver = self.0.boot().map_err(|e| format!("boot: {e}"))?;
            Run::new(driver, Program::default()).map_err(|e| format!("run: {e}"))
        }

        fn restore(&mut self, branch: &Branch<Snapshot>) -> Result<Run<BranchMachine>, String> {
            let mut restorer = SessionRestore(self.0);
            branch
                .restore(&mut restorer)
                .map_err(|e| format!("restore: {e}"))
        }
    }

    /// How a tool evaluates one saved finding over and over: the measurement
    /// boundary every evaluation shares, and the checkpoint it can restore.
    ///
    /// The boundary is always taken by the one readiness routine running from boot
    /// on this world (see [`Judging::acquire_ready`]). A checkpoint is only reused
    /// when it was taken at or after that boundary; an anchor inside the world's
    /// startup is no anchor at all, and every evaluation then runs from boot
    /// through the same routine, which is what a cold replay does.
    pub struct EvaluationPlan<M: Machine> {
        /// The judging each evaluation uses, carrying the shared mark where there
        /// is one.
        pub judging: Judging,
        /// The checkpoint to restore, when one can be shared.
        anchor: Option<Branch<M::Snapshot>>,
        /// Where that checkpoint was taken.
        pub anchor_at: Option<Timestamp>,
    }

    impl<M: Machine> EvaluationPlan<M> {
        /// Whether every evaluation restores a shared checkpoint.
        pub fn shares_an_anchor(&self) -> bool {
            self.anchor.is_some()
        }
    }

    /// Prepare the measurement boundary and the anchor for a tool that is about to
    /// evaluate one saved finding repeatedly.
    ///
    /// `anchor_at` is where the caller would like to resume from; it is honoured
    /// only if this world is ready by then.
    pub fn prepare_evaluation_plan<W>(
        world: &mut W,
        judging: &Judging,
        anchor_at: Timestamp,
    ) -> Result<EvaluationPlan<W::Machine>, String>
    where
        W: BranchWorld,
        <W::Machine as Machine>::Error: Send + std::fmt::Display + 'static,
        <W::Machine as Machine>::Context: 'static,
    {
        let mut run = world.boot()?;
        let (_, mark) = judging
            .anchor_ready_mark(&mut run, anchor_at)
            .map_err(|e| format!("advance to anchor: {e}"))?;
        // A checkpoint can only be shared when the boundary is behind it and the
        // anchor is still where the caller asked for it: readiness cannot be
        // observed behind a restore, and a world still starting up at the anchor
        // would have its first faults delivered before any checkpoint.
        let usable = (!judging.needs_ready_mark() || mark.is_some()) && run.now() <= anchor_at;
        let anchor = if usable && run.finished().is_none() && anchor_at > Timestamp::from_nanos(0) {
            Some(run.save().map_err(|e| format!("save anchor: {e}"))?)
        } else {
            None
        };
        let anchor_at = anchor.as_ref().map(|_| run.now());
        drop(run);
        Ok(EvaluationPlan {
            judging: Judging {
                ready: mark,
                ..judging.clone()
            },
            anchor,
            anchor_at,
        })
    }

    /// Start one evaluation of `program` under `plan`: restore the shared anchor
    /// where there is one, and otherwise boot and take this world's own boundary
    /// the same way a cold replay does.
    fn start_evaluation<W>(
        world: &mut W,
        plan: &EvaluationPlan<W::Machine>,
        program: &Program,
    ) -> Result<(Run<W::Machine>, Judging), String>
    where
        W: BranchWorld,
        <W::Machine as Machine>::Error: Send + std::fmt::Display + 'static,
        <W::Machine as Machine>::Context: 'static,
    {
        match &plan.anchor {
            Some(branch) => {
                let mut run = world.restore(branch)?;
                let pending: Vec<_> = program
                    .pending()
                    .iter()
                    .filter(|i| i.at >= run.now())
                    .cloned()
                    .collect();
                run.replace_pending(pending)
                    .map_err(|e| format!("set pending: {e}"))?;
                Ok((run, plan.judging.clone()))
            }
            None => {
                let mut run = world.boot()?;
                run.replace_pending(program.pending().to_vec())
                    .map_err(|e| format!("set pending: {e}"))?;
                // This run's own boundary, from its own boot, with its own inputs
                // in place: the same routine, so the same window. Nothing waits for
                // readiness when no check is measured against it.
                let mark = if plan.judging.needs_ready_mark() {
                    plan.judging
                        .acquire_ready(&mut run)
                        .map_err(|e| format!("wait_ready: {e}"))?
                        .1
                } else {
                    None
                };
                Ok((
                    run,
                    Judging {
                        ready: mark,
                        ..plan.judging.clone()
                    },
                ))
            }
        }
    }

    /// Cold-boot a world and replay a decoded reproducer in it.
    ///
    /// This is what `replay` answers with, and what a baseline confirmation uses:
    /// a fresh boot, this world's own measurement boundary taken from that boot,
    /// the saved inputs, the saved horizon and the saved judging.
    pub fn replay_in_world<W>(
        world: &mut W,
        repro: &Reproducer,
        services: &[String],
        until_override_ms: Option<u64>,
        dump_logs: Option<&str>,
    ) -> Result<ReplayReport, String>
    where
        W: BranchWorld,
        <W::Machine as Machine>::Error: Send + std::fmt::Display + 'static,
        <W::Machine as Machine>::Context: 'static,
    {
        let until = until_override_ms
            .map(|ms| Timestamp::from_nanos(ms.saturating_mul(1_000_000)))
            .unwrap_or_else(|| repro.until());
        let started = Instant::now();
        let program = repro.to_program(services)?;
        let mut judging = repro.judging();
        let mut run = world.boot()?;
        run.replace_pending(program.pending().to_vec())
            .map_err(|e| format!("set pending: {e}"))?;
        // This world's own measurement boundary, from its own boot with the saved
        // inputs in place — the one way a mark is ever taken.
        if judging.needs_ready_mark() {
            let (_, mark) = judging
                .acquire_ready(&mut run)
                .map_err(|e| format!("cold wait_ready: {e}"))?;
            judging.ready = mark;
        }
        let observation = Observation {
            until,
            judged: repro.judge_invoked,
        };
        let evaluation = judging
            .observe(&mut run, observation)
            .map_err(|e| format!("cold replay: {e}"))?;
        let dumped_logs = match dump_logs {
            Some(filter) => collect_dumped_logs(run.trace(), services, filter),
            None => Vec::new(),
        };
        let reproduced = evaluation.failure.is_some();
        let matched_kind = evaluation
            .failure
            .as_ref()
            .is_some_and(|f| repro.matches(f));
        drop(run);
        Ok(ReplayReport {
            prepare_wall: Duration::ZERO,
            replay_wall: started.elapsed(),
            reproduced,
            matched_kind,
            unmeasured: evaluation.coverage.gap(),
            failure: evaluation.failure,
            dumped_logs,
        })
    }

    /// Why a run that did not fail never faced the faults it was asked to test,
    /// if it did not: an offset moved one past the horizon, the workload was
    /// over before it was due, or the Driver refused it, as it refuses to drop a
    /// connection this project never opened. Faults neither the saved finding
    /// nor this sweep point scheduled before the saved run failed are not part
    /// of the question.
    fn untested_fault<M>(repro: &Reproducer, mutated: &Reproducer, run: &Run<M>) -> Option<String>
    where
        M: Machine + Send + 'static,
        M::Context: 'static,
        M::Error: Send + 'static,
    {
        let reached = repro.failure_at_ns.unwrap_or(u64::MAX).min(repro.until_ns);
        let mut checked = std::collections::BTreeSet::new();
        let faults = mutated
            .inputs
            .iter()
            .chain(&repro.inputs)
            .filter(|input| input.at_ns <= reached && !input.what.is_recovery());
        for input in faults {
            let key = input.key.as_str();
            if !checked.insert(key) {
                continue;
            }
            let mut delivered = run.program().delivered().iter();
            if !delivered.any(|given| given.key.as_str() == key) {
                return Some(format!(
                    "fault `{key}` was never delivered: it fell past the horizon, or the workload \
                     finished first"
                ));
            }
            let refused = run.trace().records().any(|record| {
                matches!(&record.entry, Entry::Event(event)
                    if matches!(&**event, EventKind::InputRejected { key: refused, .. }
                        if refused.as_str() == key))
            });
            if refused {
                return Some(format!(
                    "fault `{key}` was refused by this project's cluster"
                ));
            }
        }
        None
    }

    /// Sweep one parameter of a saved finding across `values` in any world.
    ///
    /// Every point is evaluated through the same plan: one measurement boundary
    /// taken from boot, one anchor shared only when readiness precedes it, and the
    /// saved horizon plus an optional completion allowance. What a point could not
    /// measure travels with it.
    pub fn sweep_in_world<W>(
        world: &mut W,
        repro: &Reproducer,
        services: &[String],
        param: SweepParam,
        fault_idx: usize,
        values: &[i64],
        allowance: Duration,
    ) -> Result<SweepReport, String>
    where
        W: BranchWorld,
        <W::Machine as Machine>::Error: Send + std::fmt::Display + 'static,
        <W::Machine as Machine>::Context: 'static,
    {
        let observation = repro.observation();
        let mut mutated = Vec::with_capacity(values.len());
        let mut earliest_ns = u64::MAX;
        for &val in values {
            let m = mutate_for_sweep(repro, param, fault_idx, val)?;
            if let Some(first) = m.inputs.first() {
                earliest_ns = earliest_ns.min(first.at_ns);
            }
            mutated.push((val, m));
        }

        let anchor_start = Instant::now();
        let anchor_at = anchor_before(
            (earliest_ns != u64::MAX).then(|| Timestamp::from_nanos(earliest_ns)),
            Duration::from_millis(10),
            observation.until,
        );
        let plan = prepare_evaluation_plan(world, &repro.judging(), anchor_at)?;
        let anchor_wall = anchor_start.elapsed();

        let mut points = Vec::with_capacity(mutated.len());
        for (val, m) in mutated {
            let pt_start = Instant::now();
            let prog = m.to_program(services)?;
            let (mut run, judging) = start_evaluation(world, &plan, &prog)?;
            let evaluation = judging
                .observe_to_completion(&mut run, observation, allowance)
                .map_err(|e| format!("sweep point {val}: {e}"))?;
            let (failed, matched, class, oracle_tag) = match &evaluation.failure {
                Some(f) => {
                    let t = triage_failure(f);
                    (true, repro.matches(f), Some(t.class), t.oracle_tag)
                }
                None => (false, false, None, None),
            };
            // Without its faults a clean run has not tested the finding.
            let untested = if failed {
                None
            } else {
                untested_fault(repro, &m, &run)
            };
            drop(run);
            points.push(SweepPoint {
                value_ms: val,
                decided: evaluation.decided() && untested.is_none(),
                failed,
                matched,
                unmeasured: evaluation.coverage.gap(),
                undecided_because: untested.or_else(|| evaluation.undecided_because()),
                ran_to_ns: evaluation.ran_to.as_nanos(),
                allowance_used: evaluation.allowance_used,
                class,
                oracle_tag,
                elapsed: pt_start.elapsed(),
            });
        }

        Ok(SweepReport {
            prepare_wall: Duration::ZERO,
            anchor_wall,
            anchor_at_ns: plan.anchor_at.map(|at| at.as_nanos()).unwrap_or(0),
            shared_anchor: plan.shares_an_anchor(),
            param,
            points,
        })
    }

    /// Verify a candidate against a saved finding in two worlds of any kind.
    #[cfg(any(test, feature = "test-support"))]
    ///
    /// This is what `verify-fix` decides with: the baseline replay, the candidate
    /// points and the verdict all come from here, so a scripted cluster exercises
    /// the same decision a prepared project does.
    pub fn verify_fix_in_worlds<W>(
        baseline_world: &mut W,
        candidate_world: &mut W,
        repro: &Reproducer,
        fault_idx: usize,
        offset_range_ms: i64,
        step_ms: i64,
        skip_baseline: bool,
    ) -> Result<VerifyFixReport, String>
    where
        W: BranchWorld,
        <W::Machine as Machine>::Error: Send + std::fmt::Display + 'static,
        <W::Machine as Machine>::Context: 'static,
    {
        let baseline = if skip_baseline {
            None
        } else {
            let names = baseline_world.service_names();
            Some(replay_in_world(baseline_world, repro, &names, None, None)?)
        };
        let offset_sweep_applies = !repro.inputs.is_empty();
        let values = offset_grid(offset_range_ms, step_ms, offset_sweep_applies);
        let candidate_names = candidate_world.service_names();
        let candidate_sweep = sweep_in_world(
            candidate_world,
            repro,
            &candidate_names,
            SweepParam::OffsetMs,
            fault_idx,
            &values,
            completion_allowance(repro),
        )?;
        Ok(verify_fix_report(
            baseline.as_ref(),
            skip_baseline,
            candidate_sweep,
            offset_sweep_applies,
        ))
    }
}

/// Output of `seedbox-search check-oracles`.
#[derive(Debug)]
pub struct OracleCheckReport {
    pub prepare_wall: Duration,
    pub run_wall: Duration,
    pub ready_at: Timestamp,
    pub finished_at: Timestamp,
    pub baseline: CleanBaseline,
    pub quiet_window: Option<QuietWindowReport>,
    pub failure: Option<Failure>,
    /// Why this check reached no conclusion, where it did not: the workload
    /// never concluded, or a requested measurement never happened. Measuring
    /// nothing is not a pass. Positive failure evidence still wins.
    pub indeterminate: Option<String>,
    pub coverage: CoverageTracker,
}

/// Run a clean workload pass plus an optional forked quiet-window quiescence
/// probe (`Pause(oracle)` -> `drain_grace` -> `quiet_window`) to evaluate the
/// general-purpose runtime oracles and inspect per-service CPU/packet metrics.
pub fn check_project_oracles(
    inputs: &ProjectInputs,
    oracles: &GeneralOracleConfig,
    ready_timeout: Duration,
    quiet_at_ms: Option<u64>,
    max_run: Duration,
    coverage: &CoverageConfig,
) -> Result<OracleCheckReport, String> {
    let (mut session, _work, prepare_wall) = open_project(inputs)?;
    coverage.enable(&mut session)?;
    let mut coverage = CoverageTracker::new(coverage);
    let started = Instant::now();
    let driver = session.boot().map_err(|e| format!("boot: {e}"))?;
    let mut run = Run::new(driver, Program::default()).map_err(|e| format!("run: {e}"))?;
    let _ = wait_ready(&mut run, ready_timeout).map_err(|e| format!("wait_ready: {e}"))?;
    let ready_at = run.now();
    let ready_fp = run
        .barrier(|b| b.world_footprint())
        .map_err(|e| format!("ready footprint: {e}"))?;
    let ready_cov = run
        .take_coverage()
        .map_err(|e| format!("ready coverage: {e}"))?;
    let _ = coverage.observe(ready_cov);
    coverage.mark_boot_complete();

    let max_until = add_duration(ready_at, max_run);
    let quiet_branch = if oracles.needs_quiet_probe() {
        advance_capturing_quiet_branch(
            &mut run,
            ready_at,
            max_until,
            quiet_at_ms.map(Duration::from_millis),
        )?
    } else {
        let _ = run
            .advance(max_until)
            .map_err(|e| format!("advance: {e}"))?;
        None
    };
    let finished_at = run.now();
    let fp = run
        .barrier(|b| b.world_footprint())
        .map_err(|e| format!("footprint: {e}"))?;
    let end_cov = run
        .take_coverage()
        .map_err(|e| format!("end coverage: {e}"))?;
    let _ = coverage.observe(end_cov);
    let baseline = CleanBaseline::measure(&ready_fp, ready_at, &fp, finished_at);

    // This run is the clean control, so the checks that compare against one
    // cannot apply to it; the rest do.
    let control_judging = Judging {
        oracles: oracles.clone(),
        baseline: None,
        ..Judging::default()
    };
    let (mut failure, _) = control_judging
        .detect(&mut run)
        .map_err(|e| format!("check oracles: {e}"))?;
    let exit = run.finished();
    let clean_exit = matches!(
        exit,
        Some(seedbox_machine::machine::ExitReason::ProgramExit { code: 0 })
    );
    drop(run);

    let mut quiet_window = None;
    if let Some(branch) = quiet_branch {
        let mut restorer = SessionRestore(&mut session);
        let mut qrun = branch
            .restore(&mut restorer)
            .map_err(|e| format!("quiet restore: {e}"))?;
        let (qreport, qfail) = probe_quiet_window(&mut qrun, oracles)?;
        drop(qrun);
        if failure.is_none() {
            failure = qfail;
        }
        quiet_window = Some(qreport);
    }

    let indeterminate =
        oracle_check_indeterminate(clean_exit, exit, max_run, oracles, quiet_window.as_ref());

    Ok(OracleCheckReport {
        prepare_wall,
        run_wall: started.elapsed(),
        ready_at,
        finished_at,
        baseline,
        quiet_window,
        failure,
        indeterminate,
        coverage,
    })
}

/// The offsets a candidate is checked at: the saved timing first, then the
/// neighbourhood around it.
///
/// Zero is always included and always first. A grid that only stepped from
/// `-range` would step over the saved timing whenever the range is not a
/// multiple of the step, which is the one offset the finding is known at.
fn offset_grid(range_ms: i64, step_ms: i64, neighbourhood: bool) -> Vec<i64> {
    let mut values = vec![0i64];
    if neighbourhood {
        let range = range_ms.saturating_abs();
        let step = step_ms.max(1);
        let mut value = -range;
        while value <= range {
            if value != 0 {
                values.push(value);
            }
            let Some(next) = value.checked_add(step) else {
                break;
            };
            value = next;
        }
        values[1..].sort_unstable();
        values.dedup();
    }
    values
}

/// Build the inclusive sweep value list `[min_ms..=max_ms]` stepping by
/// `step_ms` without overflowing at `i64::MAX`.
fn sweep_grid(min_ms: i64, max_ms: i64, step_ms: i64) -> Result<Vec<i64>, String> {
    if step_ms <= 0 || max_ms < min_ms {
        return Err("sweep requires step_ms > 0 and max_ms >= min_ms".into());
    }
    let mut values = Vec::new();
    let mut v = min_ms;
    while v <= max_ms {
        values.push(v);
        let Some(next) = v.checked_add(step_ms) else {
            break;
        };
        v = next;
    }
    Ok(values)
}

/// Pick the arm's highest-priority failure for `--reproducer` and
/// `--verify-cold`, preferring minimized non-EIO findings over expected
/// fail-stops on injected disk EIO.
fn select_best_failure<'a>(
    failures: &'a [Failure],
    shrunk: &'a [ShrinkReport],
) -> Option<&'a Failure> {
    shrunk
        .iter()
        .map(|s| &s.failure)
        .filter(|f| triage_failure(f).class != FailureClass::ExpectedFailStopOnEio)
        .min_by_key(|f| triage_failure(f).class)
        .or_else(|| {
            failures
                .iter()
                .filter(|f| triage_failure(f).class != FailureClass::ExpectedFailStopOnEio)
                .min_by_key(|f| triage_failure(f).class)
        })
        .or_else(|| shrunk.first().map(|s| &s.failure))
        .or_else(|| failures.first())
}

/// Where a tool anchors before it evaluates: `lead` before the earliest input
/// it is going to deliver, and never past the horizon the finding was observed
/// at.
///
/// An input can stay pending beyond that horizon, and anchoring after it would
/// start every evaluation past the point it has to be judged at.
fn anchor_before(
    earliest_input: Option<Timestamp>,
    lead: Duration,
    horizon: Timestamp,
) -> Timestamp {
    earliest_input
        .map(|at| sub_duration(at, lead))
        .unwrap_or_else(|| Timestamp::from_nanos(0))
        .min(horizon)
}

/// Why a runtime-oracle check reached no conclusion, if it did not.
///
/// A workload that never concluded was never compared against a complete run,
/// and a requested quiet window that was never measured checked nothing. Either
/// way the answer is undecided, never passed.
fn oracle_check_indeterminate(
    clean_exit: bool,
    exit: Option<seedbox_machine::machine::ExitReason>,
    max_run: Duration,
    oracles: &GeneralOracleConfig,
    quiet_window: Option<&QuietWindowReport>,
) -> Option<String> {
    if !clean_exit {
        return Some(format!(
            "the workload did not reach a clean exit within {}s of simulated time after ready \
             (ended as {exit:?}); nothing was measured against a complete run",
            max_run.as_secs()
        ));
    }
    quiet_measurement_gap(oracles, quiet_window)
}

/// Write the arm's best failure as a reproducer and optionally confirm it from
/// a cold boot.
///
/// Both use the arm's own `judging` and the reproducer's own horizon, so the
/// saved file, the confirmation and every later `replay`/`shrink`/`bisect` ask
/// the identical question of the identical program.
fn conclude_arm(
    session: &mut Session,
    services: &[String],
    inputs: &ProjectInputs,
    judging: &Judging,
    failure: Option<&Failure>,
    save_reproducer: Option<&Path>,
    verify_cold: bool,
) -> Result<Option<ColdReplayResult>, String> {
    let Some(failure) = failure else {
        return Ok(None);
    };
    let repro =
        Reproducer::from_failure(inputs.seed, inputs.torn_writes, judging, services, failure)?;
    if let Some(path) = save_reproducer {
        repro.write_json(path)?;
    }
    if !verify_cold {
        return Ok(None);
    }
    // Verify the artifact, not the in-memory finding: the saved document is
    // decoded again and its program resolved against this project's services,
    // so a file no tool could read back cannot be reported as verified.
    let decoded = repro.round_trip()?;
    Ok(Some(verify_cold_replay(session, &decoded, services)?))
}

/// Run an informed plain baseline on a real prepared project.
pub fn run_project_plain(
    inputs: &ProjectInputs,
    config: &ScoutConfig,
    verify_cold: bool,
    save_reproducer: Option<&Path>,
) -> Result<(ScoutReport, Option<ColdReplayResult>, Duration), String> {
    let (mut session, _work, prepare_wall) = open_project(inputs)?;
    config.coverage.enable(&mut session)?;
    let services = session.service_names();
    let driver = session.boot().map_err(|e| format!("boot: {e}"))?;
    let run = Run::new(driver, Program::default()).map_err(|e| format!("run: {e}"))?;
    let mut restorer = SessionRestore(&mut session);
    let report = run_plain(run, &mut restorer, config).map_err(|e| format!("plain: {e}"))?;
    let target_failure = select_best_failure(&report.failures, &report.shrunk);
    let cold = conclude_arm(
        &mut session,
        &services,
        inputs,
        &config.judging(),
        target_failure,
        save_reproducer,
        verify_cold,
    )?;
    Ok((report, cold, prepare_wall))
}

/// Run Scout-and-Rewind (or adaptive Reallocation when `config.reallocate` is
/// `true`) on a real prepared project.
pub fn run_project_scout(
    inputs: &ProjectInputs,
    config: &ScoutConfig,
    verify_cold: bool,
    save_reproducer: Option<&Path>,
) -> Result<(ScoutReport, Option<ColdReplayResult>, Duration), String> {
    if config.checkpoint_interval.is_zero() {
        return Err("checkpoint_interval must be positive".into());
    }
    let (mut session, _work, prepare_wall) = open_project(inputs)?;
    config.coverage.enable(&mut session)?;
    let services = session.service_names();
    let driver = session.boot().map_err(|e| format!("boot: {e}"))?;
    let run = Run::new(driver, Program::default()).map_err(|e| format!("run: {e}"))?;
    let mut restorer = SessionRestore(&mut session);
    let report = run_scout(run, &mut restorer, config).map_err(|e| format!("scout: {e}"))?;
    let target_failure = select_best_failure(&report.failures, &report.shrunk);
    let cold = conclude_arm(
        &mut session,
        &services,
        inputs,
        &config.judging(),
        target_failure,
        save_reproducer,
        verify_cold,
    )?;
    Ok((report, cold, prepare_wall))
}

/// Run Depth-2+ Look-Back Tree Search (`chain`) on a real prepared project.
pub fn run_project_chain(
    inputs: &ProjectInputs,
    config: &ChainConfig,
    verify_cold: bool,
    save_reproducer: Option<&Path>,
) -> Result<(ChainReport, Option<ColdReplayResult>, Duration), String> {
    if config.checkpoint_interval.is_zero() {
        return Err("checkpoint_interval must be positive".into());
    }
    let (mut session, _work, prepare_wall) = open_project(inputs)?;
    config.coverage.enable(&mut session)?;
    let services = session.service_names();
    let driver = session.boot().map_err(|e| format!("boot: {e}"))?;
    let run = Run::new(driver, Program::default()).map_err(|e| format!("run: {e}"))?;
    let mut restorer = SessionRestore(&mut session);
    let report = run_chain(run, &mut restorer, config).map_err(|e| format!("chain: {e}"))?;
    let target_failure = select_best_failure(&report.failures, &report.shrunk);
    let cold = conclude_arm(
        &mut session,
        &services,
        inputs,
        &config.judging(),
        target_failure,
        save_reproducer,
        verify_cold,
    )?;
    Ok((report, cold, prepare_wall))
}

/// Run Guided Multiverse Tree Search on a real prepared project.
pub fn run_project_explore(
    inputs: &ProjectInputs,
    config: &ExploreConfig,
    verify_cold: bool,
    save_reproducer: Option<&Path>,
) -> Result<(ExploreReport, Option<ColdReplayResult>, Duration), String> {
    let (mut session, _work, prepare_wall) = open_project(inputs)?;
    config.coverage.enable(&mut session)?;
    let services = session.service_names();
    let driver = session.boot().map_err(|e| format!("boot: {e}"))?;
    let run = Run::new(driver, Program::default()).map_err(|e| format!("run: {e}"))?;
    let mut restorer = SessionRestore(&mut session);
    let report = explore(run, &mut restorer, config).map_err(|e| format!("explore: {e}"))?;
    let target_failure = select_best_failure(&report.failures, &report.shrunk);
    let cold = conclude_arm(
        &mut session,
        &services,
        inputs,
        &config.judging(),
        target_failure,
        save_reproducer,
        verify_cold,
    )?;
    Ok((report, cold, prepare_wall))
}

/// Output of `seedbox-search replay <repro.json>`.
#[derive(Debug)]
pub struct ReplayReport {
    pub prepare_wall: Duration,
    pub replay_wall: Duration,
    pub reproduced: bool,
    pub matched_kind: bool,
    /// What a required check could not measure here. Without it, a replay that
    /// found nothing has not shown the finding is gone.
    pub unmeasured: Option<String>,
    pub failure: Option<Failure>,
    pub dumped_logs: Vec<String>,
}

/// Deterministically cold-boot and replay a saved [`Reproducer`] JSON file.
pub fn replay_project_reproducer(
    base_inputs: &ProjectInputs,
    repro_path: &Path,
    dump_logs: Option<&str>,
    until_override_ms: Option<u64>,
) -> Result<ReplayReport, String> {
    let repro = Reproducer::read_json(repro_path)?;
    replay_decoded_project(base_inputs, &repro, dump_logs, until_override_ms)
}

/// Replay a reproducer that has already been decoded.
///
/// An operation that evaluates one finding decodes it once and works from that
/// value: reading the path again for each stage lets a file replaced
/// underneath it have the baseline confirm one finding while the candidate is
/// checked against another.
fn replay_decoded_project(
    base_inputs: &ProjectInputs,
    repro: &Reproducer,
    dump_logs: Option<&str>,
    until_override_ms: Option<u64>,
) -> Result<ReplayReport, String> {
    let mut inputs = base_inputs.clone();
    inputs.seed = repro.seed;
    inputs.torn_writes = repro.torn_writes;

    let (session, work, prepare_wall) = open_project(&inputs)?;
    let mut world = SessionWorld {
        session,
        _work: work,
    };
    let services = world.service_names();
    let mut report = replay_in_world(&mut world, repro, &services, until_override_ms, dump_logs)?;
    report.prepare_wall = prepare_wall;
    Ok(report)
}

fn collect_dumped_logs(
    trace: &seedbox_branch::Trace,
    services: &[String],
    filter: &str,
) -> Vec<String> {
    let want_all = filter.eq_ignore_ascii_case("all");
    let mut out = Vec::new();
    for record in trace.records() {
        let Entry::Line { text, .. } = &record.entry else {
            continue;
        };
        let label = match record.machine {
            Some(m) if m == MachineId::ORACLE => "oracle".to_owned(),
            Some(m) => services
                .get(m.index().saturating_sub(1))
                .cloned()
                .unwrap_or_else(|| format!("m{}", m.index())),
            None => "sys".to_owned(),
        };
        let m_num = record
            .machine
            .map(|m| format!("m{}", m.index()))
            .unwrap_or_default();
        if want_all
            || label.eq_ignore_ascii_case(filter)
            || (!m_num.is_empty() && m_num.eq_ignore_ascii_case(filter))
        {
            out.push(format!(
                "[{:.3}s {label}] {}",
                record.at.as_nanos() as f64 / 1e9,
                text.trim_end()
            ));
        }
    }
    out
}

/// Re-shrink a saved [`Reproducer`] JSON file offline using in-place rewind and
/// verify deterministic cold-boot replay.
pub fn shrink_project_reproducer(
    base_inputs: &ProjectInputs,
    repro_path: &Path,
    out_path: Option<&Path>,
    min_duration: Duration,
    max_evaluations: usize,
    verify_cold: bool,
) -> Result<(ShrinkReport, Option<ColdReplayResult>, Duration), String> {
    let repro = Reproducer::read_json(repro_path)?;
    let mut inputs = base_inputs.clone();
    inputs.seed = repro.seed;
    inputs.torn_writes = repro.torn_writes;

    let (mut session, _work, prepare_wall) = open_project(&inputs)?;
    let services = session.service_names();
    let program = repro.to_program(&services)?;
    let judging = repro.judging();
    let observation = repro.observation();

    // Boot to ready and save the shrink anchor before any faults fire. The
    // world's own `ready` mark is taken from that boot, and the anchor is only
    // kept when readiness precedes it: a mark taken after restoring would start
    // the measurement window at the anchor instead of at readiness.
    let earliest_input = repro.inputs.iter().map(|i| i.at_ns).min();
    let anchor_target = anchor_before(
        earliest_input.map(Timestamp::from_nanos),
        Duration::from_millis(1),
        observation.until,
    );
    let driver = session.boot().map_err(|e| format!("boot: {e}"))?;
    let mut run = Run::new(driver, Program::default()).map_err(|e| format!("run: {e}"))?;
    let (readiness, mark) = judging
        .anchor_ready_mark(&mut run, anchor_target)
        .map_err(|e| format!("advance to anchor: {e}"))?;
    // Shrinking restores one anchor hundreds of times; without a shared
    // boundary at or before it, each candidate would measure a different window.
    // Refuse rather than minimize against a moving target — and say which of the
    // two reasons it is, from the first fault's own timestamp.
    if judging.needs_ready_mark() && mark.is_none() {
        return Err(format!(
            "this world never reported every service ready ({readiness:?}), so the busy and \
             storm comparisons this finding was saved with have no measurement boundary; \
             replay it instead"
        ));
    }
    if earliest_input.is_some_and(|at| at < run.now().as_nanos()) {
        return Err(format!(
            "this reproducer's first fault is at {:.3}s, inside this project's startup (ready at \
             {:.3}s), so there is no shared measurement boundary to shrink against; replay it \
             instead",
            earliest_input.unwrap_or(0) as f64 / 1e9,
            run.now().as_nanos() as f64 / 1e9,
        ));
    }
    let judging = Judging {
        ready: mark,
        ..judging
    };
    let anchor = run.save().map_err(|e| format!("save anchor: {e}"))?;

    // Reproduce the original failure from `anchor` so shrink has a live Failure object.
    run.replace_pending(program.pending().to_vec())
        .map_err(|e| format!("set pending: {e}"))?;
    let evaluation = judging
        .observe(&mut run, observation)
        .map_err(|e| format!("initial replay: {e}"))?;
    if let Some(gap) = evaluation.coverage.gap() {
        return Err(format!(
            "this project cannot be measured the way the saved finding was: {gap}"
        ));
    }
    let original = evaluation
        .failure
        .ok_or_else(|| "saved reproducer did not fail on initial replay".to_owned())?;
    if !repro.matches(&original) {
        // Minimizing against whatever failed instead would hand back a program
        // for a different bug under the original's name.
        return Err(format!(
            "saved reproducer failed with {:?} (class {:?}) on initial replay, not the saved \
             finding {:?} (class {:?}); replay it first to see what this project does now",
            original.kind,
            crate::oracle_failure_tag(&original),
            repro.failure_kind,
            repro.triage.as_ref().and_then(|t| t.oracle_tag.as_deref()),
        ));
    }
    drop(run);

    let cfg = ShrinkConfig {
        observation,
        judging: judging.clone(),
        min_duration,
        max_evaluations,
        ..ShrinkConfig::default()
    };
    let mut restorer = SessionRestore(&mut session);
    let report =
        shrink(&anchor, &original, &mut restorer, &cfg).map_err(|e| format!("shrink: {e}"))?;

    let cold = conclude_arm(
        &mut session,
        &services,
        &inputs,
        &judging,
        Some(&report.failure),
        out_path,
        verify_cold,
    )?;

    Ok((report, cold, prepare_wall))
}

/// One data point in a [`SweepReport`].
#[derive(Clone, Debug)]
pub struct SweepPoint {
    pub value_ms: i64,
    pub decided: bool,
    pub failed: bool,
    /// Whether what failed here is the finding the reproducer was saved for.
    /// Any failure counts against a candidate, but only a matching one says the
    /// saved defect is still there.
    pub matched: bool,
    /// What this point could not measure, if a required check had no
    /// measurement available here.
    pub unmeasured: Option<String>,
    /// Why this point reached no verdict, if it did not.
    pub undecided_because: Option<String>,
    /// Where the evaluation stopped, which a completion allowance can push past
    /// the saved horizon.
    pub ran_to_ns: u64,
    /// How much of that allowance it used.
    pub allowance_used: Duration,
    pub class: Option<FailureClass>,
    pub oracle_tag: Option<String>,
    pub elapsed: Duration,
}

/// Result of sweeping one parameter across a pinned reproducer via in-place rewind.
#[derive(Debug)]
pub struct SweepReport {
    pub prepare_wall: Duration,
    pub anchor_wall: Duration,
    pub anchor_at_ns: u64,
    /// Whether the points shared one anchor, or each ran from boot because the
    /// world is not ready by then.
    pub shared_anchor: bool,
    pub param: SweepParam,
    pub points: Vec<SweepPoint>,
}

/// Sweep `param` across `[min_ms..=max_ms]` by `step_ms` on `fault_idx` of a
/// saved [`Reproducer`], rewinding in place from a single anchor checkpoint
/// just before the earliest swept fault time.
pub fn sweep_project_reproducer(
    base_inputs: &ProjectInputs,
    repro_path: &Path,
    param: SweepParam,
    fault_idx: usize,
    min_ms: i64,
    max_ms: i64,
    step_ms: i64,
) -> Result<SweepReport, String> {
    let values = sweep_grid(min_ms, max_ms, step_ms)?;
    sweep_project_values(base_inputs, repro_path, param, fault_idx, &values)
}

/// Evaluate a saved [`Reproducer`] at each of `values` for `param`, rewinding
/// in place from a single anchor just before the earliest swept fault time.
pub fn sweep_project_values(
    base_inputs: &ProjectInputs,
    repro_path: &Path,
    param: SweepParam,
    fault_idx: usize,
    values: &[i64],
) -> Result<SweepReport, String> {
    let repro = Reproducer::read_json(repro_path)?;
    // A plain sweep maps the saved experiment exactly: no completion allowance.
    sweep_decoded(
        base_inputs,
        &repro,
        param,
        fault_idx,
        values,
        Duration::ZERO,
    )
}

/// Sweep a reproducer that has already been decoded.
fn sweep_decoded(
    base_inputs: &ProjectInputs,
    repro: &Reproducer,
    param: SweepParam,
    fault_idx: usize,
    values: &[i64],
    allowance: Duration,
) -> Result<SweepReport, String> {
    let mut inputs = base_inputs.clone();
    inputs.seed = repro.seed;
    inputs.torn_writes = repro.torn_writes;
    let (session, work, prepare_wall) = open_project(&inputs)?;
    let mut world = SessionWorld {
        session,
        _work: work,
    };
    let services = world.service_names();
    let mut report = sweep_in_world(
        &mut world, repro, &services, param, fault_idx, values, allowance,
    )?;
    report.prepare_wall = prepare_wall;
    Ok(report)
}

/// Binary-search backward along a saved [`Reproducer`] to isolate the exact
/// simulated-time point of no return `[safe_at, broken_at]`.
pub fn bisect_project_reproducer(
    base_inputs: &ProjectInputs,
    repro_path: &Path,
    resolution: Duration,
    checkpoint_interval: Duration,
    max_steps: usize,
) -> Result<(BisectReport, Duration), String> {
    if checkpoint_interval.is_zero() {
        return Err("checkpoint_interval must be positive".into());
    }
    let repro = Reproducer::read_json(repro_path)?;
    let mut inputs = base_inputs.clone();
    inputs.seed = repro.seed;
    inputs.torn_writes = repro.torn_writes;

    let (mut session, _work, prepare_wall) = open_project(&inputs)?;
    let services = session.service_names();
    let program = repro.to_program(&services)?;
    let driver = session.boot().map_err(|e| format!("boot: {e}"))?;
    let run = Run::new(driver, program).map_err(|e| format!("run: {e}"))?;
    let cfg = BisectConfig {
        target: repro.observation(),
        checkpoint_interval,
        resolution,
        judging: repro.judging(),
        expect_kind: repro.failure_kind.clone(),
        expect_tag: repro.triage.as_ref().and_then(|t| t.oracle_tag.clone()),
        max_steps,
        ..BisectConfig::default()
    };
    let mut restorer = SessionRestore(&mut session);
    let report = bisect_point_of_no_return(run, &mut restorer, &services, &cfg)
        .map_err(|e| format!("bisect: {e}"))?;
    Ok((report, prepare_wall))
}

/// What `verify-fix` concluded about a candidate project.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FixVerdict {
    /// The saved finding was confirmed on the unchanged project and the
    /// candidate reached a decided verdict at every offset without failing.
    Fixed,
    /// The candidate still fails somewhere in the neighbourhood.
    NotFixed,
    /// Nothing was proven either way: the baseline did not reproduce the saved
    /// finding, or a candidate point never reached a verdict.
    Indeterminate,
}

/// Decide a verify-fix run.
///
/// One rule, in this order: a candidate that still fails anywhere in the
/// neighbourhood is not fixed, whether it failed with the saved finding or with
/// something else — that is positive evidence and it decides; without a
/// baseline that reproduced the saved finding, and could measure it, there is
/// nothing for the candidate to have fixed; a point that reached no verdict,
/// because it never concluded or because a check it needed could not be
/// measured there, has not passed. Only then is it fixed.
pub fn fix_verdict(baseline_reproduced: bool, hits: usize, all_decided: bool) -> FixVerdict {
    if hits > 0 {
        FixVerdict::NotFixed
    } else if !baseline_reproduced || !all_decided {
        FixVerdict::Indeterminate
    } else {
        FixVerdict::Fixed
    }
}

/// Outcome of verifying a candidate/patched project against a pinned
/// [`Reproducer`] and an offset neighborhood around it.
#[derive(Debug)]
pub struct VerifyFixReport {
    pub baseline_reproduced: bool,
    pub baseline_wall: Duration,
    /// Everything a required check could not measure, over the baseline replay
    /// and every candidate point. A candidate with any of these is never fixed.
    pub unmeasured: Vec<String>,
    pub candidate_sweep: SweepReport,
    pub candidate_hits: usize,
    /// Of those, the ones that failed with the saved finding rather than with
    /// something else.
    pub matching_hits: usize,
    /// Whether neighbouring offsets were swept at all. A reproducer with no
    /// fault inputs has nothing to shift, so only the unchanged program runs.
    pub offset_sweep_applies: bool,
    pub verdict: FixVerdict,
}

/// Verify whether `candidate_project` fixes a pinned [`Reproducer`] without
/// merely shifting its race window.
///
/// The unchanged program is always evaluated, then the neighbouring offsets
/// `[-offset_range_ms..=+offset_range_ms]`: a step that steps over zero would
/// otherwise never try the timing the finding was actually saved at.
pub fn verify_fix_reproducer(
    baseline_inputs: &ProjectInputs,
    candidate_project: &Path,
    repro_path: &Path,
    fault_idx: usize,
    offset_range_ms: i64,
    step_ms: i64,
    skip_baseline: bool,
) -> Result<VerifyFixReport, String> {
    let repro = Reproducer::read_json(repro_path)?;
    let baseline = if skip_baseline {
        // The caller took the baseline confirmation on themselves; the verdict
        // says so rather than claiming one was made.
        None
    } else {
        // The baseline has to reproduce *the saved finding*. Another failure on
        // the unchanged project is not what the candidate is being asked about,
        // and accepting it reports a fix nobody confirmed.
        Some(replay_decoded_project(baseline_inputs, &repro, None, None)?)
    };

    let mut cand_inputs = baseline_inputs.clone();
    cand_inputs.project = candidate_project.to_path_buf();
    let offset_sweep_applies = !repro.inputs.is_empty();
    let values = offset_grid(offset_range_ms, step_ms, offset_sweep_applies);
    let candidate_sweep = sweep_decoded(
        &cand_inputs,
        &repro,
        SweepParam::OffsetMs,
        fault_idx,
        &values,
        completion_allowance(&repro),
    )?;
    Ok(verify_fix_report(
        baseline.as_ref(),
        skip_baseline,
        candidate_sweep,
        offset_sweep_applies,
    ))
}

/// How long a candidate point or a healed cut may run past the saved horizon to
/// show that it concluded.
///
/// The judge's patience is what the search itself was willing to wait for a
/// verdict on this workload, so it is what a candidate gets to conclude in. No
/// new knob, and nothing the reproducer does not already carry.
pub fn completion_allowance(repro: &Reproducer) -> Duration {
    repro.judging().patience
}

/// Decide a verify-fix run from its baseline replay and its candidate points.
fn verify_fix_report(
    baseline: Option<&ReplayReport>,
    skip_baseline: bool,
    candidate_sweep: SweepReport,
    offset_sweep_applies: bool,
) -> VerifyFixReport {
    let baseline_reproduced = match baseline {
        Some(r) => r.reproduced && r.matched_kind && r.unmeasured.is_none(),
        None => skip_baseline,
    };
    let baseline_unmeasured = baseline.and_then(|r| r.unmeasured.clone());
    let baseline_wall = baseline.map(|r| r.replay_wall).unwrap_or(Duration::ZERO);
    let candidate_hits = candidate_sweep.points.iter().filter(|p| p.failed).count();
    let matching_hits = candidate_sweep.points.iter().filter(|p| p.matched).count();
    let all_decided = candidate_sweep.points.iter().all(|p| p.decided);
    let unmeasured: Vec<String> = baseline_unmeasured
        .into_iter()
        .chain(
            candidate_sweep
                .points
                .iter()
                .filter_map(|p| p.unmeasured.clone()),
        )
        .collect();
    VerifyFixReport {
        baseline_reproduced,
        baseline_wall,
        candidate_hits,
        matching_hits,
        offset_sweep_applies,
        verdict: fix_verdict(baseline_reproduced, candidate_hits, all_decided),
        unmeasured,
        candidate_sweep,
    }
}

/// Run a systematic structured crash-disk fork sweep across `(timestamp, target, mode)`,
/// optionally saving each unique failing world as a replayable [`Reproducer`] JSON.
pub fn crash_sweep_project(
    inputs: &ProjectInputs,
    config: &CrashSweepConfig,
    out_dir: Option<&Path>,
) -> Result<(CrashSweepReport, Vec<PathBuf>, Duration), String> {
    if config.checkpoint_interval.is_zero() {
        return Err("checkpoint_interval must be positive".into());
    }
    let (mut session, _work, prepare_wall) = open_project(inputs)?;
    let services = session.service_names();
    let driver = session.boot().map_err(|e| format!("boot: {e}"))?;
    let run = Run::new(driver, Program::default()).map_err(|e| format!("run: {e}"))?;
    let mut restorer = SessionRestore(&mut session);
    let report =
        crash_sweep(run, &mut restorer, config).map_err(|e| format!("crash-sweep: {e}"))?;

    let mut saved_paths = Vec::new();
    if let Some(dir) = out_dir {
        fs::create_dir_all(dir).map_err(|e| format!("create {}: {e}", dir.display()))?;
        let judging = config.judging();
        for (idx, hit) in report.unique_hits.iter().enumerate() {
            let repro = Reproducer::from_failure(
                inputs.seed,
                inputs.torn_writes,
                &judging,
                &services,
                &hit.failure,
            )?;
            let path = dir.join(format!("crash-sweep-{:02}.json", idx + 1));
            repro.write_json(&path)?;
            saved_paths.push(path);
        }
    }
    Ok((report, saved_paths, prepare_wall))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::general_oracles::ServiceQuietStats;
    use seedbox_machine::machine::ExitReason;

    /// A complete quiet measurement: the full window the default configuration
    /// asks for.
    fn quiet(services: Vec<ServiceQuietStats>) -> QuietWindowReport {
        let window = GeneralOracleConfig::all().quiet_window.as_nanos() as u64;
        QuietWindowReport {
            paused_at_ns: 1,
            measured_start_ns: 1,
            measured_end_ns: 1 + window,
            services,
            failure_detail: None,
        }
    }

    /// The same window, cut short by a workload that finished inside it.
    fn short_quiet(services: Vec<ServiceQuietStats>) -> QuietWindowReport {
        QuietWindowReport {
            measured_end_ns: 2,
            ..quiet(services)
        }
    }

    fn one_service() -> Vec<ServiceQuietStats> {
        vec![ServiceQuietStats {
            machine: "n1".into(),
            busy_ns: 0,
            busy_fraction: 0.0,
            saturations: 0,
            sent_packets: 0,
            packets_per_sec: 0.0,
            exited: false,
        }]
    }

    #[test]
    fn the_offset_grid_always_checks_the_saved_timing_first() {
        // A range that is not a multiple of the step used to step over zero
        // entirely: -100, -40, +20, +80 never tries the timing the finding was
        // saved at.
        assert_eq!(
            offset_grid(100, 60, true),
            vec![0, -100, -40, 20, 80],
            "zero comes first, then the neighbourhood"
        );
        assert_eq!(offset_grid(100, 50, true), vec![0, -100, -50, 50, 100]);
        // With nothing to shift there is one point: the program as saved.
        assert_eq!(offset_grid(100, 60, false), vec![0]);
        // A range inside one step is still the saved timing alone.
        assert_eq!(offset_grid(0, 60, true), vec![0]);
        // Extreme i64 bounds neither panic on abs() nor spin at i64::MAX.
        assert_eq!(
            offset_grid(i64::MAX, i64::MAX, true),
            vec![0, -i64::MAX, i64::MAX]
        );
        assert_eq!(
            offset_grid(i64::MIN, i64::MAX, true),
            vec![0, -i64::MAX, i64::MAX]
        );
    }

    #[test]
    fn sweep_grid_terminates_at_i64_max() {
        assert_eq!(
            sweep_grid(i64::MAX - 2, i64::MAX, 1).unwrap(),
            vec![i64::MAX - 2, i64::MAX - 1, i64::MAX]
        );
        assert_eq!(sweep_grid(i64::MAX, i64::MAX, 5).unwrap(), vec![i64::MAX]);
        assert!(sweep_grid(0, 10, 0).is_err());
        assert!(sweep_grid(10, 0, 1).is_err());
    }

    #[test]
    fn select_best_failure_prefers_genuine_bugs_over_expected_eio() {
        use crate::FailureKind;
        use seedbox_branch::Input;
        use seedbox_driver::{
            driver::{Action, InputKey, Target},
            pv::DeviceFault,
        };
        use seedbox_engine_protocol::control::{DiskEffect, DiskOp, DiskScope};

        let eio_program = Program::new(vec![Input::action(
            Timestamp::from_nanos(10),
            InputKey::new("eio").unwrap(),
            Action::DeviceFault {
                target: Target::Name("n1".into()),
                fault: DeviceFault::DiskError {
                    op: DiskOp::Write,
                    ppm: 1_000_000,
                    effect: DiskEffect::Eio,
                    scope: DiskScope::Data,
                },
            },
        )])
        .unwrap();
        let eio = Failure {
            at: Timestamp::from_nanos(20),
            kind: FailureKind::ServiceUnhealthy {
                machine: "n1".into(),
                reason: "fatal log: Input/output error".into(),
            },
            program: eio_program,
            detail: "eio fail-stop".into(),
            oracle_tail: Vec::new(),
            service_alerts: vec!["[0.020s m1] fatal: Input/output error".into()],
            oracle_class: None,
            observed: Observation::at(Timestamp::from_nanos(20)),
        };
        assert_eq!(
            triage_failure(&eio).class,
            FailureClass::ExpectedFailStopOnEio
        );

        let data_loss = Failure {
            at: Timestamp::from_nanos(30),
            kind: FailureKind::OracleFailed { code: 1 },
            program: Program::default(),
            detail: "lost write".into(),
            oracle_tail: vec!["RESULT fail LOST_WRITE key=k1".into()],
            service_alerts: Vec::new(),
            oracle_class: Some("LOST_WRITE".into()),
            observed: Observation::at(Timestamp::from_nanos(30)),
        };
        assert_eq!(
            triage_failure(&data_loss).class,
            FailureClass::ConsistencyOrDataLoss
        );

        // An earlier expected EIO fail-stop must not steal selection from a
        // later ConsistencyOrDataLoss finding.
        let both = [eio.clone(), data_loss.clone()];
        let picked = select_best_failure(&both, &[]).unwrap();
        assert_eq!(picked.detail, "lost write");

        // Minimized genuine failures beat raw failures, and rank by class.
        let shrunk = [ShrinkReport {
            original_inputs: 4,
            minimized_inputs: 2,
            evaluations: 5,
            failure: Failure {
                detail: "shrunk lost write".into(),
                ..data_loss
            },
            elapsed: Duration::ZERO,
            source_index: Some(1),
        }];
        let picked = select_best_failure(&both, &shrunk).unwrap();
        assert_eq!(picked.detail, "shrunk lost write");

        // When only expected EIO fail-stops were seen, still fall back to one.
        let eio_only = [eio];
        let picked = select_best_failure(&eio_only, &[]).unwrap();
        assert_eq!(picked.detail, "eio fail-stop");
        assert!(select_best_failure(&[], &[]).is_none());
    }

    #[test]
    fn an_anchor_never_starts_an_evaluation_past_its_horizon() {
        let ms = |n: u64| Timestamp::from_nanos(n * 1_000_000);
        let lead = Duration::from_millis(10);

        // Ordinarily the anchor sits `lead` before the earliest input.
        assert_eq!(anchor_before(Some(ms(2_000)), lead, ms(5_000)), ms(1_990));
        // An input can stay pending past the horizon the finding was observed
        // at; the anchor still stops there.
        assert_eq!(anchor_before(Some(ms(5_000)), lead, ms(2_000)), ms(2_000));
        // With no input to anchor before, evaluation starts from the boot.
        assert_eq!(
            anchor_before(None, lead, ms(2_000)),
            Timestamp::from_nanos(0)
        );
        // An input inside the lead window anchors at the boot, not before it.
        assert_eq!(
            anchor_before(Some(ms(5)), lead, ms(2_000)),
            Timestamp::from_nanos(0)
        );
    }

    #[test]
    fn a_fix_is_only_confirmed_by_decided_points_over_a_confirmed_baseline() {
        // Anything still failing is not fixed: that is positive evidence.
        assert_eq!(fix_verdict(true, 1, true), FixVerdict::NotFixed);
        assert_eq!(fix_verdict(false, 2, false), FixVerdict::NotFixed);
        // Without a confirmed baseline and no hit, nothing is established.
        assert_eq!(fix_verdict(false, 0, true), FixVerdict::Indeterminate);
        // A point that never reached a verdict has not passed.
        assert_eq!(fix_verdict(true, 0, false), FixVerdict::Indeterminate);
        // Nor has a candidate whose baseline never reproduced the finding.
        assert_eq!(fix_verdict(false, 0, true), FixVerdict::Indeterminate);
        assert_eq!(fix_verdict(true, 0, true), FixVerdict::Fixed);
    }

    #[test]
    fn an_oracle_check_that_measured_nothing_is_undecided_not_a_pass() {
        let quiet_checks = GeneralOracleConfig::all();
        let health_only = GeneralOracleConfig {
            check_service_health: true,
            ..GeneralOracleConfig::default()
        };
        let run = Duration::from_secs(45);
        let clean = Some(ExitReason::ProgramExit { code: 0 });

        // A complete workload with the quiet window it asked for is decided.
        assert_eq!(
            oracle_check_indeterminate(
                true,
                clean,
                run,
                &quiet_checks,
                Some(&quiet(one_service()))
            ),
            None
        );
        // So is one that asked for no quiet window at all.
        assert_eq!(
            oracle_check_indeterminate(true, clean, run, &health_only, None),
            None
        );

        // A workload that never concluded, or exited incomplete, was never
        // measured against a complete run.
        assert!(oracle_check_indeterminate(false, None, run, &health_only, None).is_some());
        assert!(oracle_check_indeterminate(
            false,
            Some(ExitReason::ProgramExit { code: 3 }),
            run,
            &health_only,
            None
        )
        .is_some());

        // A requested quiet window that never happened, was cut short by a
        // workload finishing inside it, measured no service, or had no service
        // left running, checked nothing.
        assert!(oracle_check_indeterminate(true, clean, run, &quiet_checks, None).is_some());
        assert!(oracle_check_indeterminate(
            true,
            clean,
            run,
            &quiet_checks,
            Some(&quiet(Vec::new()))
        )
        .is_some());
        assert!(oracle_check_indeterminate(
            true,
            clean,
            run,
            &quiet_checks,
            Some(&short_quiet(one_service()))
        )
        .is_some());
        let exited = vec![ServiceQuietStats {
            exited: true,
            ..one_service().remove(0)
        }];
        assert!(
            oracle_check_indeterminate(true, clean, run, &quiet_checks, Some(&quiet(exited)))
                .is_some()
        );
    }
}
