//! Automated multi-lane campaign runner (`seedbox-search hunt`):
//!
//! 1. **Preflight**: verifies clean 0-fault control exits 0, measures workload
//!    duration to auto-size `horizon` and `probe_window` when unset, and
//!    optionally verifies a `--damaged-project` control fails.
//! 2. **Parallel Multi-Lane Execution (`--lanes N`)**: prepares OCI layers once
//!    via [`PreparedProject`] and fans out `(arm, seed)` tasks across `N` OS
//!    threads, each with its own parked PV workers and isolated temp workspace.
//! 3. **Deduplication, Auto-Triage & Cold-Boot Verification**: buckets all
//!    discovered failures by normalized [`FailureTriage::signature`], separates
//!    expected EIO fail-stop from genuine bugs, verifies one shrunk
//!    representative per distinct bucket from cold boot, and writes replayable
//!    `bucket-*.json` reproducers plus `report.json`.
use crate::{
    add_duration,
    chain::{run_chain, ChainConfig},
    coverage::{CoverageConfig, CoverageTracker},
    explore::{explore, ExploreConfig},
    faults::FaultKind,
    general_oracles::{
        advance_capturing_quiet_branch, probe_quiet_window, quiet_measurement_gap, CleanBaseline,
        GeneralOracleConfig, QuietWindowReport, ReadyMark,
    },
    repro::{Judging, Reproducer},
    runner::{verify_cold_replay, PreparedProject, ProjectInputs, SessionRestore},
    scout::{run_plain, run_scout, ScoutConfig},
    shrink::ShrinkReport,
    signals::Detector,
    triage_failure, wait_ready, Failure, FailureClass, FailureTriage, Observation, Readiness,
};
use seedbox_branch::{Program, Run};
use seedbox_driver::driver::WorldFootprint;
use seedbox_machine::machine::{ExitReason, Timestamp};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs,
    path::PathBuf,
    sync::Mutex,
    time::{Duration, Instant},
};

/// Search arm available in a [`HuntConfig`] portfolio.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum HuntArm {
    Plain,
    Scout,
    Reallocate,
    Chain,
    Explore,
    ExplorePcBandit,
}

impl HuntArm {
    pub fn parse_list(spec: &str) -> Result<Vec<Self>, String> {
        let trimmed = spec.trim();
        if trimmed.eq_ignore_ascii_case("portfolio") || trimmed.eq_ignore_ascii_case("all") {
            return Ok(vec![
                Self::Reallocate,
                Self::Chain,
                Self::Explore,
                Self::Plain,
            ]);
        }
        let mut out = Vec::new();
        for tok in trimmed.split(',') {
            let arm = match tok.trim().to_ascii_lowercase().as_str() {
                "" => continue,
                "plain" => Self::Plain,
                "scout" => Self::Scout,
                "reallocate" | "realloc" => Self::Reallocate,
                "chain" | "depth2" | "lookback-tree" => Self::Chain,
                "explore" | "explore-random" | "tree" => Self::Explore,
                "explore-pc-bandit" | "pc-bandit" => Self::ExplorePcBandit,
                other => return Err(format!("unknown hunt arm `{other}`")),
            };
            out.push(arm);
        }
        if out.is_empty() {
            return Err("hunt arms list cannot be empty".into());
        }
        Ok(out)
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Plain => "plain",
            Self::Scout => "scout",
            Self::Reallocate => "reallocate",
            Self::Chain => "chain",
            Self::Explore => "explore",
            Self::ExplorePcBandit => "explore-pc-bandit",
        }
    }
}

/// Configuration for an automated multi-lane campaign.
#[derive(Clone, Debug)]
pub struct HuntConfig {
    pub arms: Vec<HuntArm>,
    pub seeds: Vec<u64>,
    pub lanes: usize,
    pub faults: Vec<FaultKind>,
    pub keywords: Option<Vec<String>>,
    pub ready_timeout: Duration,
    /// Optional explicit scout/fault horizon; if `None`, auto-sized from preflight.
    pub horizon: Option<Duration>,
    /// Optional explicit post-fault probe window; if `None`, auto-sized from preflight.
    pub probe_window: Option<Duration>,
    pub checkpoint_interval: Duration,
    pub lead_time: Duration,
    pub fault_duration: Duration,
    pub probes_per_task: usize,
    pub finish_break: Option<String>,
    pub judge_settle: Duration,
    pub judge_patience: Duration,
    pub skip_preflight: bool,
    pub damaged_project: Option<PathBuf>,
    pub verify_cold: bool,
    pub out_dir: Option<PathBuf>,
    pub general_oracles: GeneralOracleConfig,
    /// With `dump`, each task writes its coverage to `out_dir`.
    pub coverage: CoverageConfig,
    /// Maximum faults injected per step in `explore`-family arms.
    pub max_faults_per_step: usize,
    /// Stop each task on its first [hit](crate::first_hit).
    pub stop_on_first_failure: bool,
    /// Automatically minimize discovered failures within each task.
    pub auto_shrink: bool,
}

impl HuntConfig {
    /// How every lane, the preflight controls and the bucket verification reach
    /// a verdict. `baseline` comes from the clean preflight control, so a
    /// campaign that skips preflight has no baseline-backed oracle.
    pub fn judging(&self, baseline: Option<CleanBaseline>) -> Judging {
        Judging {
            finish_break: self.finish_break.clone(),
            settle: self.judge_settle,
            patience: self.judge_patience,
            oracles: self.general_oracles.clone(),
            baseline,
            ready: None,
            ready_timeout: self.ready_timeout,
        }
    }
}

/// Measured clean (and optional damaged) preflight check.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PreflightSummary {
    pub clean_passed: bool,
    pub ready_at_ns: u64,
    pub finished_at_ns: u64,
    pub clean_wall_ms: f64,
    pub auto_horizon_ms: u64,
    pub auto_probe_window_ms: u64,
    pub damaged_caught: Option<bool>,
    pub baseline: CleanBaseline,
    pub quiet_window: Option<QuietWindowReport>,
}

/// Per-(arm, seed) execution metrics inside a [`HuntReport`].
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TaskSummary {
    pub arm: HuntArm,
    pub seed: u64,
    pub attempts: usize,
    pub decided: usize,
    /// Attempts that failed. One attempt can produce more than one finding —
    /// a baseline walk that sees a sick service and then a failing oracle is
    /// two findings from one evaluated world — so this is not `findings`.
    pub failed_attempts: usize,
    /// Distinct findings this task reported, after deduplicating what the
    /// baseline walk re-detects.
    pub findings: usize,
    pub unique_features: usize,
    pub wall_ms: f64,
    /// Host time from the start of the arm to its first hit, before shrinking.
    /// `None` when nothing it found counts as a [hit](crate::first_hit).
    pub first_hit_wall_ms: Option<f64>,
    /// Which attempt that was; zero is the run before any fault.
    pub first_hit_step: Option<usize>,
    pub error: Option<String>,
}

