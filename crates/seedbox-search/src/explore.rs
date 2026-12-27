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
    coverage::CoverageConfig,
    faults::{FaultKind, FaultSpan},
    outcome::Outcome,
    repro::Judging,
    search::{finished_cleanly, Aim, Judged, Scene, Search, Shrink},
    signals::{extract_features, InterestingEvent, NoveltyScore},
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
pub struct ExploreConfig {
    pub seed: u64,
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
    pub judge_every: usize,
    /// Extra simulated time a judged step advances when there is **no**
    /// `finish_break` to judge at. Without a breakpoint there is no verdict to
    /// wait for, only more world to run, so this is a separate window rather
    /// than the judge's patience.
    pub no_break_window: Duration,
    pub coverage: CoverageConfig,
    /// How every attempt reaches a verdict. Shrinking and any saved reproducer
    /// re-judge a finding with the same value.
    pub judging: Judging,
}

impl Default for ExploreConfig {
    fn default() -> Self {
        Self {
            judging: Judging {
                ready_timeout: Duration::from_secs(10),
                ..Judging::default()
            },
            seed: 1,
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
            judge_every: 4,
            no_break_window: Duration::from_secs(5),
            coverage: CoverageConfig::default(),
        }
    }
}

struct Node<S> {
    branch: Branch<S>,
    /// The attempt that reached it.
    step: usize,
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
    pub outcome: Outcome,
    pub branches_saved: usize,
    pub branches_evicted: usize,
    pub max_depth_reached: usize,
    pub boot_wall: Duration,
    pub search_wall: Duration,
}

