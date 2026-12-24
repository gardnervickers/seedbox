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
    bandit::{focused_lead_ns, pick_ucb1, record_outcome, warmup_lead_ns, Arm},
    coverage::{CoverageTracker, Guidance},
    faults::{
        all_service_targets, build_fault_with_connections, draw_fault, running_targets, FaultKind,
    },
    general_oracles::{CleanBaseline, GeneralOracleConfig},
    repro::Judging,
    shrink::{shrink, ShrinkConfig, ShrinkReport},
    signals::{extract_features, extract_metrics, Detector, InterestingEvent, Novelty},
    sub_duration, triage_failure, Failure, Observation, Rng,
};
use seedbox_branch::{Branch, Error as BranchError, Restore, Run, Stop};
use seedbox_driver::driver::MachineId;
use seedbox_machine::machine::{ExitReason, Machine, Timestamp};
use std::collections::BTreeSet;
use std::path::PathBuf;
use std::time::{Duration, Instant};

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
    /// When nonzero, emit a scout `InterestingEvent` at any checkpoint interval
    /// where a guided service machine compiles at least this many new `exec_file` blocks.
    pub pc_burst_threshold: usize,
    pub guidance: Guidance,
    pub cov_machines: Vec<String>,
    pub coverage_out: Option<PathBuf>,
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
            pc_burst_threshold: 0,
            guidance: Guidance::LogAndWire,
            cov_machines: Vec::new(),
            coverage_out: None,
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

#[derive(Clone, Debug)]
pub struct ProbeRecord {
    pub event: InterestingEvent,
    pub rewind_to: Timestamp,
    pub fault_label: String,
    pub decided: bool,
    pub failed: bool,
    pub brand_new_features: usize,
    pub elapsed: Duration,
}

#[derive(Debug)]
pub struct ScoutReport {
    pub ready_at: Timestamp,
    pub scout_end: Timestamp,
    pub checkpoints_taken: usize,
    pub events_detected: usize,
    pub decided_probes: usize,
    pub unique_features: usize,
    pub probes: Vec<ProbeRecord>,
    pub failures: Vec<Failure>,
    pub shrunk: Vec<ShrinkReport>,
    pub scout_wall: Duration,
    pub probes_wall: Duration,
}

struct Cell {
    event_idx: usize,
    kind: FaultKind,
    arm: Arm,
}

/// The arm's judging, with this run's own `ready` mark taken where the enabled
/// oracles need one. Every probe in the arm rewinds into this same boot, so the
/// mark is theirs too.
fn judging_at_ready<M>(
    run: &mut Run<M>,
    config: &ScoutConfig,
) -> Result<(Judging, Option<String>), BranchError<M::Error>>
where
    M: Machine + Send + 'static,
    M::Context: 'static,
    M::Error: Send + 'static,
{
    let mut judging = config.judging();
    let (readiness, ready) = judging.acquire_ready(run)?;
    judging.ready = ready;
    let unmeasurable = unmeasurable_boot(&judging, readiness);
    Ok((judging, unmeasurable))
}

/// Why this boot cannot be measured, if a required measurement has no boundary
/// here. It is not an answer on its own: a boot whose oracle, property or
/// service health has already failed is an attempt with a finding, and only a
/// boot that nothing decided is refused.
pub(crate) fn unmeasurable_boot(judging: &Judging, readiness: crate::Readiness) -> Option<String> {
    (judging.needs_ready_mark() && judging.ready.is_none()).then(|| {
        format!(
            "this world never reported every service ready ({readiness:?}), so the run-wide \
             checks have no window to measure; raise --ready-timeout-s or drop them"
        )
    })
}

