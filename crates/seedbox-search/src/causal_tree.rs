//! Unified State-Abstracted Causal-PUCT Tree Search (`causal-tree`).
//!
//! Subsumes `scout`, `reallocate`, `chain`, and `explore`:
//! 1. Step-windowed clean-spine priming across all `Guidance` modes (`B_d`,
//!    `B_<=D`, `W^clean`, `CausalGraph`, `DiskEpochTable`).
//! 2. Go-Explore 6-tuple symmetry-canonical `ResidualCellKey` archive.
//! 3. 3-level discounted Gaussian HierTS + PUCT with Progressive Widening +
//!    pooled 2D log-space timing GP-TS.
//! 4. Blackbox `FrameFact` causal anchoring, FlyMC/DistFuzz behavioral orbits,
//!    two-stage no-op pruning, and empty-suffix recovery promotion.
use crate::{
    add_duration,
    archive::{
        compute_residual_cell_key, CellRecord, ResidualCellKey, ResidualHashInput, SceneSummary,
    },
    causal::{CausalGraph, FaultInteraction},
    coverage::{CoverageConfig, CoverageTracker, Pc},
    effort::{CurriculumConfig, EffortLevel, FaultMenuSpec, SeedPoolSpec},
    faults::{all_service_targets, running_targets, FaultKind, FaultSpan},
    first_hit::FirstHitClock,
    general_oracles::CleanBaseline,
    hier_ts::DiscreteActionKey,
    knowledge::{diff_wire_edges, CleanSpineBaseline, CounterfactualNovelty},
    links::LinkBook,
    outcome::Outcome,
    repro::Judging,
    search::{finished_cleanly, judging_at_ready},
    shrink::{shrink, ShrinkConfig},
    signals::{extract_features, extract_metrics, Detector},
    symmetry::OrbitPartition,
    wave::{CampaignPlanner, EmitterKind, SlotOperation, SlotOutcome},
    Failure, Observation, Readiness, World,
};
use seedbox_branch::{Branch, Error as BranchError, Program, Restore, Run, Stop};
use seedbox_driver::driver::{FrameFact, InputKey, MachineId, WorldFootprint, WorldView};
use seedbox_machine::machine::{DiskTelemetry, ExitReason, Timestamp};
use std::{
    collections::{BTreeMap, BTreeSet},
    time::{Duration, Instant},
};

/// Configuration for standalone `seedbox-search causal-tree` / `explore`.
#[derive(Clone, Debug)]
pub struct CausalTreeConfig {
    pub seed: u64,
    pub effort: EffortLevel,
    /// Optional explicit total probe budget overriding `effort.standalone_budget()`.
    pub budget: Option<usize>,
    pub horizon: Duration,
    pub step_window: Duration,
    pub probe_window: Duration,
    pub fault_duration_min: Duration,
    pub fault_duration_max: Duration,
    pub max_faults_per_step: Option<usize>,
    pub faults: FaultMenuSpec,
    pub detector: Detector,
    pub stop_on_first_failure: bool,
    pub auto_shrink: bool,
    /// Known triage signatures to ignore/avoid (e.g. from `--ignore-signature`
    /// or `--known-buckets`). Ignored signatures never trip first-hit stop,
    /// shrinking, or positive bandit reward.
    pub ignored_signatures: BTreeSet<String>,
    pub coverage: CoverageConfig,
    pub judging: Judging,
}

impl Default for CausalTreeConfig {
    fn default() -> Self {
        Self {
            seed: 1,
            effort: EffortLevel::Medium,
            budget: None,
            horizon: Duration::from_secs(10),
            step_window: Duration::from_secs(2),
            probe_window: Duration::from_secs(5),
            fault_duration_min: Duration::from_millis(150),
            fault_duration_max: Duration::from_millis(1200),
            max_faults_per_step: None,
            faults: FaultMenuSpec::Auto,
            detector: Detector::default(),
            stop_on_first_failure: true,
            auto_shrink: true,
            ignored_signatures: BTreeSet::new(),
            coverage: CoverageConfig::default(),
            judging: Judging {
                ready_timeout: Duration::from_secs(10),
                ..Judging::default()
            },
        }
    }
}

#[derive(Debug)]
pub struct CausalTreeReport {
    pub outcome: Outcome,
    pub probes_run: usize,
    pub decided: usize,
    pub waves_completed: usize,
    pub unique_cells: usize,
    pub noops_pruned: usize,
    pub pre_fork_snaps: usize,
    pub max_depth_reached: usize,
    pub boot_wall: Duration,
    pub search_wall: Duration,
}

/// Output of step-windowed clean-spine priming for one `sim_seed`.
pub(crate) struct PrimedCleanSpine<S> {
    pub baseline: CleanSpineBaseline,
    pub root_cell: CellRecord,
    pub checkpoints: Vec<Branch<S>>,
    pub judging: Judging,
    pub baseline_failure: Option<Failure>,
    pub coverage: CoverageTracker,
}