/// Deduplicated failure bucket across all arms and lanes.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct FailureBucket {
    pub bucket_id: usize,
    pub class: FailureClass,
    pub signature: String,
    pub oracle_tag: Option<String>,
    pub alert_template: Option<String>,
    pub count: usize,
    pub found_by: Vec<String>,
    pub representative_arm: HuntArm,
    pub representative_seed: u64,
    pub shrunk_inputs: Option<usize>,
    pub cold_reproduced: Option<bool>,
    pub reproducer_path: Option<String>,
    pub detail: String,
}

/// Complete structured campaign report.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct HuntReport {
    pub prepare_wall_ms: f64,
    pub total_wall_ms: f64,
    pub lanes: usize,
    pub preflight: Option<PreflightSummary>,
    pub tasks: Vec<TaskSummary>,
    pub buckets: Vec<FailureBucket>,
}

struct FoundItem {
    arm: HuntArm,
    seed: u64,
    triage: FailureTriage,
    failure: Failure,
    shrunk_inputs: Option<usize>,
    /// How the arm that found this failure reached its verdict. The saved
    /// reproducer carries this, not the campaign defaults, so a lane sized
    /// differently from the campaign still writes a file that replays.
    judging: Judging,
}

/// Group discovered failures into deduplicated buckets by triage signature,
/// each bucket's best representative first.
///
/// Lanes finish in host scheduling order, so the items arrive in an order the
/// campaign cannot reproduce. Ordering them by `(arm, seed, failure time)`
/// first, and breaking the representative tie on the same keys, means the same
/// command emits the same `bucket-NN.json` for the same representative every
/// time. A shrunk representative with the fewest inputs still wins.
fn bucket_failures(found: Vec<FoundItem>) -> Vec<(String, Vec<FoundItem>)> {
    let mut bucket_map: BTreeMap<String, Vec<FoundItem>> = BTreeMap::new();
    for item in found {
        bucket_map
            .entry(item.triage.signature.clone())
            .or_default()
            .push(item);
    }
    bucket_map
        .into_iter()
        .map(|(sig, mut items)| {
            items.sort_by(|a, b| {
                let key = |i: &FoundItem| {
                    (
                        i.shrunk_inputs.is_none(),
                        i.shrunk_inputs.unwrap_or(usize::MAX),
                        i.arm.as_str(),
                        i.seed,
                        i.failure.at.as_nanos(),
                    )
                };
                key(a).cmp(&key(b))
            });
            (sig, items)
        })
        .collect()
}

/// Polling stride for readiness waits, so a control and a replay of the same
/// world take their `ready` mark at the same simulated point.
pub const READY_STRIDE: Duration = Duration::from_millis(50);

/// What one preflight control run showed.
#[derive(Debug)]
pub struct ControlOutcome {
    /// How the wait for this control's services ended.
    pub readiness: Readiness,
    pub ready_at: Timestamp,
    /// The world's counters at `ready_at`, which is both the baseline's
    /// measurement start and this run's own measurement boundary.
    pub ready_footprint: WorldFootprint,
    pub finished_at: Timestamp,
    pub exit: Option<ExitReason>,
    pub failure: Option<Failure>,
    /// What a required check could not measure on this control.
    pub unmeasured: Option<String>,
}

/// Evaluate one preflight control run the way an attempt is evaluated: wait for
/// its own readiness, take its own `ready` mark, run its window with `advance`,
/// invoke the finish-break judge whenever one is configured, and detect.
///
/// Both controls go through this. The damaged control stopped invoking the
/// judge when it moved to the shared observation path, so a workload whose
/// oracle only reports its verdict at the breakpoint was reported as one the
/// campaign is blind to; one helper is how that cannot happen to one control
/// and not the other.
pub fn evaluate_control<M>(
    run: &mut Run<M>,
    judging: &Judging,
    ready_timeout: Duration,
    max_run: Duration,
    mut advance: impl FnMut(&mut Run<M>, Timestamp, Timestamp) -> Result<(), String>,
) -> Result<ControlOutcome, String>
where
    M: seedbox_machine::machine::Machine + Send + 'static,
    M::Context: 'static,
    M::Error: Send + std::fmt::Display + 'static,
{
    let readiness =
        wait_ready(run, ready_timeout).map_err(|e| format!("control wait_ready: {e}"))?;
    let ready_at = run.now();
    let ready_footprint = run
        .barrier(|b| b.world_footprint())
        .map_err(|e| format!("control ready footprint: {e}"))?;
    let until = add_duration(ready_at, max_run);
    advance(run, ready_at, until)?;

    let judging = Judging {
        ready: (readiness == Readiness::Ready)
            .then(|| ReadyMark::from_footprint(&ready_footprint, ready_at)),
        ..judging.clone()
    };
    let observation = Observation {
        until,
        // A control is judged at the breakpoint whenever one is configured, for
        // the same reason an attempt is: that is where its oracle's verdict is.
        judged: judging.finish_break.is_some(),
    };
    let evaluation = judging
        .observe(run, observation)
        .map_err(|e| format!("control: {e}"))?;
    Ok(ControlOutcome {
        readiness,
        ready_at,
        ready_footprint,
        finished_at: run.now(),
        exit: run.finished(),
        unmeasured: evaluation.coverage.gap(),
        failure: evaluation.failure,
    })
}

/// Simulated time a preflight control runs after `ready` before the campaign
/// gives up waiting for the workload to conclude.
const CONTROL_MAX_RUN: Duration = Duration::from_secs(45);

