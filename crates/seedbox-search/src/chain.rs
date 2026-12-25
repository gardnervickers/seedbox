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
    bandit::Cells,
    coverage::{add_bursts, CoverageConfig, CoverageTracker},
    faults::FaultKind,
    first_hit::FirstHit,
    general_oracles::{CleanBaseline, GeneralOracleConfig},
    repro::Judging,
    search::{ProbeRecord, Scene, Search, Shrink, Walk, World},
    shrink::ShrinkReport,
    signals::{Detector, InterestingEvent},
    triage_failure, Failure, Rng,
};
use seedbox_branch::{Branch, Error as BranchError, Input, Restore, Run, Stop};
use seedbox_driver::driver::MachineId;
use seedbox_machine::machine::Timestamp;
use std::{collections::BTreeSet, time::Duration};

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
    pub coverage: CoverageConfig,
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
            coverage: CoverageConfig::default(),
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

#[derive(Debug)]
pub struct ChainReport {
    pub ready_at: Timestamp,
    pub stage0_events: usize,
    pub stage1_screened: usize,
    pub stage1_promoted: usize,
    pub stage2_probes: usize,
    pub decided_probes: usize,
    pub unique_features: usize,
    pub coverage: CoverageTracker,
    pub probes: Vec<ProbeRecord>,
    pub failures: Vec<Failure>,
    pub shrunk: Vec<ShrinkReport>,
    pub total_wall: Duration,
    pub first_hit: Option<FirstHit>,
}

