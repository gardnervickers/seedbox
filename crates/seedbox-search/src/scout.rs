//! Scout-and-Rewind, Reallocation, and Informed-Plain exploration.
//!
//! 1. Boot the world once and advance a clean baseline ("scout") up to
//!    `horizon`, taking sparse checkpoints every `checkpoint_interval`.
//! 2. Scan the scout's [`Trace`](seedbox_branch::Trace) with a [`Detector`]
//!    for interesting transitions (breakpoints, log milestones, crashes).
//! 3. Shuffle the table of `(event, fault)` cells by the seed. For each cell in
//!    turn, up to `max_probes`, rewind from the nearest
//!    preceding [`Branch`] to `at - lead_time` (rewinding the parked worker
//!    in place), inject targeted fault(s), advance `probe_window`, and check
//!    for failures (optionally calling [`Run::judge`] and auto-shrinking).
//! 4. When `reallocate` is enabled, spend the first third of the probe budget
//!    walking that table, then let a bandit favour cells that produced hits or
//!    novel features while narrowing the look-back offset.
use crate::{
    add_duration,
    bandit::Cells,
    coverage::{CoverageConfig, CoverageTracker},
    faults::FaultKind,
    first_hit::FirstHit,
    general_oracles::{CleanBaseline, GeneralOracleConfig},
    repro::Judging,
    search::{finished_cleanly, ProbeRecord, Scene, Search, Shrink, World},
    shrink::ShrinkReport,
    signals::{extract_features, Detector, InterestingEvent},
    Failure, Rng,
};
use seedbox_branch::{Error as BranchError, Restore, Run};
use seedbox_machine::machine::Timestamp;
use std::{
    collections::BTreeSet,
    time::{Duration, Instant},
};

#[derive(Clone, Debug)]
pub struct ScoutConfig {
    pub seed: u64,
    pub ready_timeout: Duration,
    pub horizon: Duration,
    pub checkpoint_interval: Duration,
    pub lead_time: Duration,
    pub fault_duration: Duration,
    pub probe_window: Duration,
    pub max_probes: usize,
    pub faults: Vec<FaultKind>,
    pub detector: Detector,
    pub stop_on_first_failure: bool,
    /// Automatically minimize the first discovered failure using in-place rewind.
    pub auto_shrink: bool,
    /// Use two-phase adaptive reallocation (explore shuffled `(event, fault)`
    /// cells for half the budget, then focus on hitting/novel cells with
    /// narrowed look-back offsets).
    pub reallocate: bool,
    /// Optional host breakpoint name for [`Run::judge`] (e.g. `Some("finish")`).
    pub finish_break: Option<String>,
    pub judge_settle: Duration,
    pub judge_patience: Duration,
    pub general_oracles: GeneralOracleConfig,
    pub baseline: Option<CleanBaseline>,
    pub coverage: CoverageConfig,
}

impl Default for ScoutConfig {
    fn default() -> Self {
        Self {
            seed: 1,
            ready_timeout: Duration::from_secs(10),
            horizon: Duration::from_secs(10),
            checkpoint_interval: Duration::from_secs(2),
            lead_time: Duration::from_millis(50),
            fault_duration: Duration::from_millis(500),
            probe_window: Duration::from_secs(3),
            max_probes: 16,
            faults: FaultKind::standard(),
            detector: Detector::default(),
            stop_on_first_failure: true,
            auto_shrink: true,
            reallocate: false,
            finish_break: None,
            judge_settle: Duration::from_millis(200),
            judge_patience: Duration::from_secs(5),
            general_oracles: GeneralOracleConfig::default(),
            baseline: None,
            coverage: CoverageConfig::default(),
        }
    }
}

impl ScoutConfig {
    /// How this arm reaches a verdict, so shrinking and any saved reproducer
    /// re-judge a finding exactly the way the probe that found it did.
    pub fn judging(&self) -> Judging {
        Judging {
            finish_break: self.finish_break.clone(),
            settle: self.judge_settle,
            patience: self.judge_patience,
            oracles: self.general_oracles.clone(),
            baseline: self.baseline.clone(),
            // Filled in from the run's own `ready`, which only the run knows.
            ready: None,
            ready_timeout: self.ready_timeout,
        }
    }
}