/// The clean baseline walk, recorded as the attempt it is.
///
/// Its findings are reported like any other, so leaving it out of the attempts
/// is what made a campaign report more hits than attempts.
fn baseline_probe(
    ready_at: Timestamp,
    failed: bool,
    decided: bool,
    elapsed: Duration,
) -> ProbeRecord {
    ProbeRecord {
        event: InterestingEvent {
            at: ready_at,
            machine: None,
            reason: "baseline".into(),
        },
        rewind_to: ready_at,
        fault_label: "none".into(),
        decided,
        failed,
        brand_new_features: 0,
        elapsed,
    }
}

fn pick_target(
    preferred: Option<MachineId>,
    running: &[MachineId],
    rng: &mut Rng,
) -> Option<MachineId> {
    if let Some(m) = preferred {
        if m != MachineId::ORACLE && running.contains(&m) {
            return Some(m);
        }
    }
    if running.is_empty() {
        return None;
    }
    Some(running[rng.range_usize(running.len())])
}

fn is_decided<M>(run: &Run<M>, failure: &Option<Failure>) -> bool
where
    M: Machine + Send + 'static,
    M::Context: 'static,
    M::Error: Send + 'static,
{
    if failure.is_some() {
        return true;
    }
    matches!(run.finished(), Some(ExitReason::ProgramExit { code: 0 }))
}

