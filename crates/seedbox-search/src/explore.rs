//! Novelty-guided multiverse tree search over [`seedbox_branch`].
//!
//! Maintains a bounded frontier of saved [`Branch`]es scored by purely
//! observational novelty ([`Novelty`]). Each step drops the previous run so
//! restoring the chosen frontier branch rewinds the parked PV workers in place,
//! applies 1–2 faults on running target machines, advances a step window,
//! scores new features, and optionally saves a child branch (evicting cold
//! non-root branches automatically if the snapshot store hits its byte cap).
use crate::{
    add_duration,
    bandit::FaultBandit,
    coverage::{CoverageConfig, CoverageStep, CoverageTracker},
    faults::{all_service_targets, build_fault_with_connections, running_targets, FaultKind},
    general_oracles::{CleanBaseline, GeneralOracleConfig},
    repro::Judging,
    shrink::{shrink, ShrinkConfig, ShrinkReport},
    signals::{extract_features, extract_metrics, Novelty, NoveltyScore},
    triage_failure, Failure, FailureClass, Observation, Rng,
};
use seedbox_branch::{Branch, Error as BranchError, Restore, Run};
use seedbox_machine::machine::{Machine, Timestamp};
use std::time::{Duration, Instant};

#[derive(Clone, Debug)]
pub struct ExploreConfig {
    pub seed: u64,
    pub ready_timeout: Duration,
    /// Maximum number of branch steps to evaluate.
    pub budget: usize,
    /// Maximum depth (fault steps) from the post-boot root.
    pub max_depth: usize,
    /// Maximum number of branches retained in the frontier at once.
    pub max_frontier: usize,
    /// Simulated time advanced per tree step.
    pub step_window: Duration,
    /// Fault duration range `[min, max]` for generated faults.
    pub fault_duration_min: Duration,
    pub fault_duration_max: Duration,
    /// Maximum faults injected per step (1..=max_faults_per_step).
    pub max_faults_per_step: usize,
    pub faults: Vec<FaultKind>,
    pub stop_on_first_failure: bool,
    /// Automatically minimize discovered failures using in-place rewind.
    pub auto_shrink: bool,
    /// Optional host breakpoint for periodic [`Run::judge`] liveness checks.
    pub finish_break: Option<String>,
    pub judge_every: usize,
    pub judge_settle: Duration,
    /// Simulated time the `finish_break` judge waits for a verdict. This is the
    /// patience a saved finding is re-judged with, so it is the campaign's
    /// patience and nothing else.
    pub judge_patience: Duration,
    /// Extra simulated time a judged step advances when there is **no**
    /// `finish_break` to judge at. Without a breakpoint there is no verdict to
    /// wait for, only more world to run, so this is a separate window rather
    /// than the judge's patience.
    pub no_break_window: Duration,
    pub general_oracles: GeneralOracleConfig,
    pub baseline: Option<CleanBaseline>,
    pub coverage: CoverageConfig,
}

impl Default for ExploreConfig {
    fn default() -> Self {
        Self {
            seed: 1,
            ready_timeout: Duration::from_secs(10),
            budget: 32,
            max_depth: 5,
            max_frontier: 12,
            step_window: Duration::from_secs(2),
            fault_duration_min: Duration::from_millis(200),
            fault_duration_max: Duration::from_millis(1200),
            max_faults_per_step: 2,
            faults: FaultKind::standard(),
            stop_on_first_failure: true,
            auto_shrink: true,
            finish_break: None,
            judge_every: 4,
            judge_settle: Duration::from_millis(200),
            judge_patience: Duration::from_secs(5),
            no_break_window: Duration::from_secs(5),
            general_oracles: GeneralOracleConfig::default(),
            baseline: None,
            coverage: CoverageConfig::default(),
        }
    }
}

impl ExploreConfig {
    /// How this arm reaches a verdict, so shrinking and any saved reproducer
    /// re-judge a finding exactly the way the step that found it did.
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

struct Node<S> {
    branch: Branch<S>,
    rank: Rank,
}

/// What decides whether a frontier state is stepped from again.
#[derive(Clone, Copy, Debug)]
struct Rank {
    depth: usize,
    score: f64,
    visits: u32,
}

impl Rank {
    fn new(depth: usize, score: f64) -> Self {
        Self {
            depth,
            score,
            visits: 0,
        }
    }

