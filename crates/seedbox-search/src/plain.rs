//! Unguided uniform random baseline (`plain`) — used both as a standalone
//! subcommand and as the 10–15% unbiased hedge emitter inside `hunt`.
use crate::{
    add_duration,
    causal::FaultInteraction,
    coverage::CoverageConfig,
    faults::{FaultKind, FaultSpan},
    knowledge::CounterfactualScore,
    outcome::Outcome,
    repro::Judging,
    search::{finished_cleanly, Aim, Scene, Search, Shrink},
    signals::{extract_features, InterestingEvent},
    triage_failure,
    wave::{EmitterKind, SlotOutcome},
    Observation, Rng, World,
};
use seedbox_branch::{Branch, Error as BranchError, Restore, Run};
use seedbox_driver::driver::MachineId;
use seedbox_machine::machine::Timestamp;
use std::{
    collections::BTreeSet,
    time::{Duration, Instant},
};

#[derive(Clone, Debug)]
pub struct PlainConfig {
    pub seed: u64,
    pub horizon: Duration,
    pub fault_duration: Duration,
    pub probe_window: Duration,
    pub max_probes: usize,
    pub faults: Vec<FaultKind>,
    pub stop_on_first_failure: bool,
    pub auto_shrink: bool,
    pub coverage: CoverageConfig,
    pub judging: Judging,
}

impl Default for PlainConfig {
    fn default() -> Self {
        Self {
            judging: Judging {
                ready_timeout: Duration::from_secs(10),
                ..Judging::default()
            },
            seed: 1,
            horizon: Duration::from_secs(10),
            fault_duration: Duration::from_millis(500),
            probe_window: Duration::from_secs(3),
            max_probes: 24,
            faults: FaultKind::clean_db(),
            stop_on_first_failure: true,
            auto_shrink: true,
            coverage: CoverageConfig::default(),
        }
    }
}

#[derive(Debug)]
pub struct PlainReport {
    pub outcome: Outcome,
    pub scout_end: Timestamp,
    pub checkpoints_taken: usize,
    pub scout_wall: Duration,
    pub probes_wall: Duration,
}

impl PlainReport {
    fn new(search: Search, scout_end: Timestamp, scout_wall: Duration) -> Self {
        Self {
            scout_end,
            checkpoints_taken: 1,
            scout_wall,
            probes_wall: search.started.elapsed().saturating_sub(scout_wall),
            outcome: search.finish(),
        }
    }
}

/// Run an informed plain baseline starting from a single post-ready checkpoint.
pub fn run_plain<M: World>(
    mut run: Run<M>,
    world: &mut impl Restore<M>,
    config: &PlainConfig,
) -> Result<PlainReport, BranchError<M::Error>> {
    let (mut search, booted) = Search::boot(
        &mut run,
        config.judging.clone(),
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
    search.clean_links(&mut run);
    if search.boot_failed(&mut run)? {
        let scout_wall = search.started.elapsed();
        return Ok(PlainReport::new(search, run.now(), scout_wall));
    }

    let root = run.save()?;
    let trace_base = root.trace().len();
    let horizon_at = add_duration(ready_at, config.horizon);
    // Capture sparse clean checkpoints along the clean baseline walk so probes
    // restore the nearest prefix <= fault_at instead of re-advancing from boot.
    let mut clean_cps: Vec<Branch<M::Snapshot>> = vec![root];
    let cp_step = (config.horizon / 5).max(Duration::from_millis(500));
    let mut next_cp = add_duration(ready_at, cp_step).min(horizon_at);
    let mut baseline_failed = false;
    while run.finished().is_none() && run.now() < horizon_at {
        let stop = run.advance(next_cp)?;
        if let Some(failure) = search.judging.detect(&mut run)?.0 {
            search.baseline_failure(failure);
            baseline_failed = true;
            break;
        }
        if matches!(stop, seedbox_branch::Stop::Finished(_)) || run.now() >= horizon_at {
            break;
        }
        if clean_cps.len() < 6 {
            if let Ok(cp) = run.save() {
                clean_cps.push(cp);
            }
        }
        next_cp = add_duration(run.now(), cp_step).min(horizon_at);
    }
    if !baseline_failed {
        if let Some(failure) = search.judging.detect(&mut run)?.0 {
            search.baseline_failure(failure);
        }
    }
    let scout_end = run.now();
    let baseline_decided = !search.failures.is_empty() || finished_cleanly(&run);
    search.baseline(scout_end, baseline_decided);
    search.clean_code(&mut run)?;
    search.clean_links(&mut run);
    drop(run);
    let scout_wall = search.started.elapsed();

    let mut rng = Rng::new(config.seed);
    let clean_span = scout_end.as_nanos().saturating_sub(ready_at.as_nanos());
    let mut last_offset_ns = u64::try_from(config.horizon.as_nanos())
        .unwrap_or(u64::MAX)
        .min(clean_span.saturating_sub(1))
        .max(1);
    let mut probe_id = 0;
    while probe_id < config.max_probes && !config.faults.is_empty() && !search.done() {
        let started = Instant::now();
        let offset = Duration::from_nanos(rng.range_u64(0, last_offset_ns));
        let fault_at = add_duration(ready_at, offset);
        let anchor_cp = clean_cps
            .iter()
            .rev()
            .find(|cp| cp.at() <= fault_at)
            .unwrap_or(&clean_cps[0]);
        let mut branch_run = anchor_cp.restore(world)?;
        if branch_run.now() < fault_at {
            let _ = branch_run.advance(fault_at)?;
        }
        if branch_run.finished().is_some() {
            let failure = search.judging.detect(&mut branch_run)?.0;
            let baseline = &mut search.probes[0].verdict;
            baseline.until = branch_run.now();
            baseline.decided |= failure.is_some() || finished_cleanly(&branch_run);
            baseline.failure = (failure.as_ref())
                .map(|f| triage_failure(f).signature)
                .or(baseline.failure.take());
            search.clean_code(&mut branch_run)?;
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
            let (kind, span) = scene.any_fault(
                &config.faults,
                target,
                fault_at,
                config.fault_duration,
                &id,
                &mut rng,
            )?;
            Some((target, kind, span))
        });
        let Some((target, kind, span)) = fault else {
            continue;
        };
        let fault_label = span.label.clone();
        branch_run.extend_pending(span.into_inputs())?;
        let _ = branch_run.advance(add_duration(fault_at, config.probe_window))?;
        let judged = search.judge(&mut branch_run, trace_base, BTreeSet::new())?;
        drop(branch_run);

        let aim = Aim {
            parent: 0,
            depth: 1,
            event: InterestingEvent {
                at: fault_at,
                machine: Some(target),
                reason: "plain".into(),
                exact: true,
            },
            rewind_to: fault_at,
            faults: vec![(target, kind)],
            fault_label,
            started,
        };
        search.record(aim, judged, &clean_cps[0], world);
        if search.done() {
            break;
        }
    }

    Ok(PlainReport::new(
        search,
        add_duration(ready_at, config.horizon),
        scout_wall,
    ))
}