/// Run one step-windowed clean-spine rollout from a freshly booted `Run<M>`,
/// capturing per-depth `B_d`, `W^clean`, `CausalGraph`, `DiskEpochTable`, and
/// fine-grained clean checkpoints (every `checkpoint_interval`) for reuse by
/// all emitters.
#[allow(clippy::too_many_arguments)]
pub(crate) fn run_clean_spine<M: World>(
    mut run: Run<M>,
    sim_seed: u64,
    horizon: Duration,
    step_window: Duration,
    checkpoint_interval: Duration,
    detector: &Detector,
    judging: Judging,
    coverage: &CoverageConfig,
) -> Result<PrimedCleanSpine<M::Snapshot>, BranchError<M::Error>> {
    run.record_frames();
    let (judging, unmeasurable) = judging_at_ready(&mut run, judging)?;
    if let Some(why) = unmeasurable {
        if judging.detect(&mut run)?.0.is_none() {
            return Err(BranchError::Held(why));
        }
    }
    let ready_at = run.now();
    let mut cov_tracker = CoverageTracker::new(coverage);
    let _ = cov_tracker.observe(run.take_coverage()?);
    cov_tracker.mark_boot_complete();

    let root_branch = run.save()?;
    let (root_view, root_pairs, root_cuts, root_conns, root_fp, root_min_lat) =
        run.barrier(|b| {
            Ok((
                b.view()?,
                b.network_pair_counts()?,
                b.active_partition_cuts()?,
                b.all_connections()?.to_vec(),
                b.world_footprint().ok(),
                b.network_latency_ns()?,
            ))
        })?;
    let root_disks = collect_disk_telemetry(&mut run, &root_view);
    let has_disks = !root_disks.is_empty();
    let root_orbits = OrbitPartition::compute(
        &root_view,
        root_fp.as_ref(),
        &root_pairs,
        None,
        &root_cuts,
        run.trace(),
        0,
    );

    let mut baseline = CleanSpineBaseline {
        sim_seed,
        ready_at,
        horizon_end: add_duration(ready_at, horizon),
        ..Default::default()
    };
    baseline.checkpoint_times.push(ready_at);

    let mut checkpoints = vec![root_branch];
    let mut prev_wire = run.barrier(|b| b.wire_edge_counts())?;
    let mut flushes_at_cp: BTreeMap<MachineId, u64> = root_disks
        .iter()
        .map(|(&m, dt)| (m, dt.total_flushes))
        .collect();
    let mut all_frames = run.take_frames();

    let step = step_window.max(Duration::from_nanos(1));
    let cp_step = if checkpoint_interval.is_zero() {
        step
    } else {
        checkpoint_interval.min(step).max(Duration::from_nanos(1))
    };
    let horizon_end = add_duration(ready_at, horizon);
    let mut baseline_failure = judging.detect(&mut run)?.0;

    if baseline_failure.is_none() {
        let mut last_cp_at = ready_at;
        let mut next_step_at = add_duration(ready_at, step).min(horizon_end);
        let mut step_trace_from = run.trace().len();
        let mut step_pcs: Vec<Pc> = Vec::new();
        while run.finished().is_none() && run.now() < horizon_end {
            let next = add_duration(run.now(), cp_step)
                .min(next_step_at)
                .min(horizon_end);
            let stop = run.advance(next)?;
            let step_at = run.now();
            step_pcs.extend(cov_tracker.observe(run.take_coverage()?).pcs);
            all_frames.extend(run.take_frames());

            let at_step_boundary = step_at >= next_step_at
                || matches!(stop, Stop::Finished(_))
                || step_at >= horizon_end;
            let (cur_view, cur_wire, cur_fp) = if at_step_boundary {
                let (v, w, fp) = run.barrier(|b| {
                    Ok((b.view()?, b.wire_edge_counts()?, b.world_footprint().ok()))
                })?;
                (Some(v), Some(w), fp)
            } else if has_disks {
                let v = run.barrier(|b| b.view())?;
                (Some(v), None, None)
            } else {
                (None, None, None)
            };

            let cur_disks = if has_disks {
                if let Some(ref v) = cur_view {
                    collect_disk_telemetry(&mut run, v)
                } else {
                    BTreeMap::new()
                }
            } else {
                BTreeMap::new()
            };
            for (m, dt) in &cur_disks {
                let prev_f = flushes_at_cp.get(m).copied().unwrap_or(0);
                baseline.record_disk_epochs(*m, dt, last_cp_at, prev_f, step_at);
            }

            if at_step_boundary {
                let cur_wire = cur_wire.unwrap_or_default();
                let wire_delta = diff_wire_edges(&prev_wire, &cur_wire);
                prev_wire = cur_wire;
                baseline.record_step(
                    run.trace(),
                    step_trace_from,
                    cur_view.as_ref(),
                    &wire_delta,
                    &step_pcs,
                    cur_fp.as_ref(),
                );
                step_trace_from = run.trace().len();
                step_pcs.clear();
                next_step_at = add_duration(next_step_at, step).min(horizon_end);
            }

            if let Some(fail) = judging.detect(&mut run)?.0 {
                baseline_failure = Some(fail);
                break;
            }
            if matches!(stop, Stop::Finished(_)) || run.now() >= horizon_end {
                break;
            }
            if let Ok(cp) = run.save() {
                last_cp_at = cp.at();
                baseline.checkpoint_times.push(last_cp_at);
                for (m, dt) in &cur_disks {
                    flushes_at_cp.insert(*m, dt.total_flushes);
                }
                checkpoints.push(cp);
            }
        }
        baseline.horizon_end = run
            .now()
            .max(add_duration(ready_at, Duration::from_millis(1)));
    }

    let events = detector.detect(run.trace(), 0);
    let causal_graph = CausalGraph::build(&all_frames, root_min_lat);
    let graph_anchors = causal_graph.extract_anchors(&events, ready_at, 24);
    let link_anchors = CausalGraph::extract_link_anchors(run.trace(), 0, &all_frames, ready_at, 16);
    let causal_anchors = CausalGraph::merge_anchors(link_anchors, graph_anchors, 32);
    baseline.causal_graph = causal_graph;
    baseline.causal_anchors = causal_anchors.clone();

    let (root_key, topo_hash) = compute_residual_cell_key(&ResidualHashInput {
        view: &root_view,
        orbits: &root_orbits,
        active_cuts: &root_cuts,
        connections: &root_conns,
        footprint: root_fp.as_ref(),
        prev_footprint: None,
        trace: run.trace(),
        trace_scan_from: 0,
        tail_since_ns: ready_at.as_nanos().saturating_sub(250_000_000),
        clean_baseline_features: &baseline.union_features,
        missing_baseline_ratio: 0.0,
        metrics_before: &BTreeMap::new(),
        metrics_after: &BTreeMap::new(),
        disk_telemetry: &root_disks,
        non_baseline_pcs: &[],
    });

    let root_cell = CellRecord {
        key: root_key,
        sim_seed,
        topology_hash: topo_hash,
        pinned_root: true,
        program_prefix: Program::default(),
        lineage_features: BTreeSet::new(),
        scene: SceneSummary {
            at: ready_at,
            running: running_targets(&root_view),
            peers: all_service_targets(&root_view),
            connections: root_conns,
            min_latency_ns: root_min_lat,
            orbits: root_orbits,
            causal_anchors,
        },
        depth: 0,
        fault_spans: 0,
        arrival_div: 0.0,
        ema_yield: 0.5,
        has_watermark_anomaly: false,
        near_miss_timing: None,
        times_seen: 1,
        times_chosen: 0,
        times_chosen_since_new: 0,
        in_flight: 0,
        children: BTreeMap::new(),
    };
    drop(run);

    Ok(PrimedCleanSpine {
        baseline,
        root_cell,
        checkpoints,
        judging,
        baseline_failure,
        coverage: cov_tracker,
    })
}