/// Run an informed plain baseline starting from a single post-boot checkpoint:
/// each attempt places one fault uniformly inside `[ready_at, ready_at + horizon]`,
/// runs for `probe_window` (or until oracle finish), and checks/judges.
pub fn run_plain<M>(
    mut run: Run<M>,
    world: &mut impl Restore<M>,
    config: &ScoutConfig,
) -> Result<ScoutReport, BranchError<M::Error>>
where
    M: Machine + Send + 'static,
    M::Context: 'static,
    M::Error: Send + 'static,
{
    let scout_start = Instant::now();
    let (judging, unmeasurable) = judging_at_ready(&mut run, config)?;
    let ready_at = run.now();

    let mut novelty = Novelty::new();
    let track_pc = config.guidance.uses_pc() || config.coverage_out.is_some();
    let mut cov_tracker = CoverageTracker::with_targets(&config.cov_machines);
    let root_view = run.barrier(|b| b.view())?;
    let _ = novelty.observe(&extract_features(run.trace(), 0, Some(&root_view)));
    if track_pc {
        let boot_pc = cov_tracker.observe(run.take_coverage()?);
        cov_tracker.mark_boot_complete();
        let _ = novelty.observe_guided(
            config.guidance,
            &BTreeSet::new(),
            &Default::default(),
            None,
            &boot_pc.service_exec_pcs,
        );
    }

    let mut failures = Vec::new();
    let boot_failure = judging.detect(&mut run)?.0;
    if let Some(why) = unmeasurable.filter(|_| boot_failure.is_none()) {
        return Err(BranchError::Held(why));
    }
    if let Some(failure) = boot_failure {
        failures.push(failure);
        return Ok(ScoutReport {
            ready_at,
            scout_end: run.now(),
            checkpoints_taken: 0,
            events_detected: 0,
            decided_probes: 1,
            unique_features: novelty.unique_features(),
            probes: vec![baseline_probe(ready_at, true, true, scout_start.elapsed())],
            failures,
            shrunk: Vec::new(),
            scout_wall: scout_start.elapsed(),
            probes_wall: Duration::ZERO,
        });
    }

    let root = run.save()?;
    let trace_base = root.trace().len();
    let baseline_decided = matches!(run.finished(), Some(ExitReason::ProgramExit { code: 0 }));
    drop(run);
    let scout_wall = scout_start.elapsed();

    let probes_start = Instant::now();
    let mut probes = vec![baseline_probe(
        ready_at,
        false,
        baseline_decided,
        scout_wall,
    )];
    let mut shrunk = Vec::new();
    let mut decided_probes = usize::from(baseline_decided);
    let mut rng = Rng::new(config.seed);
    // The latest moment a fault is placed at, as an offset from `ready_at`.
    let mut last_offset_ns = u64::try_from(config.horizon.as_nanos()).unwrap_or(u64::MAX);
    let mut probe_id = 0;

    while probe_id < config.max_probes && !config.faults.is_empty() {
        let probe_timer = Instant::now();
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
            let failure = judging.detect(&mut branch_run)?.0;
            let decided = is_decided(&branch_run, &failure);
            if decided && !probes[0].decided {
                decided_probes += 1;
            }
            probes[0].decided |= decided;
            probes[0].failed |= failure.is_some();
            let ran_for = branch_run.now().as_nanos() - ready_at.as_nanos();
            drop(branch_run);
            let failed = failure.is_some();
            failures.extend(failure);
            if ran_for == 0 || (failed && config.stop_on_first_failure) {
                break;
            }
            last_offset_ns = ran_for - 1;
            continue;
        }
        let id = format!("p{probe_id}");
        probe_id += 1;
        let (view, conns) =
            branch_run.barrier(|barrier| Ok((barrier.view()?, barrier.all_connections()?)))?;
        let running = running_targets(&view);
        let peers = all_service_targets(&view);
        let Some(target) = pick_target(None, &running, &mut rng) else {
            drop(branch_run);
            continue;
        };
        let Some(span) = draw_fault(
            &config.faults,
            target,
            &peers,
            &conns,
            fault_at,
            config.fault_duration,
            &id,
            &mut rng,
        ) else {
            drop(branch_run);
            continue;
        };
        let fault_label = span.label.clone();
        branch_run.extend_pending(span.into_inputs())?;
        let probe_until = add_duration(fault_at, config.probe_window);
        let _ = branch_run.advance(probe_until)?;
        // Where the run actually got to, which is not always where it was asked
        // to go: a run that finished early stopped sooner, and one that
        // overshot a window stopped later. A finding is observed here.
        let observed_at = branch_run.now();
        let judged = judging.judge_unfinished(&mut branch_run)?;
        let observation = Observation {
            until: observed_at,
            judged,
        };
        let (end_view, footprint) =
            branch_run.barrier(|b| Ok((b.view()?, b.world_footprint()?)))?;
        let pc_delta = if track_pc {
            cov_tracker.observe(branch_run.take_coverage()?)
        } else {
            Default::default()
        };
        let metrics = extract_metrics(branch_run.trace(), trace_base);
        let features = extract_features(branch_run.trace(), trace_base, Some(&end_view));
        let score = if config.guidance == Guidance::LogAndWire {
            novelty.observe_with_footprint(&features, &metrics, Some(&footprint))
        } else {
            novelty
                .observe_guided(
                    config.guidance,
                    &features,
                    &metrics,
                    Some(&footprint),
                    &pc_delta.service_exec_pcs,
                )
                .score
        };
        let failure = judging.detect_at(&mut branch_run, observation)?.0;
        let decided = is_decided(&branch_run, &failure);
        if decided {
            decided_probes += 1;
        }
        let failed = failure.is_some();
        drop(branch_run);

        if let Some(f) = failure {
            if config.auto_shrink && shrunk.is_empty() {
                let shrink_cfg = ShrinkConfig {
                    observation: f.observed,
                    judging: judging.clone(),
                    ..ShrinkConfig::default()
                };
                if let Ok(mut report) = shrink(&root, &f, world, &shrink_cfg) {
                    report.source_index = Some(failures.len());
                    shrunk.push(report);
                }
            }
            failures.push(f);
        }

        probes.push(ProbeRecord {
            event: InterestingEvent {
                at: fault_at,
                machine: Some(target),
                reason: "plain".into(),
            },
            rewind_to: fault_at,
            fault_label,
            decided,
            failed,
            brand_new_features: score.brand_new,
            elapsed: probe_timer.elapsed(),
        });

        if failed && config.stop_on_first_failure {
            break;
        }
    }

    if let Some(path) = config.coverage_out.as_deref() {
        let _ = cov_tracker.write_json(path, config.guidance);
    }
    Ok(ScoutReport {
        ready_at,
        scout_end: add_duration(ready_at, config.horizon),
        checkpoints_taken: 1,
        events_detected: 0,
        decided_probes,
        unique_features: novelty.unique_features(),
        probes,
        failures,
        shrunk,
        scout_wall,
        probes_wall: probes_start.elapsed(),
    })
}