fn run_preflight(
    prepared: &PreparedProject,
    base_inputs: &ProjectInputs,
    config: &HuntConfig,
) -> Result<PreflightSummary, String> {
    let started = Instant::now();
    let (mut session, _lane_dir) = prepared.open_session(base_inputs.seed)?;
    let driver = session.boot().map_err(|e| format!("preflight boot: {e}"))?;
    let mut run =
        Run::new(driver, Program::default()).map_err(|e| format!("preflight run: {e}"))?;
    // If a quiet-window probe is requested, capture a rolling late-workload
    // checkpoint during the clean control run so we can fork it and pause the
    // oracle without perturbing the clean run.
    let mut quiet_branch = None;
    // The clean control is judged with the campaign's own oracles, minus the
    // baseline it is itself measuring.
    let clean = evaluate_control(
        &mut run,
        &config.judging(None),
        config.ready_timeout,
        CONTROL_MAX_RUN,
        |run, ready_at, until| {
            quiet_branch = if config.general_oracles.needs_quiet_probe() {
                advance_capturing_quiet_branch(run, ready_at, until, None)?
            } else {
                let _ = run
                    .advance(until)
                    .map_err(|e| format!("preflight advance: {e}"))?;
                None
            };
            Ok(())
        },
    )?;
    let ready_at = clean.ready_at;
    let finished_at = clean.finished_at;
    let active_ns = finished_at.as_nanos().saturating_sub(ready_at.as_nanos());
    let fp = run
        .barrier(|b| b.world_footprint())
        .map_err(|e| format!("preflight footprint: {e}"))?;
    let baseline = CleanBaseline::measure(&clean.ready_footprint, ready_at, &fp, finished_at);
    let failure = clean.failure;
    let exit = clean.exit;
    let clean_passed =
        failure.is_none() && matches!(exit, Some(ExitReason::ProgramExit { code: 0 }));
    drop(run);

    if let Some(f) = failure {
        return Err(format!(
            "preflight clean control FAILED ({:?}): {} | tail={:?}",
            f.kind, f.detail, f.oracle_tail
        ));
    }
    if config.general_oracles.needs_baseline() && clean.readiness != Readiness::Ready {
        // The busy and storm checks measure from the point every service
        // reported ready. Without that point there is no window to compare, so
        // the campaign would run with checks that can never fire.
        return Err(format!(
            "preflight clean control never reported every service ready ({:?}), which is where \
             the busy and storm checks measure from",
            clean.readiness
        ));
    }
    if !clean_passed {
        // A control that never concluded has not shown the workload works, and
        // its duration is what sizes the campaign's windows. Calibrating from
        // an undecided control sizes every lane from a workload nobody saw
        // finish.
        return Err(format!(
            "preflight clean control did not reach a clean exit within {}s of simulated time \
             after ready (ended as {exit:?}); give the workload a shorter run or set \
             --finish-break so its oracle reaches a verdict",
            CONTROL_MAX_RUN.as_secs()
        ));
    }

    // Run quiet-window quiescence check on the forked mid-workload checkpoint.
    let quiet_window = if let Some(branch) = quiet_branch {
        let mut restorer = SessionRestore(&mut session);
        let mut qrun = branch
            .restore(&mut restorer)
            .map_err(|e| format!("preflight quiet restore: {e}"))?;
        let (qreport, qfail) = probe_quiet_window(&mut qrun, &config.general_oracles)?;
        drop(qrun);
        if let Some(f) = qfail {
            return Err(format!(
                "preflight quiet-window oracle FAILED ({:?}): {}",
                f.kind, f.detail
            ));
        }
        Some(qreport)
    } else {
        None
    };
    if let Some(gap) = quiet_measurement_gap(&config.general_oracles, quiet_window.as_ref()) {
        // The campaign asked for a quiet check and the control could not
        // measure one, so the baseline it would compare against was never
        // established. Calibrating anyway hands every lane a check that cannot
        // fire.
        return Err(format!("preflight quiet-window check incomplete: {gap}"));
    }

    // Derive sensible horizon & probe_window from observed clean workload runtime.
    let active_ms = (active_ns / 1_000_000).clamp(1500, 15_000);
    let auto_horizon_ms = ((active_ms * 85) / 100).clamp(1500, 12_000);
    let auto_probe_window_ms = active_ms.saturating_add(18_000).clamp(15_000, 45_000);

    let damaged_caught = if let Some(dmg_path) = &config.damaged_project {
        let mut dmg_inputs = base_inputs.clone();
        dmg_inputs.project = dmg_path.clone();
        let dmg_prep = PreparedProject::prepare(&dmg_inputs)?;
        let (dmg_session, _dmg_dir) = dmg_prep.open_session(base_inputs.seed)?;
        let d_drv = dmg_session
            .boot()
            .map_err(|e| format!("damaged control boot: {e}"))?;
        let mut d_run =
            Run::new(d_drv, Program::default()).map_err(|e| format!("damaged control run: {e}"))?;
        // Judged exactly as a real attempt is: its own readiness and `ready`
        // mark, its own window, the finish-break judge where one is configured,
        // and the clean control's measurements to compare against.
        let damaged = evaluate_control(
            &mut d_run,
            &config.judging(Some(baseline.clone())),
            config.ready_timeout,
            CONTROL_MAX_RUN,
            |run, _ready_at, until| {
                let _ = run
                    .advance(until)
                    .map_err(|e| format!("damaged control advance: {e}"))?;
                Ok(())
            },
        )?;
        let caught = damaged.failure.is_some();
        drop(d_run);
        if !caught {
            // A control nothing could be measured on has not shown the oracle
            // is blind — it has shown the check could not run here.
            return Err(match damaged.unmeasured {
                Some(gap) => format!(
                    "preflight damaged control DID NOT FAIL, and a check it needed could not be \
                     measured: {gap}"
                ),
                None => "preflight damaged control DID NOT FAIL — oracle may be blind".to_owned(),
            });
        }
        Some(true)
    } else {
        None
    };

    Ok(PreflightSummary {
        clean_passed,
        ready_at_ns: ready_at.as_nanos(),
        finished_at_ns: finished_at.as_nanos(),
        clean_wall_ms: started.elapsed().as_secs_f64() * 1e3,
        auto_horizon_ms,
        auto_probe_window_ms,
        damaged_caught,
        baseline,
        quiet_window,
    })
}

/// Validate coverage settings against the selected arms before preparation.
pub fn validate_hunt_coverage(arms: &[HuntArm], coverage: &CoverageConfig) -> Result<(), String> {
    if !coverage.machines.is_empty()
        && !arms
            .iter()
            .any(|&arm| task_coverage(coverage, arm).records())
    {
        coverage.check()?;
    }
    for &arm in arms {
        task_coverage(coverage, arm).check()?;
    }
    Ok(())
}