#[derive(Debug)]
pub struct ScoutReport {
    pub ready_at: Timestamp,
    pub scout_end: Timestamp,
    pub checkpoints_taken: usize,
    pub events_detected: usize,
    pub decided_probes: usize,
    pub unique_features: usize,
    pub coverage: CoverageTracker,
    pub probes: Vec<ProbeRecord>,
    pub failures: Vec<Failure>,
    pub shrunk: Vec<ShrinkReport>,
    pub scout_wall: Duration,
    pub probes_wall: Duration,
    pub first_hit: Option<FirstHit>,
}

impl ScoutReport {
    fn new(search: Search, scout_end: Timestamp, scout_wall: Duration) -> Self {
        Self {
            ready_at: search.ready_at,
            scout_end,
            checkpoints_taken: 0,
            events_detected: 0,
            decided_probes: search.decided,
            unique_features: search.novelty.unique_features(),
            first_hit: search.first_hit(),
            coverage: search.coverage,
            probes: search.probes,
            failures: search.failures,
            shrunk: search.shrunk,
            scout_wall,
            probes_wall: search.started.elapsed().saturating_sub(scout_wall),
        }
    }
}

/// Run an informed plain baseline starting from a single post-boot checkpoint:
/// each attempt places one fault uniformly inside `[ready_at, ready_at + horizon]`,
/// runs for `probe_window` (or until oracle finish), and checks/judges.
pub fn run_plain<M: World>(
    mut run: Run<M>,
    world: &mut impl Restore<M>,
    config: &ScoutConfig,
) -> Result<ScoutReport, BranchError<M::Error>> {
    let (mut search, booted) = Search::boot(
        &mut run,
        config.judging(),
        &config.coverage,
        config.stop_on_first_failure,
        Shrink::first(config.auto_shrink),
    )?;
    let ready_at = search.ready_at;
    let root_view = run.barrier(|b| b.view())?;
    let _ = search
        .novelty
        .observe(&extract_features(run.trace(), 0, Some(&root_view)));
    search.novelty.prime_pcs(booted.pcs);
    if search.boot_failed(&mut run)? {
        let scout_wall = search.started.elapsed();
        return Ok(ScoutReport::new(search, run.now(), scout_wall));
    }

    let root = run.save()?;
    let trace_base = root.trace().len();
    search.baseline(false, finished_cleanly(&run));
    drop(run);
    let scout_wall = search.started.elapsed();

    let mut rng = Rng::new(config.seed);
    // The latest moment a fault is placed at, as an offset from `ready_at`.
    let mut last_offset_ns = u64::try_from(config.horizon.as_nanos()).unwrap_or(u64::MAX);
    let mut probe_id = 0;
    while probe_id < config.max_probes && !config.faults.is_empty() {
        let started = Instant::now();
        let offset = Duration::from_nanos(rng.range_u64(0, last_offset_ns));
        let fault_at = add_duration(ready_at, offset);
        // Run to the fault before choosing it, so the machines and connections
        // it is made from are the ones there when it lands.
        let mut branch_run = root.restore(world)?;
        let _ = branch_run.advance(fault_at)?;
        if branch_run.finished().is_some() {
            // The workload ends before the horizon, and a fault placed after
            // its end is never injected. This run had no fault in it, so it is
            // the rest of the clean walk: record how that came out, and place
            // every later fault before this end.
            let failure = search.judging.detect(&mut branch_run)?.0;
            let decided = failure.is_some() || finished_cleanly(&branch_run);
            let baseline = &mut search.probes[0];
            search.decided += usize::from(decided && !baseline.decided);
            baseline.decided |= decided;
            baseline.failed |= failure.is_some();
            let ran = search.coverage.observe(branch_run.take_coverage()?);
            search.novelty.prime_pcs(ran.pcs);
            let ran_for = branch_run.now().as_nanos() - ready_at.as_nanos();
            drop(branch_run);
            if let Some(failure) = failure {
                search.baseline_failure(failure);
            }
            if ran_for == 0 || search.done() {
                break;
            }
            last_offset_ns = ran_for - 1;
            continue;
        }
        let id = format!("p{probe_id}");
        probe_id += 1;
        let scene = Scene::of(&mut branch_run)?;
        let fault = scene.any(&mut rng).and_then(|target| {
            let duration = config.fault_duration;
            let (_, span) =
                scene.any_fault(&config.faults, target, fault_at, duration, &id, &mut rng)?;
            Some((target, span))
        });
        let Some((target, span)) = fault else {
            continue;
        };
        let fault_label = span.label.clone();
        branch_run.extend_pending(span.into_inputs())?;
        let _ = branch_run.advance(add_duration(fault_at, config.probe_window))?;
        let judged = search.judge(&mut branch_run, trace_base, BTreeSet::new())?;
        drop(branch_run);

        let probe = ProbeRecord {
            depth: 1,
            event: InterestingEvent {
                at: fault_at,
                machine: Some(target),
                reason: "plain".into(),
            },
            rewind_to: fault_at,
            fault_label,
            decided: judged.decided,
            failed: judged.failure.is_some(),
            brand_new_features: judged.score.brand_new,
            elapsed: started.elapsed(),
        };
        search.record(probe, judged.failure, &root, world);
        if search.done() {
            break;
        }
    }

    Ok(ScoutReport {
        checkpoints_taken: 1,
        ..ScoutReport::new(search, add_duration(ready_at, config.horizon), scout_wall)
    })
}

