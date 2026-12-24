//! Depth-2+ Look-Back Tree Search ("Chained Reallocation").
//!
//! Combines the two highest-performing primitives from real DB campaigns:
//! 1. **Stage 0**: Run a clean scout with sparse checkpoints and detect
//!    initial lifecycle events (`E0`).
//! 2. **Stage 1 (Depth-1 Look-Back + Empty-Suffix Health Screen)**: Inject a
//!    targeted fault #1 before an event in `E0`, capture sparse checkpoints
//!    across the post-fault recovery window, and run an **empty-suffix screen**
//!    to guarantee the depth-1 root is still healthy (never inheriting an
//!    already-broken root). Healthy roots that emit new post-fault recovery
//!    events (`E1`) are promoted to Stage 2.
//! 3. **Stage 2 (Recovery Look-Back)**: Rewind a promoted depth-1 root to just
//!    before a post-fault recovery event in `E1`, inject fault #2, advance &
//!    judge, and auto-shrink any discovered failure from the post-boot anchor.
use crate::{
    add_duration,
    bandit::{focused_lead_ns, pick_ucb1, record_outcome, warmup_lead_ns, Arm},
    coverage::{CoverageTracker, Guidance},
    faults::{all_service_targets, build_fault_with_connections, running_targets, FaultKind},
    general_oracles::{CleanBaseline, GeneralOracleConfig},
    repro::Judging,
    shrink::{shrink, ShrinkConfig, ShrinkReport},
    signals::{extract_features, extract_metrics, Detector, InterestingEvent, Novelty},
    sub_duration, triage_failure, Failure, Observation, Rng,
};
use seedbox_branch::{
    Branch, Error as BranchError, History, Input, Program, Restore, Run, Stop, Trace,
};
use seedbox_driver::driver::MachineId;
use seedbox_machine::machine::{ExitReason, Machine, Timestamp};
use std::{
    collections::BTreeSet,
    path::PathBuf,
    time::{Duration, Instant},
};

#[derive(Clone, Debug)]
pub struct ChainConfig {
    pub seed: u64,
    pub ready_timeout: Duration,
    pub horizon: Duration,
    pub checkpoint_interval: Duration,
    pub lead_time: Duration,
    pub fault_duration: Duration,
    /// Post-fault recovery window to scout for Stage-2 events after fault #1 heals.
    pub recovery_window: Duration,
    pub probe_window: Duration,
    /// Number of depth-1 candidates to screen for Stage-2 promotion.
    pub stage1_candidates: usize,
    /// Maximum healthy depth-1 roots kept in memory for Stage 2.
    pub max_stage1_roots: usize,
    /// Number of depth-2 probes executed against promoted Stage-1 roots.
    pub stage2_probes: usize,
    pub faults: Vec<FaultKind>,
    pub detector: Detector,
    pub stop_on_first_failure: bool,
    pub auto_shrink: bool,
    pub finish_break: Option<String>,
    pub judge_settle: Duration,
    pub judge_patience: Duration,
    pub general_oracles: GeneralOracleConfig,
    pub baseline: Option<CleanBaseline>,
    pub pc_burst_threshold: usize,
    pub guidance: Guidance,
    pub cov_machines: Vec<String>,
    pub coverage_out: Option<PathBuf>,
}