/// Run an automated multi-lane campaign with preflight, deduplication,
/// auto-triage, cold-boot verification, and structured report output.
pub fn run_hunt(base_inputs: &ProjectInputs, config: &HuntConfig) -> Result<HuntReport, String> {
    let total_start = Instant::now();
    if config.checkpoint_interval.is_zero() {
        return Err("checkpoint_interval must be positive".into());
    }
    validate_hunt_coverage(&config.arms, &config.coverage)?;
    let prepared = PreparedProject::prepare(base_inputs)?;
    let prepare_wall_ms = prepared.prepare_wall.as_secs_f64() * 1e3;
    // Every task would fail the same way, so refuse the campaign instead.
    let (mut session, _dir) = prepared.open_session(base_inputs.seed)?;
    for &arm in &config.arms {
        task_coverage(&config.coverage, arm).enable(&mut session)?;
    }
    drop(session);

    let preflight = if config.skip_preflight {
        None
    } else {
        Some(run_preflight(&prepared, base_inputs, config)?)
    };

    let horizon = config.horizon.unwrap_or_else(|| {
        preflight
            .as_ref()
            .map(|p| Duration::from_millis(p.auto_horizon_ms))
            .unwrap_or_else(|| Duration::from_secs(5))
    });
    let probe_window = config.probe_window.unwrap_or_else(|| {
        preflight
            .as_ref()
            .map(|p| Duration::from_millis(p.auto_probe_window_ms))
            .unwrap_or_else(|| Duration::from_secs(25))
    });

    let mut detector = Detector::default();
    if let Some(kws) = &config.keywords {
        detector.keywords = kws.clone();
    }

    // Build work queue of (arm, seed) tasks.
    let mut queue: Vec<(HuntArm, u64)> = Vec::new();
    for &seed in &config.seeds {
        for &arm in &config.arms {
            queue.push((arm, seed));
        }
    }

    let lanes = config.lanes.max(1).min(queue.len().max(1));
    let work_queue = Mutex::new(std::collections::VecDeque::from(queue));
    let tasks_out: Mutex<Vec<TaskSummary>> = Mutex::new(Vec::new());
    let found_out: Mutex<Vec<FoundItem>> = Mutex::new(Vec::new());

    std::thread::scope(|scope| {
        for _ in 0..lanes {
            scope.spawn(|| loop {
                let next = {
                    let mut q = work_queue.lock().unwrap();
                    q.pop_front()
                };
                let Some((arm, seed)) = next else { break };
                let task_start = Instant::now();
                let res = run_single_task(
                    &prepared,
                    arm,
                    seed,
                    horizon,
                    probe_window,
                    &detector,
                    config,
                    preflight.as_ref().map(|p| &p.baseline),
                );
                match res {
                    Ok((summary, items)) => {
                        tasks_out.lock().unwrap().push(summary);
                        found_out.lock().unwrap().extend(items);
                    }
                    Err(err) => {
                        tasks_out.lock().unwrap().push(TaskSummary {
                            arm,
                            seed,
                            attempts: 0,
                            decided: 0,
                            failed_attempts: 0,
                            findings: 0,
                            unique_features: 0,
                            wall_ms: task_start.elapsed().as_secs_f64() * 1e3,
                            first_hit_wall_ms: None,
                            first_hit_step: None,
                            error: Some(err),
                        });
                    }
                }
            });
        }
    });

    let mut tasks = tasks_out.into_inner().unwrap();
    tasks.sort_by_key(|t| (t.seed, t.arm.as_str()));
    let found = found_out.into_inner().unwrap();

    let mut buckets = Vec::new();
    if let Some(dir) = &config.out_dir {
        fs::create_dir_all(dir).map_err(|e| format!("create out dir: {e}"))?;
    }

    for (idx, (sig, items)) in bucket_failures(found).into_iter().enumerate() {
        let bucket_id = idx + 1;
        let count = items.len();
        let mut found_by: Vec<String> = items
            .iter()
            .map(|i| format!("{}:s{}", i.arm.as_str(), i.seed))
            .collect();
        found_by.sort();
        found_by.dedup();
        let rep = &items[0];

        let mut repro_path_str = None;
        let mut cold_reproduced = None;

        // Open a session with rep.seed to resolve service names & optionally cold-verify.
        let (mut session, _lane_dir) = prepared.open_session(rep.seed)?;
        let services = session.service_names();

        // Build the reproducer first: the cold verification then runs to the
        // horizon the saved file names, so `hunt`'s verdict and a later
        // `replay` of the same file deliver the same inputs.
        let repro = Reproducer::from_failure(
            rep.seed,
            base_inputs.torn_writes,
            &rep.judging,
            &services,
            &rep.failure,
        )?;
        if let Some(dir) = &config.out_dir {
            let p = dir.join(format!("bucket-{bucket_id:02}.json"));
            repro.write_json(&p)?;
            repro_path_str = Some(p.display().to_string());
        }

        if config.verify_cold {
            // Verify the saved document, decoded again, rather than the
            // in-memory finding: a bucket is only verified if the file written
            // for it resolves and reproduces.
            let decoded = repro.round_trip()?;
            let cold = verify_cold_replay(&mut session, &decoded, &services)?;
            cold_reproduced = Some(cold.reproduced && cold.matched_kind);
        }

        buckets.push(FailureBucket {
            bucket_id,
            class: rep.triage.class,
            signature: sig,
            oracle_tag: rep.triage.oracle_tag.clone(),
            alert_template: rep.triage.alert_template.clone(),
            count,
            found_by,
            representative_arm: rep.arm,
            representative_seed: rep.seed,
            shrunk_inputs: rep.shrunk_inputs,
            cold_reproduced,
            reproducer_path: repro_path_str,
            detail: rep.failure.detail.clone(),
        });
    }

    // Sort buckets so highest-priority bugs (ConsistencyOrDataLoss, PropertyViolation,
    // ZeroEioCrashOrUnavailable) appear before ExpectedFailStopOnEio.
    buckets.sort_by_key(|b| (b.class, std::cmp::Reverse(b.count)));

    let report = HuntReport {
        prepare_wall_ms,
        total_wall_ms: total_start.elapsed().as_secs_f64() * 1e3,
        lanes,
        preflight,
        tasks,
        buckets,
    };

    if let Some(dir) = &config.out_dir {
        let report_path = dir.join("report.json");
        let json = serde_json::to_string_pretty(&report)
            .map_err(|e| format!("serialize hunt report: {e}"))?;
        fs::write(&report_path, json)
            .map_err(|e| format!("write {}: {e}", report_path.display()))?;
    }

    Ok(report)
}

/// Per-lane sizing shared by every arm's configuration.
#[derive(Clone, Copy)]
struct LaneSizing {
    seed: u64,
    horizon: Duration,
    probe_window: Duration,
}