/// Execute one `SlotOperation::PlainProbe` inside a cooperative `hunt` wave.
#[allow(clippy::too_many_arguments, clippy::type_complexity)]
pub(crate) fn execute_plain_slot<M: World>(
    round: usize,
    slot_id: usize,
    sim_seed: u64,
    checkpoints: &[Branch<M::Snapshot>],
    world: &mut impl Restore<M>,
    judging: &Judging,
    fault_at: Timestamp,
    _target: MachineId,
    kind: FaultKind,
    span: FaultSpan,
    probe_window: Duration,
) -> Result<(SlotOutcome, Option<Branch<M::Snapshot>>), BranchError<M::Error>> {
    let started = Instant::now();
    let anchor = checkpoints
        .iter()
        .rev()
        .find(|cp| cp.at() <= fault_at)
        .unwrap_or(&checkpoints[0]);
    let anchor_at = anchor.at();
    let mut run = anchor.restore(world)?;
    let mut clean_advance_cp = None;
    if run.now() < fault_at {
        let _ = run.advance(fault_at)?;
        if run.finished().is_none()
            && checkpoints.len() < 8
            && run.now().as_nanos().saturating_sub(anchor_at.as_nanos()) >= 1_500_000_000
        {
            clean_advance_cp = run.save().ok();
        }
    }
    if run.finished().is_some() {
        let failures = judging.detect_all(&mut run)?.0;
        let decided = !failures.is_empty() || finished_cleanly(&run);
        drop(run);
        return Ok((
            SlotOutcome {
                round,
                slot_id,
                sim_seed,
                emitter: EmitterKind::Plain,
                parent_cell: None,
                action_keys: Vec::new(),
                timing_coords: Vec::new(),
                fault_kinds: vec![kind],
                span_actions: Vec::new(),
                decided,
                interaction: FaultInteraction::default(),
                score: CounterfactualScore::default(),
                child_cell: None,
                failures,
                primed_baseline: None,
                previewed_modes: Vec::new(),
                previewed_count: 0,
                previewed_epoch_key: None,
                calibrated_boot_flushes: None,
                wall_ms: started.elapsed().as_secs_f64() * 1e3,
            },
            clean_advance_cp,
        ));
    }
    let before_pairs = run.barrier(|b| b.network_pair_counts())?;
    let before_layers = run.barrier(|b| b.layer_match_counts())?;
    let before_fp = run.barrier(|b| b.world_footprint()).ok();
    let trace_before = run.trace().len();

    run.extend_pending(span.into_inputs())?;
    let until = add_duration(fault_at, probe_window);
    let _ = run.advance(until)?;
    let obs = Observation {
        until: run.now(),
        judged: judging.judge_unfinished(&mut run)?,
    };
    let failures = judging.detect_all_at(&mut run, obs)?.0;
    let decided = !failures.is_empty() || finished_cleanly(&run);
    let after_pairs = run.barrier(|b| b.network_pair_counts())?;
    let after_layers = run.barrier(|b| b.layer_match_counts())?;
    let after_fp = run.barrier(|b| b.world_footprint()).ok();
    let interaction = FaultInteraction::evaluate(
        &[kind],
        &before_pairs,
        &after_pairs,
        &before_layers,
        &after_layers,
        before_fp.as_ref(),
        after_fp.as_ref(),
        trace_before,
        run.trace(),
    );
    drop(run);

    Ok((
        SlotOutcome {
            round,
            slot_id,
            sim_seed,
            emitter: EmitterKind::Plain,
            parent_cell: None,
            action_keys: Vec::new(),
            timing_coords: Vec::new(),
            fault_kinds: vec![kind],
            span_actions: Vec::new(),
            decided,
            interaction,
            score: CounterfactualScore::default(),
            child_cell: None,
            failures,
            primed_baseline: None,
            previewed_modes: Vec::new(),
            previewed_count: 0,
            previewed_epoch_key: None,
            calibrated_boot_flushes: None,
            wall_ms: started.elapsed().as_secs_f64() * 1e3,
        },
        clean_advance_cp,
    ))
}
