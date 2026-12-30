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
    bandit::{CellMeta, Cells, TargetRole},
    coverage::CoverageConfig,
    faults::FaultKind,
    outcome::Outcome,
    repro::Judging,
    search::{finished_cleanly, Aim, Scene, Search, Shrink},
    signals::{Detector, InterestingEvent},
    triage_failure, Rng, World,
};
use seedbox_branch::{Branch, Error as BranchError, Restore, Run};
use seedbox_driver::driver::FrameFact;
use seedbox_machine::machine::Timestamp;
use std::{
    collections::BTreeSet,
    time::{Duration, Instant},
};

/// Maximum clean-prefix checkpoints lazily cached by [`run_plain`] so probes do
/// not re-simulate `[ready_at, fault_at]` from `ready_at` on every attempt.
const MAX_PLAIN_CHECKPOINTS: usize = 8;
/// Minimum spacing between lazily cached clean checkpoints in [`run_plain`].
const MIN_PLAIN_INTERVAL: Duration = Duration::from_millis(250);

#[derive(Clone, Debug)]
pub struct ScoutConfig {
    pub seed: u64,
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
    pub coverage: CoverageConfig,
    /// How every attempt reaches a verdict. Shrinking and any saved reproducer
    /// re-judge a finding with the same value.
    pub judging: Judging,
}

impl Default for ScoutConfig {
    fn default() -> Self {
        Self {
            judging: Judging {
                ready_timeout: Duration::from_secs(10),
                ..Judging::default()
            },
            seed: 1,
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
            coverage: CoverageConfig::default(),
        }
    }
}

#[derive(Debug)]
pub struct ScoutReport {
    pub outcome: Outcome,
    pub scout_end: Timestamp,
    pub checkpoints_taken: usize,
    pub events_detected: usize,
    pub scout_wall: Duration,
    pub probes_wall: Duration,
}

impl ScoutReport {
    fn new(search: Search, scout_end: Timestamp, scout_wall: Duration) -> Self {
        Self {
            scout_end,
            checkpoints_taken: 0,
            events_detected: 0,
            scout_wall,
            probes_wall: search.started.elapsed().saturating_sub(scout_wall),
            outcome: search.finish(),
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
        config.judging.clone(),
        &config.coverage,
        config.stop_on_first_failure,
        Shrink::first(config.auto_shrink),
    )?;
    let ready_at = search.ready_at;
    let _ = search.prime_clean(&mut run, 0, &booted.pcs)?;
    if search.boot_failed(&mut run)? {
        let scout_wall = search.started.elapsed();
        return Ok(ScoutReport::new(search, run.now(), scout_wall));
    }

    let root = run.save()?;
    let trace_base = root.trace().len();
    search.baseline(run.now(), finished_cleanly(&run));
    drop(run);
    let scout_wall = search.started.elapsed();

    let mut clean: Vec<(Branch<M::Snapshot>, Vec<FrameFact>)> = vec![(root, Vec::new())];
    let plain_interval_ns = u64::try_from(
        config
            .checkpoint_interval
            .max(MIN_PLAIN_INTERVAL)
            .as_nanos(),
    )
    .unwrap_or(u64::MAX)
    .max(1);

    let mut rng = Rng::new(config.seed);
    // The latest moment a fault is placed at, as an offset from `ready_at`.
    let mut last_offset_ns = u64::try_from(config.horizon.as_nanos()).unwrap_or(u64::MAX);
    let mut probe_id = 0;
    while probe_id < config.max_probes && !config.faults.is_empty() {
        let started = Instant::now();
        let offset = Duration::from_nanos(rng.range_u64(0, last_offset_ns));
        let fault_at = add_duration(ready_at, offset);
        // Run to the fault before choosing it, so the machines and connections
        // it is made from are the ones there when it lands. Restore from the
        // nearest lazily cached clean checkpoint and cache new grid points
        // along the unfaulted prefix as probes reach them.
        let cp_idx = clean
            .iter()
            .rposition(|(branch, _)| branch.at() <= fault_at)
            .unwrap_or(0);
        let mut branch_run = clean[cp_idx].0.restore(world)?;
        let mut prefix_frames = clean[cp_idx].1.clone();
        while branch_run.finished().is_none() && branch_run.now() < fault_at {
            if clean.len() < MAX_PLAIN_CHECKPOINTS {
                let elapsed_ns = branch_run
                    .now()
                    .as_nanos()
                    .saturating_sub(ready_at.as_nanos());
                let next_grid = Timestamp::from_nanos(ready_at.as_nanos().saturating_add(
                    (elapsed_ns / plain_interval_ns + 1).saturating_mul(plain_interval_ns),
                ));
                if next_grid < fault_at && clean.iter().all(|(b, _)| b.at() != next_grid) {
                    let _ = branch_run.advance(next_grid)?;
                    if branch_run.finished().is_none() {
                        prefix_frames.extend(branch_run.take_frames());
                        if let Ok(cp) = branch_run.save() {
                            let pos = clean.partition_point(|(b, _)| b.at() < cp.at());
                            if clean.get(pos).is_none_or(|(b, _)| b.at() != cp.at()) {
                                clean.insert(pos, (cp, prefix_frames.clone()));
                            }
                        }
                    }
                    continue;
                }
            }
            let _ = branch_run.advance(fault_at)?;
        }
        if branch_run.finished().is_some() {
            // The workload ends before the horizon, and a fault placed after
            // its end is never injected. This run had no fault in it, so it is
            // the rest of the clean walk: record how that came out, and place
            // every later fault before this end.
            let failure = search.judging.detect(&mut branch_run)?.0;
            let baseline = &mut search.probes[0].verdict;
            baseline.until = branch_run.now();
            baseline.decided |= failure.is_some() || finished_cleanly(&branch_run);
            baseline.failure = (failure.as_ref())
                .map(|f| triage_failure(f).signature)
                .or(baseline.failure.take());
            search.clean_code(&mut branch_run)?;
            let _ = search.prime_clean(&mut branch_run, trace_base, &[])?;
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
            let (kind, span) =
                scene.any_fault(&config.faults, target, fault_at, duration, &id, &mut rng)?;
            Some((target, kind, span))
        });
        let Some((target, kind, span)) = fault else {
            continue;
        };
        let fault_label = span.label.clone();
        branch_run.extend_pending(span.into_inputs())?;
        let _ = branch_run.advance(add_duration(fault_at, config.probe_window))?;
        let judged = search.judge_with_context(
            &mut branch_run,
            trace_base,
            BTreeSet::new(),
            prefix_frames,
            Some(&scene.footprint),
        )?;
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
        search.record(aim, judged, &clean[0].0, world);
        if search.done() {
            break;
        }
    }