/// Output of a single fused preflight + primary-seed clean-spine rollout.
pub(crate) struct FusedPreflightPrime<S> {
    pub readiness: Readiness,
    pub ready_at: Timestamp,
    pub finished_at: Timestamp,
    pub exit: Option<ExitReason>,
    pub failure: Option<Failure>,
    pub clean_baseline: CleanBaseline,
    pub auto_horizon_ms: u64,
    pub auto_probe_window_ms: u64,
    pub quiet_branch: Option<Branch<S>>,
    pub primed: PrimedCleanSpine<S>,
}

/// Run preflight clean-control validation AND primary-seed clean-spine priming
/// in **one** rollout (saving a full redundant clean simulation on startup),
/// capturing fine-grained checkpoints (`0.5s` during boot warmup, then
/// `checkpoint_interval`) and the quiet-window branch simultaneously.
#[allow(clippy::too_many_arguments)]
pub(crate) fn run_preflight_and_prime<M: World>(
    mut run: Run<M>,
    sim_seed: u64,
    explicit_horizon: Option<Duration>,
    checkpoint_interval: Duration,
    max_run: Duration,
    need_quiet_branch: bool,
    detector: &Detector,
    judging: Judging,
    coverage: &CoverageConfig,
) -> Result<FusedPreflightPrime<M::Snapshot>, BranchError<M::Error>> {
    run.record_frames();
    let mut local_judging = Judging {
        baseline: None,
        ..judging.clone()
    };
    let (readiness, ready_mark) = local_judging.acquire_ready(&mut run)?;
    local_judging.ready = ready_mark.clone();
    let ready_at = run.now();
    let ready_footprint = run.barrier(|b| b.world_footprint())?;

    let mut cov_tracker = CoverageTracker::new(coverage);
    let _ = cov_tracker.observe(run.take_coverage()?);
    cov_tracker.mark_boot_complete();

    let root_branch = run.save()?;
    let (root_view, root_pairs, root_cuts, root_conns, root_fp, root_min_lat) =
        run.barrier(|b| {
            Ok((
                b.view()?,
                b.network_pair_counts()?,
                b.active_partition_cuts()?,
                b.all_connections()?.to_vec(),
                b.world_footprint().ok(),
                b.network_latency_ns()?,
            ))
        })?;
    let root_disks = collect_disk_telemetry(&mut run, &root_view);
    let has_disks = !root_disks.is_empty();
    let root_orbits = OrbitPartition::compute(
        &root_view,
        root_fp.as_ref(),
        &root_pairs,
        None,
        &root_cuts,
        run.trace(),
        0,
    );

    let mut prev_wire = run.barrier(|b| b.wire_edge_counts())?;
    let mut flushes_at_cp: BTreeMap<MachineId, u64> = root_disks
        .iter()
        .map(|(&m, dt)| (m, dt.total_flushes))
        .collect();
    let mut all_frames: Vec<FrameFact> = run.take_frames();
    let mut checkpoints: Vec<Branch<M::Snapshot>> = vec![root_branch];

    struct SliceSample {
        at: Timestamp,
        trace_from: usize,
        view: WorldView,
        wire: BTreeMap<u16, u8>,
        pcs: Vec<Pc>,
        fp: Option<WorldFootprint>,
        disks: BTreeMap<MachineId, DiskTelemetry>,
        cp_at_before: Timestamp,
        flushes_before: BTreeMap<MachineId, u64>,
    }
    let mut slices: Vec<SliceSample> = Vec::new();

    let max_until = add_duration(ready_at, max_run);
    let cp_interval_ms = (checkpoint_interval.as_millis() as u64).clamp(250, 5_000);
    let mut elapsed_ms: u64 = 0;
    let mut last_cp_at = ready_at;
    let mut quiet_prev: Option<Branch<M::Snapshot>> = None;
    let mut quiet_latest: Option<Branch<M::Snapshot>> = None;
    // Cap retained checkpoints during preflight so worker snapshot memory stays bounded.
    const MAX_PREFLIGHT_CPS: usize = 16;

    while run.finished().is_none() && run.now() < max_until {
        let trace_from = run.trace().len();
        let stride_ms = if elapsed_ms < 2_500 {
            500.min(cp_interval_ms)
        } else {
            cp_interval_ms
        };
        elapsed_ms = elapsed_ms.saturating_add(stride_ms);
        let next = add_duration(ready_at, Duration::from_millis(elapsed_ms)).min(max_until);
        let _ = run.advance(next)?;
        let step_at = run.now();

        let (cur_view, cur_wire, cur_fp) =
            run.barrier(|b| Ok((b.view()?, b.wire_edge_counts()?, b.world_footprint().ok())))?;
        let pcs = cov_tracker.observe(run.take_coverage()?).pcs;
        all_frames.extend(run.take_frames());
        let cur_disks = if has_disks {
            collect_disk_telemetry(&mut run, &cur_view)
        } else {
            BTreeMap::new()
        };

        slices.push(SliceSample {
            at: step_at,
            trace_from,
            view: cur_view,
            wire: cur_wire,
            pcs,
            fp: cur_fp,
            disks: cur_disks.clone(),
            cp_at_before: last_cp_at,
            flushes_before: flushes_at_cp.clone(),
        });

        if run.finished().is_none() && step_at < max_until {
            let keep_in_spine = checkpoints.len() < MAX_PREFLIGHT_CPS;
            if keep_in_spine || need_quiet_branch {
                if let Ok(cp) = run.save() {
                    if keep_in_spine {
                        last_cp_at = cp.at();
                        for (m, dt) in &cur_disks {
                            flushes_at_cp.insert(*m, dt.total_flushes);
                        }
                        if need_quiet_branch {
                            drop(quiet_prev.take());
                            quiet_prev = quiet_latest.take();
                            // Will point to the saved checkpoint below if quiet_latest is None;
                            // keep a separate rolling quiet handle only once spine is full.
                        }
                        checkpoints.push(cp);
                    } else if need_quiet_branch {
                        drop(quiet_prev.take());
                        quiet_prev = quiet_latest.take();
                        quiet_latest = Some(cp);
                    }
                }
            }
        }
    }

    let finished_at = run.now();
    let exit = run.finished();
    let obs = Observation {
        until: finished_at,
        judged: local_judging.judge_unfinished(&mut run)?,
    };
    let failure = local_judging.detect_at(&mut run, obs)?.0;
    let finish_footprint = run.barrier(|b| b.world_footprint())?;
    let clean_baseline =
        CleanBaseline::measure(&ready_footprint, ready_at, &finish_footprint, finished_at);

    let active_ns = finished_at.as_nanos().saturating_sub(ready_at.as_nanos());
    let active_ms = (active_ns / 1_000_000).clamp(1500, 15_000);
    let auto_horizon_ms = ((active_ms * 85) / 100).clamp(1500, 12_000);
    let auto_probe_window_ms = active_ms.saturating_add(18_000).clamp(15_000, 45_000);

    let horizon = explicit_horizon.unwrap_or_else(|| Duration::from_millis(auto_horizon_ms));
    let step_window = if horizon >= Duration::from_millis(1_600) {
        Duration::from_millis(((horizon.as_millis() as u64) / 4).clamp(400, 5_000))
    } else {
        (horizon / 4).max(Duration::from_nanos(1))
    };
    let horizon_end = add_duration(ready_at, horizon).min(finished_at);

    // Choose the quiet-window branch (latest saved checkpoint strictly before `finished_at`).
    let quiet_branch = if need_quiet_branch {
        if let Some(b) = quiet_latest.take().filter(|b| b.at() < finished_at) {
            drop(quiet_prev.take());
            Some(b)
        } else if let Some(b) = quiet_prev.take().filter(|b| b.at() < finished_at) {
            Some(b)
        } else if let Some(idx) = checkpoints.iter().rposition(|cp| cp.at() < finished_at) {
            if idx > 0 && checkpoints[idx].at() > horizon_end {
                Some(checkpoints.remove(idx))
            } else {
                // Keep all checkpoints <= horizon_end in `checkpoints`; we'll let caller
                // borrow or pop after quiet probe. Clone isn't needed if we separate below.
                None
            }
        } else {
            None
        }
    } else {
        drop(quiet_prev.take());
        drop(quiet_latest.take());
        None
    };

    // Trim spine checkpoints past `horizon_end` (always preserving root at index 0).
    let mut trimmed_cps = Vec::with_capacity(checkpoints.len());
    let mut fallback_quiet = None;
    for (idx, cp) in checkpoints.into_iter().enumerate() {
        if idx == 0 || cp.at() <= horizon_end {
            trimmed_cps.push(cp);
        } else if need_quiet_branch && quiet_branch.is_none() && cp.at() < finished_at {
            fallback_quiet = Some(cp);
        }
    }
    let quiet_branch = quiet_branch.or(fallback_quiet);

    let mut baseline = CleanSpineBaseline {
        sim_seed,
        ready_at,
        horizon_end: horizon_end.max(add_duration(ready_at, Duration::from_millis(1))),
        ..Default::default()
    };
    for cp in &trimmed_cps {
        baseline.checkpoint_times.push(cp.at());
    }

    // Aggregate slices up to `horizon_end` into `step_window` depth buckets for `B_d`.
    let step = step_window.max(Duration::from_nanos(1));
    let mut next_step_at = add_duration(ready_at, step).min(horizon_end);
    let mut bucket_trace_from = slices.first().map_or(0, |s| s.trace_from);
    let mut bucket_pcs: Vec<Pc> = Vec::new();
    let mut last_in_horizon: Option<usize> = None;
    for (i, s) in slices.iter().enumerate() {
        if s.at > horizon_end && last_in_horizon.is_some() {
            break;
        }
        last_in_horizon = Some(i);
        for (m, dt) in &s.disks {
            let prev_f = s.flushes_before.get(m).copied().unwrap_or(0);
            baseline.record_disk_epochs(*m, dt, s.cp_at_before, prev_f, s.at);
        }
        bucket_pcs.extend_from_slice(&s.pcs);
        let is_last =
            i + 1 == slices.len() || slices.get(i + 1).is_some_and(|nx| nx.at > horizon_end);
        if s.at >= next_step_at || is_last {
            let wire_delta = diff_wire_edges(&prev_wire, &s.wire);
            prev_wire = s.wire.clone();
            baseline.record_step(
                run.trace(),
                bucket_trace_from,
                Some(&s.view),
                &wire_delta,
                &bucket_pcs,
                s.fp.as_ref(),
            );
            bucket_pcs.clear();
            if let Some(nx) = slices.get(i + 1) {
                bucket_trace_from = nx.trace_from;
            }
            next_step_at = add_duration(next_step_at, step).min(horizon_end);
        }
    }

    let horizon_frames: Vec<FrameFact> = all_frames
        .into_iter()
        .filter(|f| f.position.at <= horizon_end)
        .collect();
    let events: Vec<_> = detector
        .detect(run.trace(), 0)
        .into_iter()
        .filter(|e| e.at <= horizon_end)
        .collect();
    let causal_graph = CausalGraph::build(&horizon_frames, root_min_lat);
    let graph_anchors = causal_graph.extract_anchors(&events, ready_at, 24);
    let link_anchors =
        CausalGraph::extract_link_anchors(run.trace(), 0, &horizon_frames, ready_at, 16);
    let causal_anchors = CausalGraph::merge_anchors(link_anchors, graph_anchors, 32);
    baseline.causal_graph = causal_graph;
    baseline.causal_anchors = causal_anchors.clone();

    let (root_key, topo_hash) = compute_residual_cell_key(&ResidualHashInput {
        view: &root_view,
        orbits: &root_orbits,
        active_cuts: &root_cuts,
        connections: &root_conns,
        footprint: root_fp.as_ref(),
        prev_footprint: None,
        trace: run.trace(),
        trace_scan_from: 0,
        tail_since_ns: ready_at.as_nanos().saturating_sub(250_000_000),
        clean_baseline_features: &baseline.union_features,
        missing_baseline_ratio: 0.0,
        metrics_before: &BTreeMap::new(),
        metrics_after: &BTreeMap::new(),
        disk_telemetry: &root_disks,
        non_baseline_pcs: &[],
    });

    let root_cell = CellRecord {
        key: root_key,
        sim_seed,
        topology_hash: topo_hash,
        pinned_root: true,
        program_prefix: Program::default(),
        lineage_features: BTreeSet::new(),
        scene: SceneSummary {
            at: ready_at,
            running: running_targets(&root_view),
            peers: all_service_targets(&root_view),
            connections: root_conns,
            min_latency_ns: root_min_lat,
            orbits: root_orbits,
            causal_anchors,
        },
        depth: 0,
        fault_spans: 0,
        arrival_div: 0.0,
        ema_yield: 0.5,
        has_watermark_anomaly: false,
        near_miss_timing: None,
        times_seen: 1,
        times_chosen: 0,
        times_chosen_since_new: 0,
        in_flight: 0,
        children: BTreeMap::new(),
    };
    drop(run);

    let primed_judging = Judging {
        ready: ready_mark,
        baseline: Some(clean_baseline.clone()),
        ..judging
    };

    Ok(FusedPreflightPrime {
        readiness,
        ready_at,
        finished_at,
        exit,
        failure: failure.clone(),
        clean_baseline,
        auto_horizon_ms,
        auto_probe_window_ms,
        quiet_branch,
        primed: PrimedCleanSpine {
            baseline,
            root_cell,
            checkpoints: trimmed_cps,
            judging: primed_judging,
            baseline_failure: failure,
            coverage: cov_tracker,
        },
    })
}