impl ExploreReport {
    fn new(search: Search, boot_wall: Duration) -> Self {
        Self {
            branches_saved: 0,
            branches_evicted: 0,
            max_depth_reached: 0,
            boot_wall,
            search_wall: search.started.elapsed().saturating_sub(boot_wall),
            outcome: search.finish(),
        }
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

/// Choose up to `max_faults_per_step` faults on different running machines.
fn pick_faults(
    config: &ExploreConfig,
    scene: &Scene,
    now: Timestamp,
    step: usize,
    fault_seq: &mut usize,
    bandit: &FaultBandit,
    rng: &mut Rng,
) -> Vec<(MachineId, FaultKind, FaultSpan)> {
    let mut running = scene.running.clone();
    if config.faults.is_empty() || running.is_empty() {
        return Vec::new();
    }
    let nanos = |duration: Duration| u64::try_from(duration.as_nanos());
    let shortest = nanos(config.fault_duration_min).unwrap_or(1);
    let longest = nanos(config.fault_duration_max)
        .unwrap_or(shortest)
        .max(shortest);
    let latest = nanos(config.step_window).unwrap_or(0) / 4;
    let count = 1 + rng.range_usize(config.max_faults_per_step.max(1).min(running.len()));
    let mut chosen = Vec::new();
    for _ in 0..count {
        // A quarter of the bandit's draws stay random.
        let ranked = if config.coverage.bandit && !rng.chance(1, 4) {
            bandit.rank(&running, &config.faults, rng)
        } else {
            Vec::new()
        };
        let random = ranked
            .is_empty()
            .then(|| running.swap_remove(rng.range_usize(running.len())));
        let duration = Duration::from_nanos(rng.range_u64(shortest, longest));
        let at = add_duration(now, Duration::from_nanos(rng.range_u64(0, latest)));
        let id = format!("e{step}-{fault_seq}");
        *fault_seq += 1;
        // Take the next fault when one cannot be made here, so the step is
        // not spent on a world with fewer faults than it chose, or none.
        let made = if let Some(target) = random {
            scene
                .any_fault(&config.faults, target, at, duration, &id, rng)
                .map(|(kind, span)| (target, kind, span))
        } else {
            ranked.into_iter().find_map(|(target, kind)| {
                let span = scene.fault(kind, target, at, duration, &id, rng)?;
                running.retain(|&machine| machine != target);
                Some((target, kind, span))
            })
        };
        chosen.extend(made);
    }
    chosen
}

/// Run novelty-guided multiverse tree search starting from a freshly booted `run`.
pub fn explore<M: World<Error: std::fmt::Display>>(
    mut run: Run<M>,
    world: &mut impl Restore<M>,
    config: &ExploreConfig,
) -> Result<ExploreReport, BranchError<M::Error>> {
    let (mut search, booted) = Search::boot(
        &mut run,
        config.judging.clone(),
        &config.coverage,
        config.stop_on_first_failure,
        Shrink::every(config.auto_shrink),
    )?;
    let guidance = config.coverage.guidance;
    let root_view = run.barrier(|b| b.view())?;
    let root_features = extract_features(run.trace(), 0, Some(&root_view));
    let mut root_score = search
        .novelty
        .observe_guided(
            guidance,
            &root_features,
            &Default::default(),
            None,
            &booted.pcs,
        )
        .score
        .score;
    search.clean_links(&mut run);
    if search.boot_failed(&mut run)? {
        let boot_wall = search.started.elapsed();
        return Ok(ExploreReport::new(search, boot_wall));
    }

    let root_branch = run.save()?;
    // Before new code counts for anything, run on without a fault and mark what
    // that covers as seen. Otherwise the first steps are credited with the
    // workload's ordinary code, and so are the faults they happened to inject.
    if guidance.uses_pc() || config.coverage.bandit {
        let steps = u32::try_from(config.max_depth.max(1)).unwrap_or(1);
        let mut horizon = config.step_window.saturating_mul(steps);
        if config.judging.finish_break.is_none() {
            horizon = horizon.saturating_add(config.no_break_window);
        }
        let trace_start = run.trace().len();
        let _ = run.advance(add_duration(search.ready_at, horizon))?;
        let _ = search.score(&mut run, trace_start, BTreeSet::new())?;
        // This is not a step of the budget unless it fails: then it is a
        // finding that needed no fault, and has to have an attempt behind it.
        if let Some(failure) = search.judging.detect(&mut run)?.0 {
            search.baseline_failure(failure);
            search.baseline(run.now(), true);
        }
        // Everything the root can still show is known, so extend its children.
        root_score = 1.0;
    }
    let boot_wall = search.started.elapsed();
    // Release the initial run so workers park and rewind in place on step 0.
    drop(run);

    let mut frontier: Vec<Node<M::Snapshot>> = vec![Node {
        branch: root_branch,
        step: 0,
        rank: Rank::new(0, root_score),
    }];

    let mut rng = Rng::new(config.seed);
    let mut branches_saved = 1usize;
    let mut branches_evicted = 0usize;
    let mut max_depth_reached = 0usize;
    let mut fault_seq = 0usize;
    let mut bandit = FaultBandit::default();

    for step in 0..config.budget {
        if search.done() {
            break;
        }
        let parent_idx = pick_node(frontier.iter().map(|n| n.rank), config.max_depth, &mut rng);
        frontier[parent_idx].rank.visits += 1;
        let parent_depth = frontier[parent_idx].rank.depth;
        let trace_start = frontier[parent_idx].branch.trace().len();
        let parent = frontier[parent_idx].step;

        let started = Instant::now();
        let mut candidate = frontier[parent_idx].branch.restore(world)?;
        let now = candidate.now();
        let scene = Scene::of(&mut candidate)?;

        let chosen = pick_faults(config, &scene, now, step, &mut fault_seq, &bandit, &mut rng);
        let faults: Vec<_> = (chosen.iter().map(|&(target, kind, _)| (target, kind))).collect();
        let starts: Vec<_> = (chosen.iter())
            .map(|(_, _, span)| (span.start.key.clone(), span.label.clone()))
            .collect();
        if !chosen.is_empty() {
            let inputs = chosen
                .into_iter()
                .flat_map(|(_, _, span)| span.into_inputs());
            candidate.extend_pending(inputs.collect::<Vec<_>>())?;
        }

        let until = add_duration(now, config.step_window);
        let _ = candidate.advance(until)?;
        let scored = search.score(&mut candidate, trace_start, BTreeSet::new())?;
        let score = scored.guided.score;
        frontier[parent_idx].rank.credit(&score);
        let next_depth = parent_depth + 1;
        max_depth_reached = max_depth_reached.max(next_depth);

        let mut observation = Observation::at(candidate.now());
        let mut failure = search.judging.detect_at(&mut candidate, observation)?.0;

        // Save child branch if live, under max_depth, and novel (or periodic exploration).
        let keep_child = failure.is_none()
            && candidate.finished().is_none()
            && next_depth < config.max_depth
            && (score.brand_new > 0 || rng.chance(1, 4));
        let mut saved_for_judge: Option<Branch<M::Snapshot>> = None;
        let mut saved_child = false;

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
                saved_child = true;
                let periodic_judge = config.judge_every > 0 && (step + 1) % config.judge_every == 0;
                if (config.judging.finish_break.is_some() || !config.no_break_window.is_zero())
                    && periodic_judge
                {
                    // Clone-free: keep the child in frontier and judge `candidate` directly!
                    saved_for_judge = Some(branch);
                } else {
                    frontier.push(Node {
                        branch,
                        step: step + 1,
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
                if config.judging.finish_break.is_some() {
                    // The judge is a verdict, not more horizon: the finding is
                    // observed where the step stopped, with the judge invoked
                    // there.
                    observation = Observation {
                        until: candidate.now(),
                        judged: search.judging.judge_unfinished(&mut candidate)?,
                    };
                    failure = search.judging.detect_at(&mut candidate, observation)?.0;
                } else if !config.no_break_window.is_zero() {
                    // With no breakpoint there is only more world to run, so
                    // the horizon itself moves.
                    let _ = candidate.advance(add_duration(until, config.no_break_window))?;
                    observation = Observation::at(candidate.now());
                    failure = search.judging.detect_at(&mut candidate, observation)?.0;
                }
                judge_pc_new = search.coverage.observe_judged(candidate.take_coverage()?);
            }
        }

        if config.coverage.bandit {
            bandit.credit(&faults, scored.code_new + judge_pc_new, failure.as_ref());
        }

        let judged = Judged {
            scored,
            until: observation.until,
            decided: failure.is_some() || finished_cleanly(&candidate),
            kept: saved_child && failure.is_none(),
            failure,
        };

        // A child that failed when judged is not extended: it fails again with
        // no further fault, so every step from it would find the same thing.
        if let Some(branch) = saved_for_judge.filter(|_| judged.failure.is_none()) {
            frontier.push(Node {
                branch,
                step: step + 1,
                rank: Rank::new(next_depth, score.score),
            });
        }

        // A run that ended early never got to its later faults.
        let delivered = candidate.program().delivered();
        let (faults, labels): (Vec<_>, Vec<_>) = (faults.into_iter().zip(starts))
            .filter(|(_, (start, _))| delivered.iter().any(|input| input.key == *start))
            .map(|(fault, (_, label))| (fault, label))
            .unzip();

        // Always drop `candidate` before shrinking or starting the next step so
        // parked PV workers can rewind in place.
        drop(candidate);

        let aim = Aim {
            parent,
            depth: next_depth,
            event: InterestingEvent {
                at: now,
                machine: None,
                reason: "state".into(),
                exact: false,
            },
            rewind_to: now,
            faults,
            fault_label: labels.join(" + "),
            started,
        };
        search.record(aim, judged, &frontier[0].branch, world);
    }

    Ok(ExploreReport {
        branches_saved,
        branches_evicted,
        max_depth_reached,
        ..ExploreReport::new(search, boot_wall)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::signals::Novelty;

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
}