    Ok(ScoutReport {
        checkpoints_taken: clean.len(),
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
        config.judging.clone(),
        &config.coverage,
        config.stop_on_first_failure,
        Shrink::first(config.auto_shrink),
    )?;
    if search.boot_failed(&mut run)? {
        let scout_wall = search.started.elapsed();
        return Ok(ScoutReport::new(search, run.now(), scout_wall));
    }
    let mut walk = search.walk(
        run,
        config.horizon,
        config.checkpoint_interval,
        &config.detector,
    )?;
    let lead_ns = u64::try_from(config.lead_time.as_nanos()).unwrap_or(50_000_000);
    let max_lead_ns = if config.reallocate {
        lead_ns.saturating_mul(2)
    } else {
        lead_ns
    };
    if config.reallocate {
        walk.prune_for_window(
            Duration::from_nanos(max_lead_ns),
            Duration::from_nanos(lead_ns.saturating_mul(2)),
        );
    } else {
        walk.prune_for_events(Duration::from_nanos(max_lead_ns));
    }
    let scout_wall = search.started.elapsed();

    let mut rng = Rng::new(config.seed);
    let mut cells = if config.reallocate {
        let mut items = Vec::with_capacity(walk.events.len() * config.faults.len());
        for (event_idx, event) in walk.events.iter().enumerate() {
            for &kind in &config.faults {
                items.push((
                    (event_idx, kind),
                    CellMeta {
                        event_id: event_idx,
                        template: event.reason.clone(),
                        fault: Some(kind),
                        exact: event.exact,
                        has_machine: event.machine.is_some(),
                    },
                ));
            }
        }
        Cells::with_meta(items, lead_ns, walk.max_peers >= 2, &mut rng)
    } else {
        let mut pairs = Vec::new();
        for event in 0..walk.events.len() {
            pairs.extend(config.faults.iter().map(|&kind| (event, kind)));
        }
        Cells::new(pairs, lead_ns, config.max_probes, &mut rng)
    };

    let mut probe_id = 0;
    while probe_id < config.max_probes && !search.done() {
        let chosen = if config.reallocate {
            cells.choose_factorized(&mut rng)
        } else {
            Some((
                probe_id,
                -(lead_ns.min(i64::MAX as u64) as i64),
                TargetRole::EventSelf,
            ))
        };
        let Some((cell, offset_ns, role, (event_idx, kind))) =
            chosen.and_then(|(c, off, role)| Some((c, off, role, cells.get(c)?)))
        else {
            break;
        };
        if kind.min_peers() > walk.max_peers {
            cells.remove(cell);
            continue;
        }
        let event = walk.events[event_idx].clone();
        let mut back = if config.reallocate {
            walk.rewind_for_event_offset(&event, offset_ns, max_lead_ns, world)?
        } else {
            walk.rewind_for_event(&event, kind, lead_ns, max_lead_ns, world)?
        };
        if back.run.finished().is_some() {
            cells.remove(cell);
            continue;
        }
        let made = back
            .scene
            .target_for_role(event.machine, role, &mut rng)
            .and_then(|target| {
                let (id, duration) = (format!("s{probe_id}"), config.fault_duration);
                let span = back
                    .scene
                    .fault(kind, target, back.at, duration, &id, &mut rng)?;
                Some((target, span))
            });
        // A pair whose fault cannot be made here does not count as a probe.
        let Some((target, span)) = made else {
            cells.remove(cell);
            continue;
        };
        probe_id += 1;
        let fault_label = span.label.clone();
        back.run.extend_pending(span.into_inputs())?;
        let _ = back
            .run
            .advance(add_duration(back.at, config.probe_window))?;
        let judged = search.judge_with_parent(
            &mut back.run,
            back.trace_base,
            BTreeSet::new(),
            Some(&back.scene.footprint),
        )?;
        let aim = back.aim(0, 1, &event, (target, kind), fault_label);
        // The branch has to go before shrinking or the next rewind, so workers park.
        drop(back);

        if config.reallocate {
            cells.credit_factorized(
                cell,
                role,
                offset_ns,
                &judged.scored.guided.score,
                judged.failure.as_ref(),
                &mut search.seen_signatures,
            );
        } else {
            cells.credit(
                cell,
                &judged.scored.guided.score,
                judged.failure.as_ref(),
                &mut search.seen_signatures,
                lead_ns,
            );
        }
        search.record(aim, judged, &walk.checkpoints[0], world);
    }

    Ok(ScoutReport {
        checkpoints_taken: walk.checkpoints_taken,
        events_detected: walk.events.len(),
        ..ScoutReport::new(search, walk.end, scout_wall)
    })
}