/// Build the scout-family configuration for one lane.
///
/// Every arm's configuration is a pure function of the campaign plus this
/// sizing, and its `judging()` is the campaign's judging: a lane that judged
/// differently from the file it writes is a lane whose findings cannot be
/// replayed.
fn scout_arm_config(
    config: &HuntConfig,
    arm: HuntArm,
    lane: LaneSizing,
    detector: &Detector,
    baseline: Option<&CleanBaseline>,
) -> ScoutConfig {
    ScoutConfig {
        seed: lane.seed,
        ready_timeout: config.ready_timeout,
        horizon: lane.horizon,
        checkpoint_interval: config.checkpoint_interval,
        lead_time: config.lead_time,
        fault_duration: config.fault_duration,
        probe_window: lane.probe_window,
        max_probes: config.probes_per_task,
        faults: config.faults.clone(),
        detector: detector.clone(),
        stop_on_first_failure: config.stop_on_first_failure,
        auto_shrink: config.auto_shrink,
        reallocate: arm == HuntArm::Reallocate,
        finish_break: config.finish_break.clone(),
        judge_settle: config.judge_settle,
        judge_patience: config.judge_patience,
        general_oracles: config.general_oracles.clone(),
        baseline: baseline.cloned(),
        coverage: task_coverage(&config.coverage, arm),
    }
}

/// Build the depth-2 chain configuration for one lane.
fn chain_arm_config(
    config: &HuntConfig,
    lane: LaneSizing,
    detector: &Detector,
    baseline: Option<&CleanBaseline>,
) -> ChainConfig {
    let stage1 = (config.probes_per_task / 3).clamp(3, 8);
    ChainConfig {
        seed: lane.seed,
        ready_timeout: config.ready_timeout,
        horizon: lane.horizon,
        checkpoint_interval: config.checkpoint_interval,
        lead_time: config.lead_time,
        fault_duration: config.fault_duration,
        recovery_window: Duration::from_secs(3).min(lane.horizon),
        probe_window: lane.probe_window,
        stage1_candidates: stage1,
        max_stage1_roots: 4,
        stage2_probes: config.probes_per_task.saturating_sub(stage1).max(4),
        faults: config.faults.clone(),
        detector: detector.clone(),
        stop_on_first_failure: config.stop_on_first_failure,
        auto_shrink: config.auto_shrink,
        finish_break: config.finish_break.clone(),
        judge_settle: config.judge_settle,
        judge_patience: config.judge_patience,
        general_oracles: config.general_oracles.clone(),
        baseline: baseline.cloned(),
        coverage: task_coverage(&config.coverage, HuntArm::Chain),
    }
}

/// Scope coverage recording per arm so non-PC arms do not pay ARM64
/// PC-coverage SMCCC overhead when run alongside `explore-pc-bandit`.
fn task_coverage(coverage: &CoverageConfig, arm: HuntArm) -> CoverageConfig {
    let mut cov = coverage.clone();
    if arm == HuntArm::ExplorePcBandit {
        cov.bandit = true;
    }
    if !cov.records() {
        cov.machines.clear();
    }
    cov
}

/// Build the multiverse-explore configuration for one lane.
///
/// The probe window is explore's no-breakpoint advancement window, which is a
/// different thing from the patience the finish-break judge waits with: the
/// latter is the campaign's, because it is what a saved finding is re-judged
/// with.
fn explore_arm_config(
    config: &HuntConfig,
    arm: HuntArm,
    lane: LaneSizing,
    baseline: Option<&CleanBaseline>,
) -> ExploreConfig {
    let step_ms = ((lane.horizon.as_millis() as u64) / 4).clamp(600, 2000);
    ExploreConfig {
        seed: lane.seed,
        ready_timeout: config.ready_timeout,
        budget: config.probes_per_task,
        max_depth: 5,
        max_frontier: 8,
        step_window: Duration::from_millis(step_ms),
        fault_duration_min: config.fault_duration / 3,
        fault_duration_max: config.fault_duration.saturating_mul(2),
        max_faults_per_step: config.max_faults_per_step,
        faults: config.faults.clone(),
        stop_on_first_failure: config.stop_on_first_failure,
        auto_shrink: config.auto_shrink,
        finish_break: config.finish_break.clone(),
        judge_every: 2,
        judge_settle: config.judge_settle,
        judge_patience: config.judge_patience,
        no_break_window: lane.probe_window,
        general_oracles: config.general_oracles.clone(),
        baseline: baseline.cloned(),
        coverage: task_coverage(&config.coverage, arm),
    }
}

/// Turn one arm's failures and shrink results into campaign findings, each
/// carrying the judging the arm found it under.
fn found_items(
    arm: HuntArm,
    seed: u64,
    judging: &Judging,
    failures: Vec<Failure>,
    shrunk: &[ShrinkReport],
) -> Vec<FoundItem> {
    failures
        .into_iter()
        .enumerate()
        .map(|(idx, f)| {
            // A shrink result belongs to the failure it minimized. Substituting
            // the first one for the first failure dropped a distinct finding
            // whenever they were not the same failure, and kept the original of
            // the one it did minimize as a second hit.
            let minimized = shrunk.iter().find(|s| s.source_index == Some(idx));
            let (failure, shrunk_inputs) = match minimized {
                Some(s) => (s.failure.clone(), Some(s.minimized_inputs)),
                None => (f, None),
            };
            FoundItem {
                arm,
                seed,
                triage: triage_failure(&failure),
                failure,
                shrunk_inputs,
                judging: judging.clone(),
            }
        })
        .collect()
}

fn write_task_coverage(
    config: &HuntConfig,
    arm: HuntArm,
    seed: u64,
    coverage: &CoverageTracker,
) -> Result<(), String> {
    match &config.out_dir {
        Some(dir) if config.coverage.dump => {
            coverage.write_json(&dir.join(format!("cov-{}-s{seed}.json", arm.as_str())))
        }
        _ => Ok(()),
    }
}