impl Default for ChainConfig {
    fn default() -> Self {
        Self {
            seed: 1,
            ready_timeout: Duration::from_secs(15),
            horizon: Duration::from_secs(6),
            checkpoint_interval: Duration::from_millis(500),
            lead_time: Duration::from_millis(30),
            fault_duration: Duration::from_millis(600),
            recovery_window: Duration::from_secs(3),
            probe_window: Duration::from_secs(20),
            stage1_candidates: 8,
            max_stage1_roots: 4,
            stage2_probes: 24,
            faults: FaultKind::clean_db(),
            detector: Detector::default(),
            stop_on_first_failure: true,
            auto_shrink: true,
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

impl ChainConfig {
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

/// The clean Stage-0 walk, recorded as the attempt it is, so a campaign's hits
/// never outnumber its attempts.
fn baseline_probe(
    ready_at: Timestamp,
    failed: bool,
    decided: bool,
    elapsed: Duration,
) -> ChainProbeRecord {
    ChainProbeRecord {
        depth: 0,
        event: InterestingEvent {
            at: ready_at,
            machine: None,
            reason: "baseline".into(),
        },
        rewind_to: ready_at,
        fault_label: "none".into(),
        decided,
        failed,
        elapsed,
    }
}

#[derive(Clone, Debug)]
pub struct ChainProbeRecord {
    pub depth: u8,
    pub event: InterestingEvent,
    pub rewind_to: Timestamp,
    pub fault_label: String,
    pub decided: bool,
    pub failed: bool,
    pub elapsed: Duration,
}

#[derive(Debug)]
pub struct ChainReport {
    pub ready_at: Timestamp,
    pub stage0_events: usize,
    pub stage1_screened: usize,
    pub stage1_promoted: usize,
    pub stage2_probes: usize,
    pub decided_probes: usize,
    pub unique_features: usize,
    pub probes: Vec<ChainProbeRecord>,
    pub failures: Vec<Failure>,
    pub shrunk: Vec<ShrinkReport>,
    pub total_wall: Duration,
}

struct PromotedRoot<S> {
    checkpoints: Vec<Branch<S>>,
    program: Program,
    trace: Trace,
    events: Vec<InterestingEvent>,
    fault1_target: MachineId,
    fault1_label: String,
    /// Everything fault #1 schedules after its start.
    fault1_rest: Vec<Input>,
    novelty_score: f64,
}

fn recovery_detector(base: &Detector, after_ns: u64) -> Detector {
    let mut keywords = base.keywords.clone();
    for extra in [
        "recover",
        "restore",
        "rejoin",
        "catchup",
        "install",
        "election",
        "leader",
        "snapshot",
        "compact",
        "wal",
        "sync",
        "raft",
        "route",
        "metadata",
        "stream",
        "publishing",
    ] {
        if !keywords.iter().any(|k| k == extra) {
            keywords.push(extra.to_owned());
        }
    }
    Detector {
        keywords,
        cooldown_ns: base.cooldown_ns.min(150_000_000),
        after_ns,
    }
}

fn is_decided<M>(run: &Run<M>, failure: &Option<Failure>) -> bool
where
    M: Machine + Send + 'static,
    M::Context: 'static,
    M::Error: Send + 'static,
{
    failure.is_some() || matches!(run.finished(), Some(ExitReason::ProgramExit { code: 0 }))
}

fn pick_stage2_target(
    preferred: Option<MachineId>,
    fault1_target: MachineId,
    running: &[MachineId],
    rng: &mut Rng,
) -> Option<MachineId> {
    if running.is_empty() {
        return None;
    }
    // 50% of the time target the event's own machine (same-node recovery race);
    // 50% prefer a distinct peer (cross-node cascading/rolling fault).
    if let Some(m) = preferred {
        if m != MachineId::ORACLE
            && running.contains(&m)
            && (m != fault1_target || rng.chance(1, 2))
        {
            return Some(m);
        }
    }
    let others: Vec<MachineId> = running
        .iter()
        .copied()
        .filter(|&m| m != fault1_target)
        .collect();
    if !others.is_empty() && rng.chance(2, 3) {
        return Some(others[rng.range_usize(others.len())]);
    }
    Some(running[rng.range_usize(running.len())])
}

/// Execute Depth-2+ Look-Back Tree Search from a freshly booted `run`.
pub fn run_chain<M>(
    mut run: Run<M>,
    world: &mut impl Restore<M>,
    config: &ChainConfig,
) -> Result<ChainReport, BranchError<M::Error>>
where
    M: Machine + Send + 'static,
    M::Context: 'static,
    M::Error: Send + 'static,
{
    let started = Instant::now();
    // Every Stage-1 and Stage-2 probe rewinds into this boot, so its own
    // `ready` mark is the measurement boundary for all of them.
    let mut judging = config.judging();
    let (readiness, ready) = judging.acquire_ready(&mut run)?;
    judging.ready = ready;
    // A boot that cannot be measured is refused, but only once nothing
    // independent has already decided it: a failed oracle, a broken property or
    // an unhealthy service is a finding whether or not the cluster came up.
    let unmeasurable = crate::scout::unmeasurable_boot(&judging, readiness);
    let ready_at = run.now();

    let mut checkpoints: Vec<Branch<M::Snapshot>> = Vec::new();
    let mut failures = Vec::new();
    let mut shrunk = Vec::new();
    let mut probes = Vec::new();
    let mut novelty = Novelty::new();
    let mut decided_probes = 0usize;
    let mut seen_sigs: BTreeSet<String> = BTreeSet::new();

    let horizon_at = add_duration(ready_at, config.horizon);
    let started_walk = Instant::now();
    let boot_failure = judging.detect(&mut run)?.0;
    if let Some(why) = unmeasurable.filter(|_| boot_failure.is_none()) {
        return Err(BranchError::Held(why));
    }
    if let Some(failure) = boot_failure {
        failures.push(failure);
        probes.push(baseline_probe(ready_at, true, true, started_walk.elapsed()));
        return Ok(ChainReport {
            ready_at,
            stage0_events: 0,
            stage1_screened: 0,
            stage1_promoted: 0,
            stage2_probes: 0,
            decided_probes: 1,
            unique_features: 0,
            probes,
            failures,
            shrunk,
            total_wall: started.elapsed(),
        });
    }

    // Stage 0: clean scout with sparse checkpoints. One persistent failure is
    // still one finding, however many checkpoints re-detect it.
    checkpoints.push(run.save()?);
    let track_pc =
        config.pc_burst_threshold > 0 || config.guidance.uses_pc() || config.coverage_out.is_some();
    let mut cov_tracker = CoverageTracker::with_targets(&config.cov_machines);
    let mut stage0_pc_events: Vec<InterestingEvent> = Vec::new();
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
    let mut baseline_sigs: BTreeSet<String> = BTreeSet::new();
    while run.finished().is_none() && run.now() < horizon_at {
        let next = add_duration(run.now(), config.checkpoint_interval).min(horizon_at);
        let stop = run.advance(next)?;
        if track_pc {
            let at = run.now();
            for (id, new_blocks) in
                cov_tracker.observe_bursts(run.take_coverage()?, config.pc_burst_threshold)
            {
                stage0_pc_events.push(InterestingEvent {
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
    let baseline_failed = !failures.is_empty();
    let baseline_decided =
        baseline_failed || matches!(run.finished(), Some(ExitReason::ProgramExit { code: 0 }));
    probes.push(baseline_probe(
        ready_at,
        baseline_failed,
        baseline_decided,
        started_walk.elapsed(),
    ));
    if baseline_decided {
        decided_probes += 1;
    }

    let _ = novelty.observe(&extract_features(run.trace(), 0, None));
    let stage0_seen_pcs = cov_tracker.seen_service_exec_snapshot();
    if track_pc {
        let stage0_pcs: Vec<(u64, u64)> = stage0_seen_pcs.iter().copied().collect();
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
    let mut stage0_events = detector.detect(run.trace(), 0);
    stage0_events.extend(stage0_pc_events);
    stage0_events.sort_by_key(|e| e.at);
    let (scout_program, scout_trace) = run.into_parts();
    let scout_history = History {
        program: &scout_program,
        trace: &scout_trace,
    };

    if baseline_failed && config.stop_on_first_failure {
        return Ok(ChainReport {
            ready_at,
            stage0_events: stage0_events.len(),
            stage1_screened: 0,
            stage1_promoted: 0,
            stage2_probes: 0,
            decided_probes,
            unique_features: novelty.unique_features(),
            probes,
            failures,
            shrunk,
            total_wall: started.elapsed(),
        });
    }

    let mut rng = Rng::new(config.seed);

    // Build shuffled (event, fault_kind) candidates for Stage 1.
    let mut stage1_cells: Vec<(usize, FaultKind)> = Vec::new();
    for ev_idx in 0..stage0_events.len() {
        for &kind in &config.faults {
            stage1_cells.push((ev_idx, kind));
        }
    }
    if stage1_cells.len() > 1 {
        for i in (1..stage1_cells.len()).rev() {
            let j = rng.range_usize(i + 1);
            stage1_cells.swap(i, j);
        }
    }

    let mut promoted: Vec<PromotedRoot<M::Snapshot>> = Vec::new();
    let mut stage1_screened = 0usize;
    let base_lead_ns = u64::try_from(config.lead_time.as_nanos()).unwrap_or(30_000_000);

    // Stage 1: Depth-1 Look-Back + Empty-Suffix Health Screen.
    for (c_idx, &(ev_idx, kind)) in stage1_cells.iter().enumerate() {
        // Count the roots screened, not the pairs looked at: a pair whose fault
        // cannot be made here screens nothing.
        if stage1_screened >= config.stage1_candidates {
            break;
        }
        let event = &stage0_events[ev_idx];
        let rewind_to = sub_duration(event.at, Duration::from_nanos(base_lead_ns)).max(ready_at);
        let Some(anchor) = checkpoints.iter().rfind(|b| b.at() <= rewind_to) else {
            continue;
        };

        let probe_timer = Instant::now();
        let mut branch_run = anchor.rewind(scout_history, rewind_to, world)?;
        let trace_base = branch_run.trace().len();
        let (view, conns) = branch_run.barrier(|b| Ok((b.view()?, b.all_connections()?)))?;
        let running = running_targets(&view);
        let peers = all_service_targets(&view);
        let target = match event.machine {
            Some(m) if m != MachineId::ORACLE && running.contains(&m) => m,
            _ => match running.get(rng.range_usize(running.len())).copied() {
                Some(m) => m,
                None => {
                    drop(branch_run);
                    continue;
                }
            },
        };
        let id = format!("c1-{c_idx}");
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
            continue;
        };
        let fault_label = span.label.clone();
        let fault1_rest = span.middle.iter().chain(&span.end).cloned().collect();
        // When the generated fault actually heals, which is not the duration it
        // was asked for: watching from the nominal end can skip the whole
        // recovery of a fault that finished early, and can start before a
        // crash-recovery span's final reboot.
        let fault_healed_at = span.ends_at();
        branch_run.extend_pending(span.into_inputs())?;
        stage1_screened += 1;

        // Advance through fault #1 + recovery window, saving sparse post-fault checkpoints.
        let rec_end = add_duration(fault_healed_at, config.recovery_window);
        // Start saving post-fault checkpoints once the fault has had a moment to
        // bite. The guard is capped at one checkpoint interval: a workload whose
        // entire recovery window is shorter than a fixed guard would otherwise
        // never save one, leaving Stage 2 nothing to rewind into.
        let settle_before_saving = config.checkpoint_interval.min(Duration::from_millis(50));
        let save_from = add_duration(rewind_to, settle_before_saving);
        let mut post_checkpoints: Vec<Branch<M::Snapshot>> = Vec::new();
        let mut root_recovery_seen = BTreeSet::new();
        let mut pc_rec_events: Vec<InterestingEvent> = Vec::new();
        let rec_threshold = if config.pc_burst_threshold > 0 {
            (config.pc_burst_threshold / 4).max(5)
        } else {
            0
        };
        while branch_run.finished().is_none() && branch_run.now() < rec_end {
            let next = add_duration(branch_run.now(), config.checkpoint_interval).min(rec_end);
            let stop = branch_run.advance(next)?;
            if track_pc {
                let at = branch_run.now();
                let drained = branch_run.take_coverage()?;
                let bursts = cov_tracker.recovery_bursts(
                    drained,
                    &stage0_seen_pcs,
                    &mut root_recovery_seen,
                    if at >= save_from { rec_threshold } else { 0 },
                );
                for (id, new_blocks) in bursts {
                    pc_rec_events.push(InterestingEvent {
                        at,
                        machine: Some(id),
                        reason: format!("pc-recovery:{new_blocks}"),
                    });
                }
            }
            if judging.detect(&mut branch_run)?.0.is_some() || matches!(stop, Stop::Finished(_)) {
                break;
            }
            if branch_run.now() >= save_from && branch_run.now() < rec_end {
                // Ignore store-full during speculative Stage-1 saves; we keep what fits.
                if let Ok(cp) = branch_run.save() {
                    post_checkpoints.push(cp);
                }
            }
        }

        // Capture post-fault trace prefix for Stage-2 event detection BEFORE screening.
        // Stage-2 events are the ones the recovery produces, so look from the
        // point fault #1 heals rather than from a fixed offset that can land
        // after the whole recovery window on a short workload.
        let rec_det = recovery_detector(&config.detector, fault_healed_at.as_nanos());
        let mut rec_events = rec_det.detect(branch_run.trace(), trace_base);
        rec_events.extend(pc_rec_events);
        rec_events.sort_by_key(|e| e.at);

        // Empty-suffix health screen: run to probe_window with NO further faults!
        let screen_until = add_duration(rewind_to, config.probe_window);
        if branch_run.finished().is_none() && branch_run.now() < screen_until {
            let _ = branch_run.advance(screen_until)?;
        }
        // Where the screen actually got to. The recovery walk above can
        // already have passed `screen_until`, and stamping the requested
        // horizon then saved a finding observed after the horizon its own file
        // says to stop at.
        let observed_at = branch_run.now();
        let judged = judging.judge_unfinished(&mut branch_run)?;
        let screen_observation = Observation {
            until: observed_at,
            judged,
        };
        let (end_view, footprint) =
            branch_run.barrier(|b| Ok((b.view()?, b.world_footprint()?)))?;
        let mut stage1_pcs: Vec<(u64, u64)> = root_recovery_seen.into_iter().collect();
        if track_pc {
            let screen_delta = cov_tracker.observe(branch_run.take_coverage()?);
            stage1_pcs.extend(screen_delta.service_exec_pcs);
        }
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
                    &stage1_pcs,
                )
                .score
        };
        let failure = judging.detect_at(&mut branch_run, screen_observation)?.0;
        let decided = is_decided(&branch_run, &failure);
        if decided {
            decided_probes += 1;
        }
        let failed = failure.is_some();
        let (prog1, trace1) = branch_run.into_parts();

        probes.push(ChainProbeRecord {
            depth: 1,
            event: event.clone(),
            rewind_to,
            fault_label: fault_label.clone(),
            decided,
            failed,
            elapsed: probe_timer.elapsed(),
        });

        if let Some(f) = failure {
            let sig = triage_failure(&f).signature;
            let _ = seen_sigs.insert(sig);
            if config.auto_shrink && shrunk.is_empty() {
                let shrink_cfg = ShrinkConfig {
                    observation: f.observed,
                    judging: judging.clone(),
                    ..ShrinkConfig::default()
                };
                if let Ok(mut rep) = shrink(&checkpoints[0], &f, world, &shrink_cfg) {
                    rep.source_index = Some(failures.len());
                    shrunk.push(rep);
                }
            }
            failures.push(f);
            if config.stop_on_first_failure {
                break;
            }
            // Do NOT promote a broken depth-1 root to Stage 2!
            continue;
        }

        // Only promote healthy roots that have at least one post-fault checkpoint & event.
        if !post_checkpoints.is_empty() && !rec_events.is_empty() {
            promoted.push(PromotedRoot {
                checkpoints: post_checkpoints,
                program: prog1,
                trace: trace1,
                events: rec_events,
                fault1_target: target,
                fault1_label: fault_label,
                fault1_rest,
                novelty_score: score.score + (score.brand_new as f64),
            });
            // Keep top `max_stage1_roots` by novelty score to bound snapshot RAM.
            if promoted.len() > config.max_stage1_roots {
                promoted.sort_by(|a, b| {
                    b.novelty_score
                        .partial_cmp(&a.novelty_score)
                        .unwrap_or(std::cmp::Ordering::Equal)
                });
                promoted.truncate(config.max_stage1_roots);
            }
        }
    }

    let stage1_promoted = promoted.len();
    let mut stage2_run = 0usize;

    // Stage 2: Online UCB1 look-back into post-fault recovery events of healthy Stage-1 roots!
    if (!config.stop_on_first_failure || failures.is_empty()) && !promoted.is_empty() {
        struct Stage2Cell {
            root_idx: usize,
            ev_idx: usize,
            kind: FaultKind,
            arm: Arm,
        }
        let mut s2_cells = Vec::new();
        for (r_idx, root) in promoted.iter().enumerate() {
            for ev_idx in 0..root.events.len() {
                for &kind in &config.faults {
                    s2_cells.push(Stage2Cell {
                        root_idx: r_idx,
                        ev_idx,
                        kind,
                        arm: Arm::new(base_lead_ns),
                    });
                }
            }
        }
        if s2_cells.len() > 1 {
            for i in (1..s2_cells.len()).rev() {
                let j = rng.range_usize(i + 1);
                s2_cells.swap(i, j);
            }
        }

        let warmup = (config.stage2_probes / 3).max(1).min(s2_cells.len());
        // As in `scout`, a cell whose fault cannot be made is dropped without
        // counting as a probe; left untried, the bandit would keep taking it.
        while stage2_run < config.stage2_probes && !s2_cells.is_empty() {
            let p_idx = stage2_run;
            let (cell_idx, lead_ns) = if p_idx < warmup {
                let idx = p_idx % s2_cells.len();
                (idx, warmup_lead_ns(base_lead_ns, &mut rng))
            } else {
                let arms: Vec<&Arm> = s2_cells.iter().map(|c| &c.arm).collect();
                let chosen = pick_ucb1(&arms, p_idx, &mut rng);
                let lead = focused_lead_ns(&s2_cells[chosen].arm, base_lead_ns, &mut rng);
                (chosen, lead)
            };

            let r_idx = s2_cells[cell_idx].root_idx;
            let ev_idx = s2_cells[cell_idx].ev_idx;
            let kind = s2_cells[cell_idx].kind;
            let root = &promoted[r_idx];
            let event = &root.events[ev_idx];
            let min_cp_at = root.checkpoints[0].at();
            let rewind_to = sub_duration(event.at, Duration::from_nanos(lead_ns)).max(min_cp_at);
            let Some(anchor) = root.checkpoints.iter().rfind(|b| b.at() <= rewind_to) else {
                s2_cells.remove(cell_idx);
                continue;
            };
            let root_hist = History {
                program: &root.program,
                trace: &root.trace,
            };

            let probe_timer = Instant::now();
            let mut branch_run = anchor.rewind(root_hist, rewind_to, world)?;
            let trace_base = branch_run.trace().len();
            let (view, conns) = branch_run.barrier(|b| Ok((b.view()?, b.all_connections()?)))?;
            let running = running_targets(&view);
            let peers = all_service_targets(&view);
            let Some(target) =
                pick_stage2_target(event.machine, root.fault1_target, &running, &mut rng)
            else {
                drop(branch_run);
                s2_cells.remove(cell_idx);
                continue;
            };
            let id = format!("c2-{p_idx}");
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
                s2_cells.remove(cell_idx);
                continue;
            };
            let fault_label = format!("{} -> {}", root.fault1_label, span.label);
            let mut next_inputs = span.into_inputs();
            // A rewind drops the inputs after it. If fault #1 had not finished
            // there, schedule the rest of it again: its last input alone does
            // not end every fault, since a crash-disk span reboots the machine
            // before it heals the disk mode.
            let rest = root.fault1_rest.iter().filter(|i| i.at > rewind_to);
            next_inputs.extend(rest.cloned());
            branch_run.extend_pending(next_inputs)?;
            stage2_run += 1;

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
            drop(branch_run);

            record_outcome(
                &mut s2_cells[cell_idx].arm,
                &score,
                failure.as_ref(),
                &mut seen_sigs,
                lead_ns,
            );

            probes.push(ChainProbeRecord {
                depth: 2,
                event: event.clone(),
                rewind_to,
                fault_label,
                decided,
                failed,
                elapsed: probe_timer.elapsed(),
            });

            if let Some(f) = failure {
                if config.auto_shrink && shrunk.is_empty() {
                    let shrink_cfg = ShrinkConfig {
                        observation: f.observed,
                        judging: judging.clone(),
                        ..ShrinkConfig::default()
                    };
                    if let Ok(mut rep) = shrink(&checkpoints[0], &f, world, &shrink_cfg) {
                        rep.source_index = Some(failures.len());
                        shrunk.push(rep);
                    }
                }
                failures.push(f);
                if config.stop_on_first_failure {
                    break;
                }
            }
        }
    }

    if let Some(path) = config.coverage_out.as_deref() {
        let _ = cov_tracker.write_json(path, config.guidance);
    }

    Ok(ChainReport {
        ready_at,
        stage0_events: stage0_events.len(),
        stage1_screened,
        stage1_promoted,
        stage2_probes: stage2_run,
        decided_probes,
        unique_features: novelty.unique_features(),
        probes,
        failures,
        shrunk,
        total_wall: started.elapsed(),
    })
}