/// Collect read-only disk telemetry across non-oracle machines (returning empty
/// map on mock machines that do not report disk telemetry).
pub(crate) fn collect_disk_telemetry<M: World>(
    run: &mut Run<M>,
    view: &seedbox_driver::driver::WorldView,
) -> BTreeMap<MachineId, DiskTelemetry> {
    let mut out = BTreeMap::new();
    for m in &view.machines {
        if m.id == MachineId::ORACLE {
            continue;
        }
        if let Ok(Some(dt)) = run.disk_telemetry(m.id) {
            out.insert(m.id, dt);
        }
    }
    out
}

/// Branches opportunistically saved during [`execute_tree_slot`] for
/// transparent per-lane memoization.
pub(crate) struct SavedTreeBranches<S> {
    /// Clean pre-fault checkpoint opportunistically saved on a `parent_depth == 0`
    /// forward advance >= 1.5s so non-priming lanes accumulate local checkpoints
    /// without needing detached jumps or wiping `lane_cell_cache`.
    pub clean_advance_cp: Option<Branch<S>>,
    /// Reconstructed `parent_cell` branch when `parent_depth > 0` missed the
    /// lane cache and had to replay `program_prefix` up to `parent_at`.
    pub replayed_parent: Option<Branch<S>>,
    /// Newly discovered child branch at `saved_at`.
    pub child: Option<(ResidualCellKey, Branch<S>)>,
}