#[allow(clippy::too_many_arguments)]
fn run_single_task(
    prepared: &PreparedProject,
    arm: HuntArm,
    seed: u64,
    horizon: Duration,
    probe_window: Duration,
    detector: &Detector,
    config: &HuntConfig,
    baseline: Option<&CleanBaseline>,
) -> Result<(TaskSummary, Vec<FoundItem>), String> {
    let started = Instant::now();
    let (mut session, _lane_dir) = prepared.open_session(seed)?;
    task_coverage(&config.coverage, arm).enable(&mut session)?;
    let driver = session.boot().map_err(|e| format!("boot: {e}"))?;
    let run = Run::new(driver, Program::default()).map_err(|e| format!("run: {e}"))?;
    let mut restorer = SessionRestore(&mut session);
    let lane = LaneSizing {
        seed,
        horizon,
        probe_window,
    };

    let (attempts, decided, failed_attempts, found, unique_features, coverage, first_hit) =
        match arm {
            HuntArm::Plain | HuntArm::Scout | HuntArm::Reallocate => {
                let cfg = scout_arm_config(config, arm, lane, detector, baseline);
                let report = if arm == HuntArm::Plain {
                    run_plain(run, &mut restorer, &cfg).map_err(|e| format!("plain: {e}"))?
                } else {
                    run_scout(run, &mut restorer, &cfg).map_err(|e| format!("scout: {e}"))?
                };
                (
                    report.probes.len(),
                    report.decided_probes,
                    report.probes.iter().filter(|p| p.failed).count(),
                    found_items(arm, seed, &cfg.judging(), report.failures, &report.shrunk),
                    report.unique_features,
                    report.coverage,
                    report.first_hit,
                )
            }
            HuntArm::Chain => {
                let cfg = chain_arm_config(config, lane, detector, baseline);
                let report =
                    run_chain(run, &mut restorer, &cfg).map_err(|e| format!("chain: {e}"))?;
                (
                    report.probes.len(),
                    report.decided_probes,
                    report.probes.iter().filter(|p| p.failed).count(),
                    found_items(arm, seed, &cfg.judging(), report.failures, &report.shrunk),
                    report.unique_features,
                    report.coverage,
                    report.first_hit,
                )
            }
            HuntArm::Explore | HuntArm::ExplorePcBandit => {
                let cfg = explore_arm_config(config, arm, lane, baseline);
                let report =
                    explore(run, &mut restorer, &cfg).map_err(|e| format!("explore: {e}"))?;
                (
                    report.steps_run,
                    report.decided_branches,
                    report.failed_steps,
                    found_items(arm, seed, &cfg.judging(), report.failures, &report.shrunk),
                    report.unique_features,
                    report.coverage,
                    report.first_hit,
                )
            }
        };

    // The findings stand even if this cannot be written.
    let error = write_task_coverage(config, arm, seed, &coverage).err();
    Ok((
        TaskSummary {
            arm,
            seed,
            attempts,
            decided,
            failed_attempts,
            findings: found.len(),
            unique_features,
            wall_ms: started.elapsed().as_secs_f64() * 1e3,
            first_hit_wall_ms: first_hit.map(|hit| hit.wall.as_secs_f64() * 1e3),
            first_hit_step: first_hit.map(|hit| hit.step),
            error,
        },
        found,
    ))
}

/// Format a crisp human-readable summary of a [`HuntReport`].
pub fn format_hunt_summary(report: &HuntReport) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "hunt complete: lanes={} prepare={:.1}ms total_wall={:.1}ms tasks={} unique_buckets={}\n",
        report.lanes,
        report.prepare_wall_ms,
        report.total_wall_ms,
        report.tasks.len(),
        report.buckets.len()
    ));
    if let Some(pf) = &report.preflight {
        out.push_str(&format!(
            "  preflight: clean_pass={} ready={:.3}s finish={:.3}s wall={:.1}ms auto_horizon={}ms auto_probe_window={}ms damaged_caught={:?}\n",
            pf.clean_passed,
            pf.ready_at_ns as f64 / 1e9,
            pf.finished_at_ns as f64 / 1e9,
            pf.clean_wall_ms,
            pf.auto_horizon_ms,
            pf.auto_probe_window_ms,
            pf.damaged_caught
        ));
    }
    out.push_str("  per-task summary:\n");
    for t in &report.tasks {
        let rate = if t.wall_ms > 0.0 {
            (t.findings as f64) * 3_600_000.0 / t.wall_ms
        } else {
            0.0
        };
        if let Some(err) = &t.error {
            out.push_str(&format!(
                "    arm={:<10} seed={} ERROR: {err}\n",
                t.arm.as_str(),
                t.seed
            ));
        } else {
            out.push_str(&format!(
                "    arm={:<10} seed={} attempts={:<3} decided={:<3} failed={:<3} findings={:<2} features={:<4} wall={:.1}ms findings/lane-hr={:.1}\n",
                t.arm.as_str(),
                t.seed,
                t.attempts,
                t.decided,
                t.failed_attempts,
                t.findings,
                t.unique_features,
                t.wall_ms,
                rate
            ));
        }
    }
    if !report.buckets.is_empty() {
        out.push_str("  deduplicated failure buckets:\n");
        for b in &report.buckets {
            out.push_str(&format!(
                "    bucket #{:02} [{:?}] count={} found_by={:?} shrunk_inputs={:?} cold_verified={:?}\n",
                b.bucket_id, b.class, b.count, b.found_by, b.shrunk_inputs, b.cold_reproduced
            ));
            out.push_str(&format!("      sig: {}\n", b.signature));
            if let Some(p) = &b.reproducer_path {
                out.push_str(&format!("      repro: {p}\n"));
            }
        }
    }
    out
}