/// Run Scout-and-Rewind (or adaptive Reallocation when `config.reallocate` is
/// `true`) starting from a freshly constructed `run` (at time 0).
///
/// The caller passes `world` to restore/rewind checkpoints; `run` is dropped
/// before the first rewind so in-place PV rewind reuses the parked workers.
pub fn run_scout<M>(
    mut run: Run<M>,
    world: &mut impl Restore<M>,
    config: &ScoutConfig,
) -> Result<ScoutReport, BranchError<M::Error>>
where
    M: Machine + Send + 'static,
    M::Context: 'static,
    M::Error: Send + 'static,
{
    let scout_start = Instant::now();
    let (judging, unmeasurable) = judging_at_ready(&mut run, config)?;
    let ready_at = run.now();

    let mut checkpoints: Vec<Branch<M::Snapshot>> = Vec::new();
    let mut failures = Vec::new();
    let mut shrunk = Vec::new();
    let mut novelty = Novelty::new();
    let horizon_at = add_duration(ready_at, config.horizon);

    let boot_failure = judging.detect(&mut run)?.0;
    if let Some(why) = unmeasurable.filter(|_| boot_failure.is_none()) {
        return Err(BranchError::Held(why));
    }
    if let Some(failure) = boot_failure {
        failures.push(failure);
        return Ok(ScoutReport {
            ready_at,
            scout_end: run.now(),
            checkpoints_taken: 0,
            events_detected: 0,
            decided_probes: 1,
            unique_features: 0,
            probes: vec![baseline_probe(ready_at, true, true, scout_start.elapsed())],
            failures,
            shrunk,
            scout_wall: scout_start.elapsed(),
            probes_wall: Duration::ZERO,
        });
    }

    // Save post-boot checkpoint so every event after ready has a fast rewind anchor.
    checkpoints.push(run.save()?);

    let track_pc =
        config.pc_burst_threshold > 0 || config.guidance.uses_pc() || config.coverage_out.is_some();
    let mut cov_tracker = CoverageTracker::with_targets(&config.cov_machines);
    let mut pc_events: Vec<InterestingEvent> = Vec::new();
    if track_pc {
        let boot_pc = cov_tracker.observe(run.take_coverage()?);
        cov_tracker.mark_boot_complete();
        let _ = novelty.observe_guided(
            config.guidance,
            &BTreeSet::new(),
            &Default::default(),
            None,
            &boot_pc.service_exec_pcs,
        );
    }

    // One persistent failure is still one finding, however many checkpoints
    // the walk re-detects it at.
    let mut baseline_sigs: BTreeSet<String> = BTreeSet::new();
    while run.finished().is_none() && run.now() < horizon_at {
        let next = add_duration(run.now(), config.checkpoint_interval).min(horizon_at);
        let stop = run.advance(next)?;
        if track_pc {
            let at = run.now();
            let bursts =
                cov_tracker.observe_bursts(run.take_coverage()?, config.pc_burst_threshold);
            for (id, new_blocks) in bursts {
                pc_events.push(InterestingEvent {
                    at,
                    machine: Some(id),
                    reason: format!("pc-burst:{new_blocks}"),
                });
            }
        }
        if let Some(failure) = judging.detect(&mut run)?.0 {
            if baseline_sigs.insert(triage_failure(&failure).signature) {
                failures.push(failure);
            }
            if config.stop_on_first_failure {
                break;
            }
        }
        if matches!(stop, Stop::Finished(_)) {
            break;
        }
        if run.now() < horizon_at {
            checkpoints.push(run.save()?);
        }
    }

    let scout_end = run.now();
    let scout_finished_cleanly =
        matches!(run.finished(), Some(ExitReason::ProgramExit { code: 0 }));
    let _ = novelty.observe(&extract_features(run.trace(), 0, None));
    if track_pc {
        let stage0_pcs: Vec<(u64, u64)> = cov_tracker
            .seen_service_exec_snapshot()
            .into_iter()
            .collect();
        let _ = novelty.observe_guided(
            config.guidance,
            &BTreeSet::new(),
            &Default::default(),
            None,
            &stage0_pcs,
        );
    }
    let mut detector = config.detector.clone();
    detector.after_ns = detector.after_ns.max(ready_at.as_nanos());
    let mut events = detector.detect(run.trace(), 0);
    events.extend(pc_events);
    events.sort_by_key(|e| e.at);
    // Drop the scout Driver before rewinding so parked workers rewind in place.
    let (scout_program, scout_trace) = run.into_parts();
    let scout_history = seedbox_branch::History {
        program: &scout_program,
        trace: &scout_trace,
    };
    let scout_wall = scout_start.elapsed();

    let probes_start = Instant::now();
    let baseline_failed = !failures.is_empty();
    let baseline_decided = baseline_failed || scout_finished_cleanly;
    let mut probes = vec![baseline_probe(
        ready_at,
        baseline_failed,
        baseline_decided,
        scout_wall,
    )];
    let mut decided_probes = usize::from(baseline_decided);
    let mut seen_signatures: BTreeSet<String> = BTreeSet::new();
    let mut rng = Rng::new(config.seed);

    if baseline_failed && config.stop_on_first_failure {
        return Ok(ScoutReport {
            ready_at,
            scout_end,
            checkpoints_taken: checkpoints.len(),
            events_detected: events.len(),
            decided_probes,
            unique_features: novelty.unique_features(),
            probes,
            failures,
            shrunk,
            scout_wall,
            probes_wall: probes_start.elapsed(),
        });
    }

    let base_lead_ns = u64::try_from(config.lead_time.as_nanos()).unwrap_or(50_000_000);
    let mut cells = Vec::new();
    for (event_idx, _) in events.iter().enumerate() {
        for &kind in &config.faults {
            cells.push(Cell {
                event_idx,
                kind,
                arm: Arm::new(base_lead_ns),
            });
        }
    }
    // Fisher-Yates. In table order a budget smaller than the menu would never
    // reach the last faults or the second event, whatever the seed.
    for i in (1..cells.len()).rev() {
        let j = rng.range_usize(i + 1);
        cells.swap(i, j);
    }

    // Online UCB1 bandit: seed an initial shuffled slice (~1/3 of budget), then
    // select continuously via UCB1 so it adapts smoothly on any budget size.
    let warmup = if config.reallocate {
        (config.max_probes / 3).max(1).min(cells.len())
    } else {
        config.max_probes
    };

    // A pair whose fault cannot be made where it aims is dropped without
    // counting as a probe. Left in, it would stay untried forever, and the
    // bandit takes untried pairs first: it would pick nothing else.
    let mut probe_id = 0;
    while probe_id < config.max_probes && !cells.is_empty() {
        let (cell_idx, lead_ns) = if !config.reallocate {
            if probe_id >= cells.len() {
                break;
            }
            (probe_id, base_lead_ns)
        } else if probe_id < warmup {
            let idx = probe_id % cells.len();
            (idx, warmup_lead_ns(base_lead_ns, &mut rng))
        } else {
            let arms: Vec<&Arm> = cells.iter().map(|c| &c.arm).collect();
            let chosen = pick_ucb1(&arms, probe_id, &mut rng);
            let lead = focused_lead_ns(&cells[chosen].arm, base_lead_ns, &mut rng);
            (chosen, lead)
        };

        let event = &events[cells[cell_idx].event_idx];
        let kind = cells[cell_idx].kind;
        let rewind_to = sub_duration(event.at, Duration::from_nanos(lead_ns)).max(ready_at);
        let Some(anchor) = checkpoints.iter().rfind(|b| b.at() <= rewind_to) else {
            cells.remove(cell_idx);
            continue;
        };

        let probe_timer = Instant::now();
        let mut branch_run = anchor.rewind(scout_history, rewind_to, world)?;
        let trace_base = branch_run.trace().len();
        let (view, conns) =
            branch_run.barrier(|barrier| Ok((barrier.view()?, barrier.all_connections()?)))?;
        let running = running_targets(&view);
        let peers = all_service_targets(&view);
        let Some(target) = pick_target(event.machine, &running, &mut rng) else {
            drop(branch_run);
            cells.remove(cell_idx);
            continue;
        };
        let id = format!("s{probe_id}");
        let Some(span) = build_fault_with_connections(
            kind,
            target,
            &peers,
            &conns,
            rewind_to,
            config.fault_duration,
            &id,
            &mut rng,
        ) else {
            drop(branch_run);
            cells.remove(cell_idx);
            continue;
        };
        probe_id += 1;
        let fault_label = span.label.clone();
        branch_run.extend_pending(span.into_inputs())?;
        let probe_until = add_duration(rewind_to, config.probe_window);
        let _ = branch_run.advance(probe_until)?;
        let observed_at = branch_run.now();
        let judged = judging.judge_unfinished(&mut branch_run)?;
        let observation = Observation {
            until: observed_at,
            judged,
        };

        let (end_view, footprint) =
            branch_run.barrier(|b| Ok((b.view()?, b.world_footprint()?)))?;
        let pc_delta = if track_pc {
            cov_tracker.observe(branch_run.take_coverage()?)
        } else {
            Default::default()
        };
        let metrics = extract_metrics(branch_run.trace(), trace_base);
        let features = extract_features(branch_run.trace(), trace_base, Some(&end_view));
        let score = if config.guidance == Guidance::LogAndWire {
            novelty.observe_with_footprint(&features, &metrics, Some(&footprint))
        } else {
            novelty
                .observe_guided(
                    config.guidance,
                    &features,
                    &metrics,
                    Some(&footprint),
                    &pc_delta.service_exec_pcs,
                )
                .score
        };
        let failure = judging.detect_at(&mut branch_run, observation)?.0;
        let decided = is_decided(&branch_run, &failure);
        if decided {
            decided_probes += 1;
        }
        let failed = failure.is_some();
        // Drop branch_run before shrinking or next rewind so workers park.
        drop(branch_run);

        record_outcome(
            &mut cells[cell_idx].arm,
            &score,
            failure.as_ref(),
            &mut seen_signatures,
            lead_ns,
        );

        if let Some(f) = failure {
            if config.auto_shrink && shrunk.is_empty() {
                if let Some(root_anchor) = checkpoints.first() {
                    let shrink_cfg = ShrinkConfig {
                        observation: f.observed,
                        judging: judging.clone(),
                        ..ShrinkConfig::default()
                    };
                    if let Ok(mut report) = shrink(root_anchor, &f, world, &shrink_cfg) {
                        report.source_index = Some(failures.len());
                        shrunk.push(report);
                    }
                }
            }
            failures.push(f);
        }

        probes.push(ProbeRecord {
            event: event.clone(),
            rewind_to,
            fault_label,
            decided,
            failed,
            brand_new_features: score.brand_new,
            elapsed: probe_timer.elapsed(),
        });

        if failed && config.stop_on_first_failure {
            break;
        }
    }

    if let Some(path) = config.coverage_out.as_deref() {
        let _ = cov_tracker.write_json(path, config.guidance);
    }

    Ok(ScoutReport {
        ready_at,
        scout_end,
        checkpoints_taken: checkpoints.len(),
        events_detected: events.len(),
        decided_probes,
        unique_features: novelty.unique_features(),
        probes,
        failures,
        shrunk,
        scout_wall,
        probes_wall: probes_start.elapsed(),
    })
}