    /// Move the score halfway to what a step from this state newly reached. The
    /// first state to reach new behaviour scores in the hundreds, so without this
    /// one that leads nowhere is chosen for the rest of the budget. Features seen
    /// before do not count, or a verbose state would live on repeating them.
    fn credit(&mut self, found: &NoveltyScore) {
        self.score = (self.score + found.score - found.repeated) / 2.0;
    }
}

#[derive(Debug)]
pub struct ExploreReport {
    pub ready_at: Timestamp,
    pub steps_run: usize,
    pub decided_branches: usize,
    /// Steps that produced a failure, which is not the same as the number of
    /// findings: one step can produce one finding, and the boot itself counts
    /// as a step when it fails on its own.
    pub failed_steps: usize,
    pub branches_saved: usize,
    pub branches_evicted: usize,
    pub unique_features: usize,
    pub coverage: CoverageTracker,
    pub max_depth_reached: usize,
    pub failures: Vec<Failure>,
    pub shrunk: Vec<ShrinkReport>,
    pub boot_wall: Duration,
    pub search_wall: Duration,
    /// Step index (0 = boot/warmup, 1..=budget = search step) when the first
    /// genuine (non-expected-EIO) failure was detected.
    pub first_hit_step: Option<usize>,
    /// Elapsed wall time from start of boot to detection of the first genuine
    /// failure, stamped *before* post-hit shrinking runs.
    pub first_hit_wall: Option<Duration>,
}

fn record_first_hit(
    first_hit_step: &mut Option<usize>,
    first_hit_wall: &mut Option<Duration>,
    step: usize,
    elapsed: Duration,
    failure: &Failure,
) {
    if first_hit_wall.is_none()
        && triage_failure(failure).class != FailureClass::ExpectedFailStopOnEio
    {
        *first_hit_step = Some(step);
        *first_hit_wall = Some(elapsed);
    }
}

fn is_store_full<E: std::fmt::Display>(err: &BranchError<E>) -> bool {
    let text = err.to_string().to_ascii_lowercase();
    text.contains("quota") || text.contains("store is full") || text.contains("snapshot store")
}

/// Select the highest-priority frontier node using novelty + exploration bonus.
fn pick_node(frontier: impl IntoIterator<Item = Rank>, max_depth: usize, rng: &mut Rng) -> usize {
    let mut best_idx = 0;
    let mut best_val = f64::NEG_INFINITY;
    for (idx, node) in frontier.into_iter().enumerate() {
        if node.depth >= max_depth {
            continue;
        }
        let jitter = (rng.next_u64() & 0xffff) as f64 / 65536.0 * 0.25;
        let val = (node.score + 1.0) / (1.0 + f64::from(node.visits)) + jitter;
        if val > best_val {
            best_val = val;
            best_idx = idx;
        }
    }
    best_idx
}

/// Drop the lowest-priority non-root frontier node to free CoW pages.
fn evict_coldest<S>(frontier: &mut Vec<Node<S>>) -> bool {
    if frontier.len() <= 1 {
        return false;
    }
    let mut worst_idx = 1;
    let mut worst_val = f64::INFINITY;
    for (idx, node) in frontier.iter().enumerate().skip(1) {
        let val = (node.rank.score + 0.5) / (1.0 + f64::from(node.rank.visits));
        if val < worst_val {
            worst_val = val;
            worst_idx = idx;
        }
    }
    frontier.swap_remove(worst_idx);
    true
}

/// Run novelty-guided multiverse tree search starting from a freshly booted `run`.
pub fn explore<M>(
    mut run: Run<M>,
    world: &mut impl Restore<M>,
    config: &ExploreConfig,
) -> Result<ExploreReport, BranchError<M::Error>>
where
    M: Machine + Send + 'static,
    M::Context: 'static,
    M::Error: Send + 'static,
    M::Error: std::fmt::Display,
{
    let boot_start = Instant::now();
    // Every branch restores from this boot, so its own `ready` mark is theirs.
    let mut judging = config.judging();
    let (readiness, ready) = judging.acquire_ready(&mut run)?;
    judging.ready = ready;
    // A boot that cannot be measured is refused, but only once nothing
    // independent has already decided it: a failed oracle, a broken property or
    // an unhealthy service is a finding whether or not the cluster came up.
    let unmeasurable = crate::scout::unmeasurable_boot(&judging, readiness);
    let ready_at = run.now();

    let mut novelty = Novelty::new();
    let mut coverage = CoverageTracker::new(&config.coverage);
    let guidance = config.coverage.guidance;
    let root_view = run.barrier(|b| b.view())?;
    let root_pc = coverage.observe(run.take_coverage()?);
    coverage.mark_boot_complete();
    let root_features = extract_features(run.trace(), 0, Some(&root_view));
    let mut root_score = novelty
        .observe_guided(
            guidance,
            &root_features,
            &Default::default(),
            None,
            &root_pc.pcs,
        )
        .score
        .score;

    let mut failures = Vec::new();
    let mut shrunk = Vec::new();
    let mut first_hit_step: Option<usize> = None;
    let mut first_hit_wall: Option<Duration> = None;
    let boot_failure = judging.detect(&mut run)?.0;
    if let Some(why) = unmeasurable.filter(|_| boot_failure.is_none()) {
        return Err(BranchError::Held(why));
    }
    if let Some(failure) = boot_failure {
        let elapsed = boot_start.elapsed();
        record_first_hit(
            &mut first_hit_step,
            &mut first_hit_wall,
            0,
            elapsed,
            &failure,
        );
        failures.push(failure);
        return Ok(ExploreReport {
            ready_at,
            // The boot was evaluated, and it failed: a campaign that reported
            // this as a finding with no attempt behind it had more hits than
            // attempts.
            steps_run: 1,
            decided_branches: 1,
            failed_steps: 1,
            branches_saved: 0,
            branches_evicted: 0,
            unique_features: novelty.unique_features(),
            coverage,
            max_depth_reached: 0,
            failures,
            shrunk,
            boot_wall: elapsed,
            search_wall: Duration::ZERO,
            first_hit_step,
            first_hit_wall,
        });
    }

    let root_branch = run.save()?;
    let mut steps_run = 0usize;
    let mut decided_branches = 0usize;
    let mut failed_steps = 0usize;
    // Before new code counts for anything, run on without a fault and mark what
    // that covers as seen. Otherwise the first steps are credited with the
    // workload's ordinary code, and so are the faults they happened to inject.
    let mut stop = false;
    if guidance.uses_pc() || config.coverage.bandit {
        let steps = u32::try_from(config.max_depth.max(1)).unwrap_or(1);
        let mut horizon = config.step_window.saturating_mul(steps);
        if config.finish_break.is_none() {
            horizon = horizon.saturating_add(config.no_break_window);
        }
        let trace_start = run.trace().len();
        let _ = run.advance(add_duration(ready_at, horizon))?;
        let (view, footprint) = run.barrier(|b| Ok((b.view()?, b.world_footprint()?)))?;
        let _ = novelty.observe_guided(
            guidance,
            &extract_features(run.trace(), trace_start, Some(&view)),
            &extract_metrics(run.trace(), trace_start),
            Some(&footprint),
            &coverage.observe(run.take_coverage()?).pcs,
        );
        // This is not a step of the budget unless it fails: then it is a
        // finding that needed no fault, and has to have an attempt behind it.
        if let Some(failure) = judging.detect(&mut run)?.0 {
            record_first_hit(
                &mut first_hit_step,
                &mut first_hit_wall,
                0,
                boot_start.elapsed(),
                &failure,
            );
            failures.push(failure);
            steps_run += 1;
            decided_branches += 1;
            failed_steps += 1;
            stop = config.stop_on_first_failure;
        }
        // Everything the root can still show is known, so extend its children.
        root_score = 1.0;
    }
    let boot_wall = boot_start.elapsed();
    // Release the initial run so workers park and rewind in place on step 0.
    drop(run);

    let search_start = Instant::now();
    let mut frontier: Vec<Node<M::Snapshot>> = vec![Node {
        branch: root_branch,
        rank: Rank::new(0, root_score),
    }];

    let mut rng = Rng::new(config.seed);
    let mut branches_saved = 1usize;
    let mut branches_evicted = 0usize;
    let mut max_depth_reached = 0usize;
    let mut fault_seq = 0usize;
    let mut bandit = FaultBandit::default();

    let dur_min_ns = u64::try_from(config.fault_duration_min.as_nanos()).unwrap_or(1);
    let dur_max_ns = u64::try_from(config.fault_duration_max.as_nanos())
        .unwrap_or(dur_min_ns)
        .max(dur_min_ns);

    let budget = if stop { 0 } else { config.budget };
    for step in 0..budget {
        let parent_idx = pick_node(frontier.iter().map(|n| n.rank), config.max_depth, &mut rng);
        frontier[parent_idx].rank.visits += 1;
        let parent_depth = frontier[parent_idx].rank.depth;
        let trace_start = frontier[parent_idx].branch.trace().len();

        let mut candidate = frontier[parent_idx].branch.restore(world)?;
        steps_run += 1;
        let now = candidate.now();
        let (view, conns) = candidate.barrier(|b| Ok((b.view()?, b.all_connections()?)))?;
        let mut running = running_targets(&view);
        let peers = all_service_targets(&view);

        // Inject 1..=max_faults_per_step faults on distinct running targets.
        let count = if config.faults.is_empty() || running.is_empty() {
            0
        } else {
            1 + rng.range_usize(config.max_faults_per_step.max(1).min(running.len()))
        };
        let mut injected = Vec::new();
        let mut faults = Vec::new();
        for _ in 0..count {
            // A quarter of the bandit's draws stay random.
            let ranked = if config.coverage.bandit && !rng.chance(1, 4) {
                bandit.rank(&running, &config.faults, &mut rng)
            } else {
                Vec::new()
            };
            let random = ranked
                .is_empty()
                .then(|| running.swap_remove(rng.range_usize(running.len())));
            let dur = Duration::from_nanos(rng.range_u64(dur_min_ns, dur_max_ns));
            let offset_max = u64::try_from(config.step_window.as_nanos()).unwrap_or(0) / 4;
            let at = add_duration(now, Duration::from_nanos(rng.range_u64(0, offset_max)));
            let id = format!("e{step}-{fault_seq}");
            fault_seq += 1;
            // Take the next fault when one cannot be made here, so the step is
            // not spent on a world with fewer faults than it chose, or none.
            let mut inject = |target, kind, rng: &mut Rng| {
                let span =
                    build_fault_with_connections(kind, target, &peers, &conns, at, dur, &id, rng);
                let made = span.is_some();
                if let Some(span) = span {
                    faults.push((target, kind));
                    injected.extend(span.into_inputs());
                }
                made
            };
            if let Some(target) = random {
                let mut menu = config.faults.clone();
                while !menu.is_empty() {
                    let kind = menu.swap_remove(rng.range_usize(menu.len()));
                    if inject(target, kind, &mut rng) {
                        break;
                    }
                }
            } else {
                let mut ranked = ranked.into_iter();
                if let Some((hit, _)) =
                    ranked.find(|&(target, kind)| inject(target, kind, &mut rng))
                {
                    running.retain(|&machine| machine != hit);
                }
            }
        }
        if !injected.is_empty() {
            candidate.extend_pending(injected)?;
        }

        let until = add_duration(now, config.step_window);
        let _ = candidate.advance(until)?;
        let (end_view, footprint) = candidate.barrier(|b| Ok((b.view()?, b.world_footprint()?)))?;
        let pc_delta = coverage.observe(candidate.take_coverage()?);
        let features = extract_features(candidate.trace(), trace_start, Some(&end_view));
        let metrics = extract_metrics(candidate.trace(), trace_start);
        let guided = novelty.observe_guided(
            guidance,
            &features,
            &metrics,
            Some(&footprint),
            &pc_delta.pcs,
        );
        let score = guided.score;
        frontier[parent_idx].rank.credit(&score);
        let next_depth = parent_depth + 1;
        max_depth_reached = max_depth_reached.max(next_depth);

        let mut observation = Observation::at(candidate.now());
        let mut failure = judging.detect_at(&mut candidate, observation)?.0;

        // Save child branch if live, under max_depth, and novel (or periodic exploration).
        let keep_child = failure.is_none()
            && candidate.finished().is_none()
            && next_depth < config.max_depth
            && (score.brand_new > 0 || rng.chance(1, 4));
        let mut saved_for_judge: Option<Branch<M::Snapshot>> = None;

        if keep_child {
            while frontier.len() >= config.max_frontier {
                if evict_coldest(&mut frontier) {
                    branches_evicted += 1;
                } else {
                    break;
                }
            }
            let mut evictions = 0usize;
            let saved = loop {
                match candidate.save() {
                    Ok(branch) => break Some(branch),
                    Err(err) if is_store_full(&err) && evictions < 3 => {
                        if evict_coldest(&mut frontier) {
                            branches_evicted += 1;
                            evictions += 1;
                        } else {
                            break None;
                        }
                    }
                    Err(err) if is_store_full(&err) => break None,
                    Err(err) => return Err(err),
                }
            };
            if let Some(branch) = saved {
                branches_saved += 1;
                let periodic_judge = config.judge_every > 0 && (step + 1) % config.judge_every == 0;
                if (config.finish_break.is_some() || !config.no_break_window.is_zero())
                    && periodic_judge
                {
                    // Clone-free: keep the child in frontier and judge `candidate` directly!
                    saved_for_judge = Some(branch);
                } else {
                    frontier.push(Node {
                        branch,
                        rank: Rank::new(next_depth, score.score),
                    });
                }
            }
        }

        // Judge `candidate` in place on leaves or periodic judge steps before dropping it.
        let mut judge_pc_new = 0usize;
        if failure.is_none() && candidate.finished().is_none() {
            let should_judge = saved_for_judge.is_some()
                || next_depth >= config.max_depth
                || (config.judge_every > 0 && (step + 1) % config.judge_every == 0);
            if should_judge {
                if config.finish_break.is_some() {
                    // The judge is a verdict, not more horizon: the finding is
                    // observed where the step stopped, with the judge invoked
                    // there.
                    observation = Observation {
                        until: candidate.now(),
                        judged: judging.judge_unfinished(&mut candidate)?,
                    };
                    failure = judging.detect_at(&mut candidate, observation)?.0;
                } else if !config.no_break_window.is_zero() {
                    // With no breakpoint there is only more world to run, so
                    // the horizon itself moves.
                    let _ = candidate.advance(add_duration(until, config.no_break_window))?;
                    observation = Observation::at(candidate.now());
                    failure = judging.detect_at(&mut candidate, observation)?.0;
                }
                judge_pc_new = coverage.observe_judged(candidate.take_coverage()?);
            }
        }

        if config.coverage.bandit {
            bandit.credit(&faults, pc_delta.new + judge_pc_new, failure.as_ref());
        }

        coverage.steps.push(CoverageStep {
            step,
            parent_idx,
            depth: next_depth,
            sim_ms: candidate.now().as_nanos() / 1_000_000,
            log_new: guided.log_new,
            wire_new: guided.wire_new,
            pc_service_exec_new: pc_delta.new,
            pc_all_new: pc_delta.all_new,
            pc_service_exec_batch: pc_delta.pcs.len(),
            score: score.score,
            brand_new: score.brand_new,
            kept: keep_child,
            failed: failure.is_some(),
        });

        if failure.is_some()
            || matches!(
                candidate.finished(),
                Some(seedbox_machine::machine::ExitReason::ProgramExit { code: 0 })
            )
        {
            decided_branches += 1;
        }

        // A child that failed when judged is not extended: it fails again with
        // no further fault, so every step from it would find the same thing.
        if let Some(branch) = saved_for_judge.filter(|_| failure.is_none()) {
            frontier.push(Node {
                branch,
                rank: Rank::new(next_depth, score.score),
            });
        }

        // Always drop `candidate` before shrinking or starting the next step so
        // parked PV workers can rewind in place.
        drop(candidate);

        if let Some(found) = failure {
            failed_steps += 1;
            record_first_hit(
                &mut first_hit_step,
                &mut first_hit_wall,
                step + 1,
                boot_start.elapsed(),
                &found,
            );
            if config.auto_shrink {
                let shrink_cfg = ShrinkConfig {
                    observation: found.observed,
                    judging: judging.clone(),
                    ..ShrinkConfig::default()
                };
                if let Ok(mut report) = shrink(&frontier[0].branch, &found, world, &shrink_cfg) {
                    report.source_index = Some(failures.len());
                    shrunk.push(report);
                }
            }
            failures.push(found);
            if config.stop_on_first_failure {
                break;
            }
        }
    }

    Ok(ExploreReport {
        ready_at,
        steps_run,
        decided_branches,
        failed_steps,
        branches_saved,
        branches_evicted,
        unique_features: novelty.unique_features(),
        coverage,
        max_depth_reached,
        failures,
        shrunk,
        boot_wall,
        search_wall: search_start.elapsed(),
        first_hit_step,
        first_hit_wall,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn found(new: f64) -> NoveltyScore {
        NoveltyScore {
            score: new,
            ..NoveltyScore::default()
        }
    }

    #[test]
    fn a_state_whose_steps_find_nothing_new_stops_being_chosen() {
        let mut frontier = [Rank::new(0, 20.0), Rank::new(1, 600.0)];
        let mut rng = Rng::new(3);
        let mut picks = [0; 2];
        for _ in 0..16 {
            let idx = pick_node(frontier, 5, &mut rng);
            picks[idx] += 1;
            frontier[idx].visits += 1;
            // The root still leads somewhere; the high scorer is a dead end.
            frontier[idx].credit(&found(if idx == 0 { 20.0 } else { 0.0 }));
        }
        assert!(picks[0] > picks[1], "{picks:?}");
    }

    #[test]
    fn a_state_that_repeats_itself_verbosely_is_not_favoured() {
        let mut novelty = Novelty::new();
        let verbose = (0..1_000).collect();
        // The child was unremarkable; every step from it logs the same lines.
        let mut frontier = [Rank::new(0, 6.0), Rank::new(1, 6.5)];
        let mut rng = Rng::new(3);
        let mut picks = [0; 2];
        for _ in 0..16 {
            let idx = pick_node(frontier, 5, &mut rng);
            picks[idx] += 1;
            frontier[idx].visits += 1;
            frontier[idx].credit(&if idx == 0 {
                found(6.0)
            } else {
                novelty.observe(&verbose)
            });
        }
        assert!(picks[0] >= 6, "{picks:?}");
    }

    #[test]
    fn a_state_that_leads_to_more_than_it_showed_is_favoured() {
        let mut rank = Rank::new(1, 6.0);
        rank.credit(&found(600.0));
        assert!(rank.score > 6.0);
    }

    #[test]
    fn a_state_at_full_depth_is_never_chosen() {
        let frontier = [Rank::new(0, 1.0), Rank::new(5, 900.0)];
        assert_eq!(pick_node(frontier, 5, &mut Rng::new(1)), 0);
    }

    #[test]
    fn first_hit_ignores_expected_eio_and_keeps_first_genuine_hit() {
        use crate::FailureKind;
        use seedbox_branch::{Input, Program};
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
        let eio_failure = Failure {
            at: Timestamp::from_nanos(20),
            kind: FailureKind::ServiceUnhealthy {
                machine: "n1".into(),
                reason: "exited(1)".into(),
            },
            detail: "n1 exited".into(),
            program: eio_program,
            observed: Observation::at(Timestamp::from_nanos(20)),
            oracle_tail: Vec::new(),
            service_alerts: vec!["[0.020s n1] fatal: input/output error".into()],
            oracle_class: None,
        };
        assert_eq!(
            triage_failure(&eio_failure).class,
            FailureClass::ExpectedFailStopOnEio
        );

        let genuine = Failure {
            at: Timestamp::from_nanos(30),
            kind: FailureKind::PropertyViolated {
                property: "split_brain".into(),
            },
            detail: "two leaders".into(),
            program: Program::default(),
            observed: Observation::at(Timestamp::from_nanos(30)),
            oracle_tail: Vec::new(),
            service_alerts: Vec::new(),
            oracle_class: None,
        };

        let mut step = None;
        let mut wall = None;
        record_first_hit(
            &mut step,
            &mut wall,
            1,
            Duration::from_millis(10),
            &eio_failure,
        );
        assert_eq!(step, None);
        assert_eq!(wall, None);

        record_first_hit(&mut step, &mut wall, 2, Duration::from_millis(25), &genuine);
        assert_eq!(step, Some(2));
        assert_eq!(wall, Some(Duration::from_millis(25)));

        // Subsequent genuine hits must not overwrite the first hit.
        record_first_hit(&mut step, &mut wall, 5, Duration::from_millis(90), &genuine);
        assert_eq!(step, Some(2));
        assert_eq!(wall, Some(Duration::from_millis(25)));
    }
}