fn save_with_eviction<M: World>(
    run: &mut Run<M>,
    evict_one: &mut dyn FnMut() -> bool,
) -> Option<Branch<M::Snapshot>> {
    loop {
        match run.save() {
            Ok(br) => return Some(br),
            Err(_) => {
                if !evict_one() {
                    return None;
                }
            }
        }
    }
}

/// Execute one `SlotOperation::TreeProbe`, optionally using a locally cached
/// parent `Branch` (transparent memoization; falls back to prefix replay from
/// the closest clean checkpoint before the prefix's first fault if not cached).
#[allow(clippy::too_many_arguments, clippy::type_complexity)]
pub(crate) fn execute_tree_slot<M: World>(
    round: usize,
    slot_id: usize,
    sim_seed: u64,
    parent_cell: ResidualCellKey,
    parent_at: Timestamp,
    parent_depth: usize,
    parent_fault_spans: usize,
    parent_lineage: &BTreeSet<u64>,
    program_prefix: &Program,
    cached_parent: Option<&Branch<M::Snapshot>>,
    clean_checkpoints: &[Branch<M::Snapshot>],
    world: &mut impl Restore<M>,
    baseline: Option<&CleanSpineBaseline>,
    novelty: &CounterfactualNovelty,
    judging: &Judging,
    coverage: &CoverageConfig,
    detector: &Detector,
    action_keys: Vec<DiscreteActionKey>,
    timing_coords: Vec<[f64; 2]>,
    spans: Vec<FaultSpan>,
    fault_kinds: Vec<FaultKind>,
    span_actions: Vec<(InputKey, DiscreteActionKey)>,
    step_window: Duration,
    run_recovery_screen: bool,
    judge_at_end: bool,
    no_break_window: Duration,
    probe_window: Duration,
    ignored_signatures: &BTreeSet<String>,
    evict_one: &mut dyn FnMut() -> bool,
) -> Result<(SlotOutcome, SavedTreeBranches<M::Snapshot>), BranchError<M::Error>> {
    let started = Instant::now();
    let earliest_fault_at = spans.iter().map(|s| s.start.at).min().unwrap_or(parent_at);
    let last_fault_end = spans
        .iter()
        .map(FaultSpan::ends_at)
        .max()
        .unwrap_or(earliest_fault_at);
    let mut clean_advance_cp = None;
    let mut replayed_parent = None;
    let mut run = if let Some(branch) = cached_parent {
        branch.restore(world)?
    } else if parent_depth == 0 {
        let anchor_cp = clean_checkpoints
            .iter()
            .rev()
            .find(|cp| cp.at() <= earliest_fault_at)
            .unwrap_or(&clean_checkpoints[0]);
        let anchor_at = anchor_cp.at();
        let mut r = anchor_cp.restore(world)?;
        if r.now() < earliest_fault_at && r.finished().is_none() {
            let _ = r.advance(earliest_fault_at)?;
            if r.finished().is_none()
                && clean_checkpoints.len() < 8
                && r.now().as_nanos().saturating_sub(anchor_at.as_nanos()) >= 1_500_000_000
            {
                clean_advance_cp = save_with_eviction(&mut r, evict_one);
            }
        }
        let _ = r.take_coverage();
        let _ = r.take_frames();
        r
    } else {
        let earliest_prefix_at = program_prefix
            .delivered()
            .iter()
            .chain(program_prefix.pending().iter())
            .filter(|i| !crate::is_judge_input(i))
            .map(|i| i.at)
            .min()
            .unwrap_or(parent_at)
            .min(parent_at);
        let anchor_cp = clean_checkpoints
            .iter()
            .rev()
            .find(|cp| cp.at() <= earliest_prefix_at)
            .unwrap_or(&clean_checkpoints[0]);
        let mut r = anchor_cp.restore(world)?;
        let replay_inputs: Vec<_> = program_prefix
            .delivered()
            .iter()
            .chain(program_prefix.pending().iter())
            .filter(|i| !crate::is_judge_input(i) && i.at >= r.now())
            .cloned()
            .collect();
        if !replay_inputs.is_empty() {
            r.extend_pending(replay_inputs)?;
        }
        if r.now() < parent_at && r.finished().is_none() {
            let _ = r.advance(parent_at)?;
        }
        if r.finished().is_none() && r.now() == parent_at {
            replayed_parent = save_with_eviction(&mut r, evict_one);
        }
        let _ = r.take_coverage();
        let _ = r.take_frames();
        r
    };
    run.record_frames();

    let now = run.now();
    let trace_before = run.trace().len();
    let (before_pairs, before_layers, before_wire, before_fp) = run.barrier(|b| {
        Ok((
            b.network_pair_counts()?,
            b.layer_match_counts()?,
            b.wire_edge_counts()?,
            b.world_footprint().ok(),
        ))
    })?;
    let metrics_before = extract_metrics(run.trace(), 0);
    let _ = run.take_frames();
    let _ = run.take_coverage()?;

    let inputs: Vec<_> = spans
        .into_iter()
        .flat_map(FaultSpan::into_inputs)
        .filter(|i| i.at >= now)
        .collect();
    let added_spans = fault_kinds.len();
    if !inputs.is_empty() {
        run.extend_pending(inputs)?;
    }

    // Align the child checkpoint directly to the fault's transition boundary
    // instead of stepping past recovery by a coarse `step_window`:
    //   - Even slots save right as recovery begins (`last_fault_end + 25ms`).
    //   - Odd slots with longer faults save mid-fault (degraded state) so
    //     Depth-2/3 can inject overlapping cross-family/concurrent faults.
    let fault_span_ns = last_fault_end
        .as_nanos()
        .saturating_sub(earliest_fault_at.as_nanos());
    let mid_fault_save = (round + slot_id) % 2 == 1 && fault_span_ns >= 80_000_000;
    let until = if mid_fault_save {
        Timestamp::from_nanos(
            earliest_fault_at
                .as_nanos()
                .saturating_add(fault_span_ns / 2),
        )
        .max(Timestamp::from_nanos(now.as_nanos().saturating_add(1)))
    } else {
        let settle_pad = (step_window / 8).min(Duration::from_millis(25));
        add_duration(last_fault_end, settle_pad)
            .max(Timestamp::from_nanos(now.as_nanos().saturating_add(1)))
    };
    let _ = run.advance(until)?;

    let (
        after_view,
        after_pairs,
        after_layers,
        after_wire,
        after_cuts,
        after_conns,
        after_fp,
        min_lat,
    ) = run.barrier(|b| {
        Ok((
            b.view()?,
            b.network_pair_counts()?,
            b.layer_match_counts()?,
            b.wire_edge_counts()?,
            b.active_partition_cuts()?,
            b.all_connections()?.to_vec(),
            b.world_footprint().ok(),
            b.network_latency_ns()?,
        ))
    })?;
    let _frames = run.take_frames();
    let mut cov_tracker = CoverageTracker::new(coverage);
    let pcs: Vec<Pc> = cov_tracker.observe(run.take_coverage()?).pcs;
    let disks = if baseline.is_none_or(|b| !b.disk_totals.is_empty()) {
        collect_disk_telemetry(&mut run, &after_view)
    } else {
        BTreeMap::new()
    };

    let interaction = FaultInteraction::evaluate(
        &fault_kinds,
        &before_pairs,
        &after_pairs,
        &before_layers,
        &after_layers,
        before_fp.as_ref(),
        after_fp.as_ref(),
        trace_before,
        run.trace(),
    );

    let wire_delta = diff_wire_edges(&before_wire, &after_wire);
    let step_features = extract_features(run.trace(), trace_before, Some(&after_view));
    let metrics_after = extract_metrics(run.trace(), trace_before);
    let (score, newly_div) = novelty.score_step_readonly(
        parent_depth + 1,
        baseline,
        parent_lineage,
        &step_features,
        &wire_delta,
        &[],
        &metrics_after,
        after_fp.as_ref(),
        &pcs,
    );

    let mut obs = Observation::at(run.now());
    let mut detected_failures = judging.detect_all_at(&mut run, obs)?.0;
    let merge_unique_failures = |dst: &mut Vec<Failure>, extra: Vec<Failure>| {
        let mut seen: BTreeSet<String> = dst
            .iter()
            .map(|f| crate::triage_failure(f).signature)
            .collect();
        for f in extra {
            let sig = crate::triage_failure(&f).signature;
            if seen.insert(sig) {
                dst.push(f);
            }
        }
    };
    let all_non_fatal_ignored = |list: &[Failure], finished: bool| -> bool {
        list.iter().all(|f| {
            crate::is_non_fatal_failure(f, finished)
                && ignored_signatures.contains(&crate::triage_failure(f).signature)
        })
    };

    let orbits = OrbitPartition::compute(
        &after_view,
        after_fp.as_ref(),
        &after_pairs,
        Some(&before_pairs),
        &after_cuts,
        run.trace(),
        trace_before,
    );

    // Build child ResidualCellKey & CellRecord if live, interacting, and either
    // clean or only showing non-fatal ignored signatures so depth-2/3 faults
    // can still explore downstream of a known non-fatal issue.
    let mut child_cell = None;
    let mut cached_child_branch = None;
    if all_non_fatal_ignored(&detected_failures, run.finished().is_some())
        && run.finished().is_none()
        && interaction.interacted
    {
        let tail_since_ns = run.now().as_nanos().saturating_sub(250_000_000);
        let non_baseline_pcs: Vec<Pc> = pcs
            .iter()
            .copied()
            .filter(|pc| !baseline.is_some_and(|b| b.union_pcs.contains(pc)))
            .collect();
        let (cell_key, topo_hash) = compute_residual_cell_key(&ResidualHashInput {
            view: &after_view,
            orbits: &orbits,
            active_cuts: &after_cuts,
            connections: &after_conns,
            footprint: after_fp.as_ref(),
            prev_footprint: before_fp.as_ref(),
            trace: run.trace(),
            trace_scan_from: if now.as_nanos() <= tail_since_ns {
                trace_before
            } else {
                0
            },
            tail_since_ns,
            clean_baseline_features: baseline
                .map(|b| &b.union_features)
                .unwrap_or(&BTreeSet::new()),
            missing_baseline_ratio: score.missing_baseline_ratio,
            metrics_before: &metrics_before,
            metrics_after: &metrics_after,
            disk_telemetry: &disks,
            non_baseline_pcs: &non_baseline_pcs,
        });

        let saved_branch = save_with_eviction(&mut run, evict_one);
        let saved_at = saved_branch.as_ref().map_or(until, Branch::at);
        let trace_at_save = run.trace().len();
        let child_program = run.program().clone();

        // Integrated empty-suffix recovery screen (subsumes `chain`!):
        // verify the child is not already doomed AND harvest future-only
        // recovery frames & milestones in `[saved_at, screen_until]` for
        // depth-2/3 causal targeting at zero extra VM cost.
        let mut screen_failed = false;
        let mut screen_frames = Vec::new();
        let mut ran_screen = false;
        if run_recovery_screen && saved_branch.is_some() {
            ran_screen = true;
            let screen_until = add_duration(last_fault_end.max(run.now()), probe_window);
            let _ = run.advance(screen_until)?;
            screen_frames = run.take_frames();
            let screen_obs = Observation {
                until: run.now(),
                judged: judging.judge_unfinished(&mut run)?,
            };
            let screen_failures = judging.detect_all_at(&mut run, screen_obs)?.0;
            if !screen_failures.is_empty() {
                let has_unignored = screen_failures
                    .iter()
                    .any(|f| !ignored_signatures.contains(&crate::triage_failure(f).signature));
                merge_unique_failures(&mut detected_failures, screen_failures);
                if has_unignored {
                    screen_failed = true;
                }
            }
        }

        if !screen_failed {
            // Only populate `child_anchors` from strictly future observations
            // beyond `saved_at`; past events from `[parent_at, saved_at]` would
            // all clamp to `saved_at` and collapse depth-2 timing diversity.
            let child_anchors = if ran_screen {
                let child_events = detector.detect(run.trace(), trace_at_save);
                let child_graph = CausalGraph::build(&screen_frames, min_lat);
                let graph_anc = child_graph.extract_anchors(&child_events, saved_at, 12);
                let link_anc = CausalGraph::extract_link_anchors(
                    run.trace(),
                    trace_at_save,
                    &screen_frames,
                    saved_at,
                    12,
                );
                CausalGraph::merge_anchors(link_anc, graph_anc, 20)
            } else {
                Vec::new()
            };
            let mut lineage = parent_lineage.clone();
            lineage.extend(newly_div);
            let initial_ema_yield =
                (0.35 + 0.45 * (score.normalized_divergence.min(2.0) / 2.0)).clamp(0.35, 0.85);
            let rec = CellRecord {
                key: cell_key,
                sim_seed,
                topology_hash: topo_hash,
                pinned_root: false,
                program_prefix: child_program,
                lineage_features: lineage,
                scene: SceneSummary {
                    at: saved_at,
                    running: running_targets(&after_view),
                    peers: all_service_targets(&after_view),
                    connections: after_conns,
                    min_latency_ns: min_lat,
                    orbits,
                    causal_anchors: child_anchors,
                },
                depth: parent_depth + 1,
                fault_spans: parent_fault_spans + added_spans,
                arrival_div: score.normalized_divergence,
                ema_yield: initial_ema_yield,
                has_watermark_anomaly: score.watermark_anomaly,
                near_miss_timing: score
                    .watermark_anomaly
                    .then(|| timing_coords.first().copied())
                    .flatten(),
                times_seen: 1,
                times_chosen: 0,
                times_chosen_since_new: 0,
                in_flight: 0,
                children: BTreeMap::new(),
            };
            child_cell = Some(rec);
            if let Some(br) = saved_branch {
                cached_child_branch = Some((cell_key, br));
            }
        }
    }

    // Judge unfinished leaf or mid-fault steps (skipping only if recovery screen
    // already judged or a completed post-fault step was a proven no-op).
    let has_unignored_so_far = detected_failures
        .iter()
        .any(|f| !ignored_signatures.contains(&crate::triage_failure(f).signature));
    if !has_unignored_so_far
        && run.finished().is_none()
        && judge_at_end
        && !run_recovery_screen
        && (interaction.interacted || mid_fault_save)
    {
        if judging.finish_break.is_some() {
            obs = Observation {
                until: run.now(),
                judged: judging.judge_unfinished(&mut run)?,
            };
            merge_unique_failures(
                &mut detected_failures,
                judging.detect_all_at(&mut run, obs)?.0,
            );
        } else if !no_break_window.is_zero() {
            let judge_until = add_duration(last_fault_end.max(run.now()), no_break_window);
            let _ = run.advance(judge_until)?;
            obs = Observation::at(run.now());
            merge_unique_failures(
                &mut detected_failures,
                judging.detect_all_at(&mut run, obs)?.0,
            );
        }
    }

    let decided = !detected_failures.is_empty() || finished_cleanly(&run);
    drop(run);

    let outcome = SlotOutcome {
        round,
        slot_id,
        sim_seed,
        emitter: EmitterKind::CausalTree,
        parent_cell: Some(parent_cell),
        action_keys,
        timing_coords,
        fault_kinds,
        span_actions,
        decided,
        interaction,
        score,
        child_cell,
        failures: detected_failures,
        primed_baseline: None,
        previewed_modes: Vec::new(),
        previewed_count: 0,
        previewed_epoch_key: None,
        calibrated_boot_flushes: None,
        wall_ms: started.elapsed().as_secs_f64() * 1e3,
    };
    Ok((
        outcome,
        SavedTreeBranches {
            clean_advance_cp,
            replayed_parent,
            child: cached_child_branch,
        },
    ))
}