/// Run Scout-and-Rewind (or adaptive Reallocation when `config.reallocate` is
/// `true`) starting from a freshly constructed `run` (at time 0).
///
/// The caller passes `world` to restore/rewind checkpoints; `run` is dropped
/// before the first rewind so in-place PV rewind reuses the parked workers.
pub fn run_scout<M: World>(
    mut run: Run<M>,
    world: &mut impl Restore<M>,
    config: &ScoutConfig,
) -> Result<ScoutReport, BranchError<M::Error>> {
    let (mut search, _) = Search::boot(
        &mut run,
        config.judging(),
        &config.coverage,
        config.stop_on_first_failure,
        Shrink::first(config.auto_shrink),
    )?;
    if search.boot_failed(&mut run)? {
        let scout_wall = search.started.elapsed();
        return Ok(ScoutReport::new(search, run.now(), scout_wall));
    }
    let walk = search.walk(
        run,
        config.horizon,
        config.checkpoint_interval,
        &config.detector,
    )?;
    let scout_wall = search.started.elapsed();

    let mut rng = Rng::new(config.seed);
    let lead_ns = u64::try_from(config.lead_time.as_nanos()).unwrap_or(50_000_000);
    let mut pairs = Vec::new();
    for event in 0..walk.events.len() {
        pairs.extend(config.faults.iter().map(|&kind| (event, kind)));
    }
    let mut cells = Cells::new(pairs, lead_ns, config.max_probes, &mut rng);

    let mut probe_id = 0;
    while probe_id < config.max_probes && !search.done() {
        let chosen = if config.reallocate {
            cells.choose(probe_id, &mut rng)
        } else {
            Some((probe_id, lead_ns))
        };
        let Some((cell, lead_ns, (event, kind))) =
            chosen.and_then(|(cell, lead_ns)| Some((cell, lead_ns, cells.get(cell)?)))
        else {
            break;
        };
        let event = &walk.events[event];
        let mut back = walk.rewind(event, lead_ns, world)?;
        let span = back
            .scene
            .target(event.machine, &mut rng)
            .and_then(|target| {
                let (id, duration) = (format!("s{probe_id}"), config.fault_duration);
                back.scene
                    .fault(kind, target, back.at, duration, &id, &mut rng)
            });
        // A pair whose fault cannot be made here does not count as a probe.
        let Some(span) = span else {
            cells.remove(cell);
            continue;
        };
        probe_id += 1;
        let fault_label = span.label.clone();
        back.run.extend_pending(span.into_inputs())?;
        let _ = back
            .run
            .advance(add_duration(back.at, config.probe_window))?;
        let judged = search.judge(&mut back.run, back.trace_base, BTreeSet::new())?;
        // The branch has to go before shrinking or the next rewind, so workers park.
        drop(back.run);

        cells.credit(
            cell,
            &judged.score,
            judged.failure.as_ref(),
            &mut search.seen_signatures,
            lead_ns,
        );
        let probe = ProbeRecord {
            depth: 1,
            event: event.clone(),
            rewind_to: back.at,
            fault_label,
            decided: judged.decided,
            failed: judged.failure.is_some(),
            brand_new_features: judged.score.brand_new,
            elapsed: back.started.elapsed(),
        };
        search.record(probe, judged.failure, &walk.checkpoints[0], world);
    }

    Ok(ScoutReport {
        checkpoints_taken: walk.checkpoints.len(),
        events_detected: walk.events.len(),
        ..ScoutReport::new(search, walk.end, scout_wall)
    })
}