/// A healthy branch with one fault in it, for Stage 2 to go back into.
struct PromotedRoot<S> {
    recovery: Walk<S>,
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

/// Half the time the event's own machine if fault #1 hit it too (a same-node
/// recovery race), and mostly another one otherwise (a cascading fault).
fn pick_stage2_target(
    preferred: Option<MachineId>,
    fault1_target: MachineId,
    scene: &Scene,
    rng: &mut Rng,
) -> Option<MachineId> {
    if scene.running.is_empty() {
        return None;
    }
    if let Some(m) = preferred.filter(|m| scene.running.contains(m)) {
        if m != fault1_target || rng.chance(1, 2) {
            return Some(m);
        }
    }
    let others: Vec<MachineId> = scene
        .running
        .iter()
        .copied()
        .filter(|&m| m != fault1_target)
        .collect();
    if !others.is_empty() && rng.chance(2, 3) {
        return Some(others[rng.range_usize(others.len())]);
    }
    scene.any(rng)
}

impl ChainReport {
    fn new(search: Search) -> Self {
        Self {
            ready_at: search.ready_at,
            stage0_events: 0,
            stage1_screened: 0,
            stage1_promoted: 0,
            stage2_probes: 0,
            decided_probes: search.decided,
            unique_features: search.novelty.unique_features(),
            first_hit: search.first_hit(),
            total_wall: search.started.elapsed(),
            coverage: search.coverage,
            probes: search.probes,
            failures: search.failures,
            shrunk: search.shrunk,
        }
    }
}

/// Execute Depth-2+ Look-Back Tree Search from a freshly booted `run`.
pub fn run_chain<M: World>(
    mut run: Run<M>,
    world: &mut impl Restore<M>,
    config: &ChainConfig,
) -> Result<ChainReport, BranchError<M::Error>> {
    let (mut search, _) = Search::boot(
        &mut run,
        config.judging(),
        &config.coverage,
        config.stop_on_first_failure,
        Shrink::first(config.auto_shrink),
    )?;
    if search.boot_failed(&mut run)? {
        return Ok(ChainReport::new(search));
    }
    // Stage 0: clean scout with sparse checkpoints.
    let clean = search.walk(
        run,
        config.horizon,
        config.checkpoint_interval,
        &config.detector,
    )?;
    let clean_pcs = search.coverage.seen().clone();
    let root = &clean.checkpoints[0];

    let mut rng = Rng::new(config.seed);
    let lead_ns = u64::try_from(config.lead_time.as_nanos()).unwrap_or(30_000_000);

    // Stage 1: Depth-1 Look-Back + Empty-Suffix Health Screen.
    let mut pairs = Vec::new();
    for event in 0..clean.events.len() {
        pairs.extend(config.faults.iter().map(|&kind| (event, kind)));
    }
    rng.shuffle(&mut pairs);
    let mut promoted: Vec<PromotedRoot<M::Snapshot>> = Vec::new();
    let mut stage1_screened = 0usize;
    for (pair, &(event, kind)) in pairs.iter().enumerate() {
        // Count the roots screened, not the pairs looked at: a pair whose fault
        // cannot be made here screens nothing.
        if stage1_screened >= config.stage1_candidates || search.done() {
            break;
        }
        let event = &clean.events[event];
        let mut back = clean.rewind(event, lead_ns, world)?;
        let Some(target) = back.scene.target(event.machine, &mut rng) else {
            continue;
        };
        let (id, duration) = (format!("c1-{pair}"), config.fault_duration);
        let Some(span) = back
            .scene
            .fault(kind, target, back.at, duration, &id, &mut rng)
        else {
            continue;
        };
        let fault1_label = span.label.clone();
        let fault1_rest = span.middle.iter().chain(&span.end).cloned().collect();
        // When the generated fault actually heals, which is not the duration it
        // was asked for: watching from the nominal end can skip the whole
        // recovery of a fault that finished early, and can start before a
        // crash-recovery span's final reboot.
        let healed_at = span.ends_at();
        back.run.extend_pending(span.into_inputs())?;
        stage1_screened += 1;

        // Advance through fault #1 + recovery window, saving sparse post-fault checkpoints.
        let recovery_end = add_duration(healed_at, config.recovery_window);
        // Start saving post-fault checkpoints once the fault has had a moment to
        // bite. The guard is capped at one checkpoint interval: a workload whose
        // entire recovery window is shorter than a fixed guard would otherwise
        // never save one, leaving Stage 2 nothing to rewind into.
        let settle_before_saving = config.checkpoint_interval.min(Duration::from_millis(50));
        let save_from = add_duration(back.at, settle_before_saving);
        let mut checkpoints: Vec<Branch<M::Snapshot>> = Vec::new();
        let mut recovery_pcs = BTreeSet::new();
        let mut bursts: Vec<InterestingEvent> = Vec::new();
        let run = &mut back.run;
        while run.finished().is_none() && run.now() < recovery_end {
            let mut next = add_duration(run.now(), config.checkpoint_interval).min(recovery_end);
            // A burst can follow the heal at once, and is only worth finding
            // with a checkpoint before it.
            if config.coverage.burst_threshold > 0 && run.now() < healed_at {
                next = next.min(healed_at);
            }
            let stop = run.advance(next)?;
            bursts.extend(search.coverage.observe_recovery(
                run.take_coverage()?,
                healed_at,
                &clean_pcs,
                &mut recovery_pcs,
            ));
            if search.judging.detect(run)?.0.is_some() || matches!(stop, Stop::Finished(_)) {
                break;
            }
            if run.now() >= save_from && run.now() < recovery_end {
                // Ignore store-full during speculative Stage-1 saves; we keep what fits.
                checkpoints.extend(run.save().ok());
            }
        }

        // Capture post-fault trace prefix for Stage-2 event detection BEFORE screening.
        // Stage-2 events are the ones the recovery produces, so look from the
        // point fault #1 heals rather than from a fixed offset that can land
        // after the whole recovery window on a short workload.
        let mut events = recovery_detector(&config.detector, healed_at.as_nanos())
            .detect(run.trace(), back.trace_base);
        add_bursts(&mut events, bursts);

        // Empty-suffix health screen: run to probe_window with NO further faults!
        // The recovery walk above can already have passed that point.
        let screen_until = add_duration(back.at, config.probe_window);
        if run.finished().is_none() && run.now() < screen_until {
            let _ = run.advance(screen_until)?;
        }
        let judged = search.judge(run, back.trace_base, recovery_pcs)?;
        let end = run.now();
        let (program, trace) = back.run.into_parts();

        let probe = ProbeRecord {
            depth: 1,
            event: event.clone(),
            rewind_to: back.at,
            fault_label: fault1_label.clone(),
            decided: judged.decided,
            failed: judged.failure.is_some(),
            brand_new_features: judged.score.brand_new,
            elapsed: back.started.elapsed(),
        };
        if let Some(failure) = &judged.failure {
            let signature = triage_failure(failure).signature;
            search.seen_signatures.insert(signature);
        }
        // Do NOT promote a broken depth-1 root to Stage 2! Only healthy ones
        // with at least one post-fault checkpoint and event.
        let healthy = judged.failure.is_none();
        search.record(probe, judged.failure, root, world);
        if healthy && !checkpoints.is_empty() && !events.is_empty() {
            promoted.push(PromotedRoot {
                recovery: Walk {
                    checkpoints,
                    program,
                    trace,
                    events,
                    end,
                },
                fault1_target: target,
                fault1_label,
                fault1_rest,
                novelty_score: judged.score.score + (judged.score.brand_new as f64),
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

    // Stage 2: Online UCB1 look-back into post-fault recovery events of healthy Stage-1 roots!
    let mut stage2_run = 0usize;
    if !search.done() {
        let mut aims = Vec::new();
        for (root, from) in promoted.iter().enumerate() {
            for event in 0..from.recovery.events.len() {
                aims.extend(config.faults.iter().map(|&kind| (root, event, kind)));
            }
        }
        let mut cells = Cells::new(aims, lead_ns, config.stage2_probes, &mut rng);
        while stage2_run < config.stage2_probes && !search.done() {
            let Some((cell, lead_ns)) = cells.choose(stage2_run, &mut rng) else {
                break;
            };
            let Some((from, event, kind)) = cells.get(cell) else {
                break;
            };
            let from = &promoted[from];
            let event = &from.recovery.events[event];
            let mut back = from.recovery.rewind(event, lead_ns, world)?;
            let target =
                pick_stage2_target(event.machine, from.fault1_target, &back.scene, &mut rng);
            let span = target.and_then(|target| {
                let (id, duration) = (format!("c2-{stage2_run}"), config.fault_duration);
                back.scene
                    .fault(kind, target, back.at, duration, &id, &mut rng)
            });
            let Some(span) = span else {
                cells.remove(cell);
                continue;
            };
            let fault_label = format!("{} -> {}", from.fault1_label, span.label);
            let mut next_inputs = span.into_inputs();
            // A rewind drops the inputs after it. If fault #1 had not finished
            // there, schedule the rest of it again: its last input alone does
            // not end every fault, since a crash-disk span reboots the machine
            // before it heals the disk mode.
            let rest = from.fault1_rest.iter().filter(|i| i.at > back.at);
            next_inputs.extend(rest.cloned());
            back.run.extend_pending(next_inputs)?;
            stage2_run += 1;

            let _ = back
                .run
                .advance(add_duration(back.at, config.probe_window))?;
            let judged = search.judge(&mut back.run, back.trace_base, BTreeSet::new())?;
            drop(back.run);

            cells.credit(
                cell,
                &judged.score,
                judged.failure.as_ref(),
                &mut search.seen_signatures,
                lead_ns,
            );
            let probe = ProbeRecord {
                depth: 2,
                event: event.clone(),
                rewind_to: back.at,
                fault_label,
                decided: judged.decided,
                failed: judged.failure.is_some(),
                brand_new_features: judged.score.brand_new,
                elapsed: back.started.elapsed(),
            };
            search.record(probe, judged.failure, root, world);
        }
    }

    Ok(ChainReport {
        stage0_events: clean.events.len(),
        stage1_screened,
        stage1_promoted: promoted.len(),
        stage2_probes: stage2_run,
        ..ChainReport::new(search)
    })
}