/// Run standalone `causal-tree` (also aliased by `explore`) using `CampaignPlanner`.
pub fn run_causal_tree<M: World>(
    run: Run<M>,
    world: &mut impl Restore<M>,
    config: &CausalTreeConfig,
) -> Result<CausalTreeReport, BranchError<M::Error>> {
    let started = Instant::now();
    let mut hits =
        FirstHitClock::with_ignored_signatures(started, config.ignored_signatures.clone());
    let primed = run_clean_spine(
        run,
        config.seed,
        config.horizon,
        config.step_window,
        config.step_window.min(Duration::from_secs(1)),
        &config.detector,
        config.judging.clone(),
        &config.coverage,
    )?;
    let mut failures: Vec<Failure> = Vec::new();
    let mut attempts = 0usize;
    let mut decided = 0usize;
    if let Some(bf) = primed.baseline_failure {
        let sig = crate::triage_failure(&bf).signature;
        if !config.ignored_signatures.contains(&sig) {
            hits.record(0, &bf);
            failures.push(bf);
        }
        attempts = 1;
        decided = 1;
    }
    let boot_wall = started.elapsed();

    let total_budget = config
        .budget
        .unwrap_or_else(|| config.effort.standalone_budget());
    let wave_size = 4usize.min(total_budget.max(1));
    let max_waves = total_budget.div_ceil(wave_size);

    let curriculum = CurriculumConfig {
        fixed_wave_size: Some(wave_size),
        max_waves: Some(max_waves),
        faults: config.faults.clone(),
        seeds: SeedPoolSpec::Explicit(vec![config.seed]),
        max_faults_per_step_cap: config.max_faults_per_step,
    };
    let mut planner = CampaignPlanner::new(
        config.seed,
        curriculum,
        vec![EmitterKind::CausalTree],
        config.horizon,
        config.step_window,
        config.probe_window,
        config.fault_duration_min,
        config.fault_duration_max,
        config.stop_on_first_failure,
    )
    .with_ignored_signatures(config.ignored_signatures.iter().cloned());
    let clean_checkpoints = primed.checkpoints;
    let ready_at = clean_checkpoints[0].at();
    let judging = primed.judging;
    let mut branch_cache: BTreeMap<ResidualCellKey, Branch<M::Snapshot>> = BTreeMap::new();
    planner.seed_preflight(primed.baseline, primed.root_cell);

    let mut shrunk = Vec::new();
    let mut max_depth_reached = 0usize;

    while !planner.is_done()
        && attempts < total_budget
        && !(config.stop_on_first_failure && hits.first().is_some())
    {
        let plan = planner.plan_wave();
        if plan.slots.is_empty() {
            break;
        }
        let mut outcomes = Vec::with_capacity(plan.slots.len());
        let mut aux_outcomes = Vec::new();

        for aux in plan.aux_jobs {
            let mut shrunk_failure = None;
            let mut shrunk_inputs = None;
            let mut retained_keys = BTreeSet::new();
            if config.auto_shrink {
                let scfg = ShrinkConfig {
                    observation: aux.failure.observed,
                    judging: judging.clone(),
                    ..ShrinkConfig::default()
                };
                if let Ok(rep) = shrink(&clean_checkpoints[0], &aux.failure, world, &scfg) {
                    retained_keys = rep.retained_keys();
                    shrunk_inputs = Some(rep.minimized_inputs);
                    shrunk_failure = Some(rep.failure.clone());
                    shrunk.push(rep);
                }
            }
            aux_outcomes.push(crate::wave::AuxOutcome {
                bucket_signature: aux.bucket_signature,
                discovered_round: aux.discovered_round,
                discovered_slot: aux.discovered_slot,
                emitter: aux.emitter,
                sim_seed: aux.sim_seed,
                original_span_actions: aux.original_span_actions,
                shrunk_failure,
                shrunk_inputs,
                retained_keys,
                cold_reproduced: None,
                trigger_window: None,
            });
        }

        for slot in plan.slots {
            if attempts >= total_budget {
                break;
            }
            let SlotOperation::TreeProbe {
                parent_cell,
                program_prefix,
                action_keys,
                timing_coords,
                spans,
                fault_kinds,
                span_actions,
                step_window,
                run_recovery_screen,
                judge_at_end,
                ..
            } = slot.operation
            else {
                continue;
            };
            attempts += 1;
            let (p_at, p_depth, p_spans, p_lineage) = planner
                .kb
                .archive
                .get(slot.sim_seed, parent_cell)
                .map(|c| {
                    (
                        c.scene.at,
                        c.depth,
                        c.fault_spans,
                        c.lineage_features.clone(),
                    )
                })
                .unwrap_or((ready_at, 0, 0, BTreeSet::new()));
            let baseline = planner.kb.baselines.get(&slot.sim_seed).cloned();
            let cached = if p_depth > 0 {
                branch_cache.get(&parent_cell).filter(|b| b.at() == p_at)
            } else {
                None
            };
            let (out, saved_branches) = execute_tree_slot(
                slot.round,
                slot.slot_id,
                slot.sim_seed,
                parent_cell,
                p_at,
                p_depth,
                p_spans,
                &p_lineage,
                &program_prefix,
                cached,
                &clean_checkpoints,
                world,
                baseline.as_ref(),
                &planner.kb.novelty,
                &judging,
                &config.coverage,
                &config.detector,
                action_keys,
                timing_coords,
                spans,
                fault_kinds,
                span_actions,
                step_window,
                run_recovery_screen,
                judge_at_end,
                config.probe_window,
                config.probe_window,
                &config.ignored_signatures,
                &mut || false,
            )?;
            if out.decided {
                decided += 1;
            }
            if let Some(ref c) = out.child_cell {
                max_depth_reached = max_depth_reached.max(c.depth);
            }
            for f in &out.failures {
                let sig = crate::triage_failure(f).signature;
                if !config.ignored_signatures.contains(&sig) {
                    hits.record(attempts, f);
                    failures.push(f.clone());
                }
            }
            if let Some(pbr) = saved_branches.replayed_parent {
                if p_depth > 0 && !branch_cache.contains_key(&parent_cell) {
                    if branch_cache.len() >= 12 {
                        if let Some(&evict_k) = branch_cache.keys().find(|&&k| k != parent_cell) {
                            branch_cache.remove(&evict_k);
                        }
                    }
                    branch_cache.insert(parent_cell, pbr);
                }
            }
            if let Some((key, br)) = saved_branches.child {
                if key != parent_cell && planner.kb.archive.get(slot.sim_seed, key).is_none() {
                    if branch_cache.len() >= 12 {
                        if let Some(&evict_k) =
                            branch_cache.keys().find(|&&k| k != parent_cell && k != key)
                        {
                            branch_cache.remove(&evict_k);
                        }
                    }
                    branch_cache.insert(key, br);
                }
            }
            outcomes.push(out);
            if config.stop_on_first_failure && hits.first().is_some() {
                break;
            }
        }
        planner.commit_wave(outcomes, aux_outcomes);
    }

    // Drain any final wave shrink jobs if auto_shrink enabled.
    if config.auto_shrink && planner.has_pending_aux() {
        for aux in planner.take_pending_aux() {
            let scfg = ShrinkConfig {
                observation: aux.failure.observed,
                judging: judging.clone(),
                ..ShrinkConfig::default()
            };
            if let Ok(rep) = shrink(&clean_checkpoints[0], &aux.failure, world, &scfg) {
                shrunk.push(rep);
            }
        }
    }

    let outcome = Outcome {
        ready_at,
        probes: Vec::new(),
        unique_features: planner.kb.novelty.unique_divergent_features(),
        links: LinkBook::default(),
        coverage: primed.coverage,
        failures,
        shrunk,
        first_hit: hits.first(),
    };

    Ok(CausalTreeReport {
        outcome,
        probes_run: attempts,
        decided,
        waves_completed: planner.round,
        unique_cells: planner.kb.archive.unique_cells_ever(),
        noops_pruned: planner.kb.total_noops_pruned,
        pre_fork_snaps: planner.kb.total_pre_fork_snaps,
        max_depth_reached,
        boot_wall,
        search_wall: started.elapsed().saturating_sub(boot_wall),
    })
}