/// Parse a comma-separated list of seeds (or `1..=3` / `1..4` range).
pub fn parse_seeds(spec: &str) -> Result<Vec<u64>, String> {
    let trimmed = spec.trim();
    if let Some((a, b)) = trimmed.split_once("..=") {
        let lo: u64 = a
            .trim()
            .parse()
            .map_err(|_| format!("invalid seed `{a}`"))?;
        let hi: u64 = b
            .trim()
            .parse()
            .map_err(|_| format!("invalid seed `{b}`"))?;
        if hi < lo {
            return Err("seed range upper bound < lower bound".into());
        }
        return Ok((lo..=hi).collect());
    }
    if let Some((a, b)) = trimmed.split_once("..") {
        let lo: u64 = a
            .trim()
            .parse()
            .map_err(|_| format!("invalid seed `{a}`"))?;
        let hi: u64 = b
            .trim()
            .parse()
            .map_err(|_| format!("invalid seed `{b}`"))?;
        if hi <= lo {
            return Err("seed range upper bound <= lower bound".into());
        }
        return Ok((lo..hi).collect());
    }
    let mut out = Vec::new();
    for tok in trimmed.split(',') {
        let s = tok.trim();
        if s.is_empty() {
            continue;
        }
        out.push(s.parse().map_err(|_| format!("invalid seed `{s}`"))?);
    }
    if out.is_empty() {
        return Err("seed list cannot be empty".into());
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{FailureKind, FailureTriage};
    use seedbox_machine::machine::Timestamp;

    fn found(arm: HuntArm, seed: u64, at_ns: u64, sig: &str, shrunk: Option<usize>) -> FoundItem {
        FoundItem {
            arm,
            seed,
            triage: FailureTriage {
                class: FailureClass::ZeroEioCrashOrUnavailable,
                oracle_tag: None,
                alert_template: None,
                injected_eio: false,
                signature: sig.to_owned(),
            },
            failure: Failure {
                at: Timestamp::from_nanos(at_ns),
                kind: FailureKind::OracleFailed { code: 1 },
                program: Program::default(),
                detail: format!("{} s{seed}", arm.as_str()),
                oracle_tail: Vec::new(),
                service_alerts: Vec::new(),
                oracle_class: None,
                observed: crate::Observation::at(Timestamp::from_nanos(at_ns)),
            },
            shrunk_inputs: shrunk,
            judging: Judging::default(),
        }
    }

    fn representatives(items: Vec<FoundItem>) -> Vec<(String, String)> {
        bucket_failures(items)
            .into_iter()
            .map(|(sig, items)| (sig, items[0].failure.detail.clone()))
            .collect()
    }

    #[test]
    fn bucket_representatives_do_not_depend_on_lane_completion_order() {
        let items = || {
            vec![
                found(HuntArm::Scout, 2, 500, "sig-a", Some(2)),
                found(HuntArm::Chain, 7, 100, "sig-b", None),
                found(HuntArm::Plain, 1, 900, "sig-a", Some(2)),
                found(HuntArm::Explore, 3, 400, "sig-a", Some(4)),
                found(HuntArm::Chain, 1, 100, "sig-b", Some(6)),
            ]
        };
        let forward = representatives(items());
        let mut reversed: Vec<FoundItem> = items();
        reversed.reverse();
        assert_eq!(forward, representatives(reversed));
        assert_eq!(
            forward,
            vec![
                // Fewest shrunk inputs wins; the (arm, seed) order breaks the tie
                // between the two 2-input hits.
                ("sig-a".to_owned(), "plain s1".to_owned()),
                // A shrunk hit beats an unshrunk one from another lane.
                ("sig-b".to_owned(), "chain s1".to_owned()),
            ]
        );
    }

    #[test]
    fn a_shrink_result_replaces_only_the_failure_it_minimized() {
        let failures = vec![
            found(HuntArm::Scout, 1, 10, "sig-a", None).failure,
            found(HuntArm::Scout, 1, 20, "sig-b", None).failure,
        ];
        let mut minimized = found(HuntArm::Scout, 1, 20, "sig-b", None).failure;
        minimized.detail = "minimized".into();
        let shrunk = vec![ShrinkReport {
            original_inputs: 6,
            minimized_inputs: 2,
            evaluations: 4,
            failure: minimized,
            elapsed: Duration::ZERO,
            source_index: Some(1),
        }];

        let items = found_items(HuntArm::Scout, 1, &Judging::default(), failures, &shrunk);
        assert_eq!(items[0].shrunk_inputs, None);
        assert_eq!(items[0].failure.detail, "scout s1");
        assert_eq!(items[1].shrunk_inputs, Some(2));
        assert_eq!(items[1].failure.detail, "minimized");
    }

    #[test]
    fn bucket_counts_every_hit_and_keeps_signatures_apart() {
        let buckets = bucket_failures(vec![
            found(HuntArm::Scout, 1, 10, "sig-a", None),
            found(HuntArm::Scout, 2, 20, "sig-a", None),
            found(HuntArm::Scout, 3, 30, "sig-b", None),
        ]);
        assert_eq!(buckets.len(), 2);
        assert_eq!(buckets[0].1.len(), 2);
        assert_eq!(buckets[1].1.len(), 1);
    }

    fn campaign() -> HuntConfig {
        HuntConfig {
            arms: vec![HuntArm::Scout, HuntArm::Chain, HuntArm::Explore],
            seeds: vec![1],
            lanes: 1,
            faults: Vec::new(),
            keywords: None,
            ready_timeout: Duration::from_secs(15),
            horizon: None,
            probe_window: None,
            checkpoint_interval: Duration::from_millis(500),
            lead_time: Duration::from_millis(30),
            fault_duration: Duration::from_millis(600),
            probes_per_task: 16,
            finish_break: Some("done".into()),
            judge_settle: Duration::from_millis(200),
            judge_patience: Duration::from_secs(5),
            skip_preflight: false,
            damaged_project: None,
            verify_cold: true,
            out_dir: None,
            general_oracles: GeneralOracleConfig::default(),
            coverage: CoverageConfig::default(),
            max_faults_per_step: 2,
            stop_on_first_failure: false,
            auto_shrink: true,
        }
    }

    #[test]
    fn every_arm_judges_a_lane_the_way_its_reproducer_will_be_judged() {
        let mut config = campaign();
        config.max_faults_per_step = 1;
        config.stop_on_first_failure = true;
        config.auto_shrink = false;
        let lane = LaneSizing {
            seed: 3,
            horizon: Duration::from_secs(8),
            probe_window: Duration::from_secs(20),
        };
        let detector = Detector::default();
        let expected = config.judging(None);

        let scout = scout_arm_config(&config, HuntArm::Scout, lane, &detector, None);
        assert_eq!(scout.judging(), expected);
        assert!(scout.stop_on_first_failure);
        assert!(!scout.auto_shrink);

        let chain = chain_arm_config(&config, lane, &detector, None);
        assert_eq!(chain.judging(), expected);
        assert!(chain.stop_on_first_failure);
        assert!(!chain.auto_shrink);

        // Explore's long advancement window is not the judge's patience: a
        // reproducer saved with a five-second patience has to have been found
        // with one.
        let explore = explore_arm_config(&config, HuntArm::Explore, lane, None);
        assert_eq!(explore.judging(), expected);
        assert_eq!(explore.judge_patience, config.judge_patience);
        assert_eq!(explore.no_break_window, lane.probe_window);
        assert_eq!(explore.max_faults_per_step, 1);
        assert!(explore.stop_on_first_failure);
        assert!(!explore.auto_shrink);
        assert!(!explore.coverage.records());

        let pc_bandit = explore_arm_config(&config, HuntArm::ExplorePcBandit, lane, None);
        assert_eq!(pc_bandit.judging(), expected);
        assert!(pc_bandit.coverage.bandit);
        assert!(pc_bandit.coverage.records());
    }

    #[test]
    fn task_coverage_scopes_pc_overhead_to_pc_arms_only() {
        let base = CoverageConfig {
            machines: vec!["n1".into()],
            ..CoverageConfig::default()
        };
        let explore_cov = task_coverage(&base, HuntArm::Explore);
        assert!(!explore_cov.bandit);
        assert!(!explore_cov.records());
        assert!(explore_cov.machines.is_empty());

        let bandit_cov = task_coverage(&base, HuntArm::ExplorePcBandit);
        assert!(bandit_cov.bandit);
        assert!(bandit_cov.records());
        assert_eq!(bandit_cov.machines, vec!["n1"]);

        // `--cov-machines` without any coverage-recording arm is rejected.
        assert!(validate_hunt_coverage(&[HuntArm::Explore], &base).is_err());
        // With `ExplorePcBandit` included, validation passes on ARM64 and
        // fails with the ARM64 requirement elsewhere.
        let mixed = validate_hunt_coverage(&[HuntArm::Explore, HuntArm::ExplorePcBandit], &base);
        assert_eq!(mixed.is_ok(), cfg!(target_arch = "aarch64"));
    }

    #[test]
    fn seed_lists_and_ranges_parse_or_report_why_not() {
        assert_eq!(parse_seeds("1,2,3").unwrap(), vec![1, 2, 3]);
        assert_eq!(parse_seeds(" 4 , 5 ").unwrap(), vec![4, 5]);
        assert_eq!(parse_seeds("1..=3").unwrap(), vec![1, 2, 3]);
        assert_eq!(parse_seeds("1..4").unwrap(), vec![1, 2, 3]);
        assert_eq!(parse_seeds("7").unwrap(), vec![7]);
        assert!(parse_seeds("").is_err());
        assert!(parse_seeds(",,").is_err());
        assert!(parse_seeds("3..=1").is_err());
        assert!(parse_seeds("3..3").is_err());
        assert!(parse_seeds("a,2").is_err());
    }

    #[test]
    fn arm_lists_parse_aliases_and_reject_unknown_names() {
        assert_eq!(
            HuntArm::parse_list("portfolio").unwrap(),
            vec![
                HuntArm::Reallocate,
                HuntArm::Chain,
                HuntArm::Explore,
                HuntArm::Plain
            ]
        );
        assert_eq!(
            HuntArm::parse_list("all").unwrap(),
            HuntArm::parse_list("portfolio").unwrap()
        );
        assert_eq!(
            HuntArm::parse_list(
                "realloc,depth2,tree,scout,explore-random,explore-pc-bandit,pc-bandit"
            )
            .unwrap(),
            vec![
                HuntArm::Reallocate,
                HuntArm::Chain,
                HuntArm::Explore,
                HuntArm::Scout,
                HuntArm::Explore,
                HuntArm::ExplorePcBandit,
                HuntArm::ExplorePcBandit,
            ]
        );
        // A report names an arm the way `--arms` does.
        for arm in [HuntArm::Explore, HuntArm::ExplorePcBandit] {
            assert_eq!(serde_json::to_value(arm).unwrap(), arm.as_str());
            assert_eq!(HuntArm::parse_list(arm.as_str()).unwrap(), vec![arm]);
        }
        assert!(HuntArm::parse_list("").is_err());
        let err = HuntArm::parse_list("plain,wander").unwrap_err();
        assert!(err.contains("wander"), "{err}");
    }

    #[test]
    fn evaluate_control_reports_unmeasured_when_services_never_report_ready() {
        use crate::general_oracles::MachineCounters;
        use seedbox_driver::{
            driver::Driver,
            pv::{Output, Response},
            test_support::{definition, floor},
        };
        use seedbox_machine::machine::{Machine, RunContext, StopReason};

        #[derive(Clone)]
        struct ControlNode {
            exit_at_ns: Option<u64>,
            exited: bool,
        }
        impl Machine for ControlNode {
            type Context = ();
            type Error = std::io::Error;
            type Snapshot = Self;
            fn run(
                &mut self,
                context: &mut RunContext<'_, ()>,
                upto: Timestamp,
            ) -> Result<StopReason, Self::Error> {
                let now = context.clock.now();
                if let Some(exit_at) = self.exit_at_ns {
                    if !self.exited && upto.as_nanos() >= exit_at {
                        self.exited = true;
                        let at = Timestamp::from_nanos(exit_at.max(now));
                        context
                            .outbox
                            .emit(Output {
                                at,
                                payload: Response::ApplicationOutcome { code: 0 },
                            })
                            .unwrap();
                        return Ok(StopReason::Exited {
                            reached: at,
                            reason: ExitReason::ProgramExit { code: 0 },
                        });
                    }
                    if !self.exited {
                        return Ok(StopReason::Blocked {
                            reached: upto,
                            deadline: Some(Timestamp::from_nanos(exit_at)),
                        });
                    }
                }
                Ok(StopReason::Blocked {
                    reached: upto,
                    deadline: None,
                })
            }
            fn snapshot(&mut self) -> Result<Self, Self::Error> {
                Ok(self.clone())
            }
        }

        let baseline = CleanBaseline {
            ready_at_ns: 10_000_000,
            duration_ns: 1_000_000_000,
            total_service_sent: 10,
            per_machine_names: vec!["oracle".into(), "n1".into()],
            at_ready: MachineCounters {
                sent: vec![0, 0],
                busy_ns: vec![0, 0],
                saturations: vec![0, 0],
            },
            at_finish: MachineCounters {
                sent: vec![0, 10],
                busy_ns: vec![0, 10_000_000],
                saturations: vec![0, 1],
            },
        };
        let judging = Judging {
            oracles: GeneralOracleConfig::all(),
            baseline: Some(baseline),
            ready: None,
            ready_timeout: Duration::from_millis(50),
            ..Judging::default()
        };

        for (oracle_exit_ns, expected_readiness) in [
            (None, Readiness::TimedOut),
            (Some(20_000_000), Readiness::Finished),
        ] {
            let mut nodes = vec![
                ControlNode {
                    exit_at_ns: oracle_exit_ns,
                    exited: false,
                },
                ControlNode {
                    exit_at_ns: None,
                    exited: false,
                },
            ]
            .into_iter();
            let step = Duration::from_millis(1);
            let driver = Driver::new_seeded(
                Timestamp::from_nanos(0),
                step,
                1,
                || Ok(()),
                definition("oracle"),
                vec![definition("n1")],
                vec![],
                floor(step),
                move |_| Ok(nodes.next().unwrap()),
            )
            .unwrap();
            let mut run = Run::new(driver, Program::default()).unwrap();
            let outcome = evaluate_control(
                &mut run,
                &judging,
                Duration::from_millis(50),
                Duration::from_millis(50),
                |run, _ready_at, until| {
                    let _ = run.advance(until).map_err(|e| e.to_string())?;
                    Ok(())
                },
            )
            .expect("control evaluates");
            assert_eq!(outcome.readiness, expected_readiness);
            assert!(outcome.failure.is_none(), "{outcome:?}");
            let gap = outcome
                .unmeasured
                .as_deref()
                .expect("baseline-backed control without readiness must report unmeasured");
            assert!(gap.contains("ready"), "{gap}");
        }
    }
}
