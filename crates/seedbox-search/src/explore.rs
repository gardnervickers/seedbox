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
    search::{
        finished_cleanly, is_store_full, is_transient_invalid_checkpoint, Aim, Judged, Scene,
        Search, Shrink,
    },
    signals::{extract_features, InterestingEvent, NoveltyScore},
    Observation, Rng, World,
};
use seedbox_branch::{Branch, Error as BranchError, Restore, Run};
use seedbox_driver::driver::{MachineId, MachineState, WorldView};
use seedbox_machine::machine::Timestamp;
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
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
    /// Observational abstract state fingerprint used to deprioritize duplicate
    /// quiescent frontier states.
    state_hash: u64,
}

/// Net novelty earned by a step, excluding score from already-seen features so
/// verbose zero-novelty states never outrank genuinely novel ones.
fn net_novelty(score: &NoveltyScore) -> f64 {
    (score.score - score.repeated).max(0.0)
}

/// Purely observational state fingerprint built from machine states, active
/// fault handle count, and a bounded prefix of normalized trace features.
fn observational_state_hash(view: &WorldView, slice_features: &BTreeSet<u64>) -> u64 {
    let mut h = Sha256::new();
    for m in &view.machines {
        h.update((m.id.index() as u32).to_le_bytes());
        let state_tag: u8 = match m.state {
            MachineState::Running => 1,
            MachineState::Paused => 2,
            MachineState::Down => 3,
            MachineState::Stopped => 4,
            MachineState::Frozen => 5,
            MachineState::Exited(_) => 6,
            _ => 7,
        };
        h.update([state_tag]);
    }
    h.update((view.handles.len().min(u8::MAX as usize) as u8).to_le_bytes());
    for &feat in slice_features.iter().take(8) {
        h.update(feat.to_le_bytes());
    }
    let digest = h.finalize();
    u64::from_le_bytes(digest[..8].try_into().expect("8 digest bytes"))
}

fn state_fingerprint<M: World>(
    run: &mut Run<M>,
    trace_start: usize,
) -> Result<u64, BranchError<M::Error>> {
    let view = run.barrier(|b| b.view())?;
    let features = extract_features(run.trace(), trace_start, Some(&view));
    Ok(observational_state_hash(&view, &features))
}

fn spine_state_hash(base: u64, spine_idx: usize) -> u64 {
    let mut h = Sha256::new();
    h.update(b"spine");
    h.update(base.to_le_bytes());
    h.update((spine_idx as u64).to_le_bytes());
    let digest = h.finalize();
    u64::from_le_bytes(digest[..8].try_into().expect("8 digest bytes"))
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

    fn from_score(depth: usize, found: &NoveltyScore) -> Self {
        Self::new(depth, net_novelty(found))
    }

    /// Move the score halfway to what a step from this state newly reached. The
    /// first state to reach new behaviour scores in the hundreds, so without this
    /// one that leads nowhere is chosen for the rest of the budget. Features seen
    /// before do not count, or a verbose state would live on repeating them.
    fn credit(&mut self, found: &NoveltyScore) {
        self.score = (self.score + net_novelty(found)) / 2.0;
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

/// Select the highest-priority frontier node using novelty + exploration bonus,
/// deprioritizing observational states that have already been expanded often.
fn pick_node_with_states(
    frontier: impl IntoIterator<Item = (Rank, u32)>,
    max_depth: usize,
    rng: &mut Rng,
) -> usize {
    let mut best_idx = 0;
    let mut best_val = f64::NEG_INFINITY;
    for (idx, (node, state_visits)) in frontier.into_iter().enumerate() {
        if node.depth >= max_depth {
            continue;
        }
        let jitter = (rng.next_u64() & 0xffff) as f64 / 65536.0 * 0.25;
        let denom = 1.0 + f64::from(node.visits) + 0.5 * f64::from(state_visits);
        let val = (node.score + 1.0) / denom + jitter;
        if val > best_val {
            best_val = val;
            best_idx = idx;
        }
    }
    best_idx
}

#[cfg(test)]
/// Select the highest-priority frontier node using novelty + exploration bonus.
fn pick_node(frontier: impl IntoIterator<Item = Rank>, max_depth: usize, rng: &mut Rng) -> usize {
    pick_node_with_states(frontier.into_iter().map(|r| (r, 0)), max_depth, rng)
}

fn eviction_priority(rank: Rank, state_visits: u32, dup_extra: u32) -> f64 {
    let denom = 1.0 + f64::from(rank.visits) + 0.5 * f64::from(state_visits) + f64::from(dup_extra);
    (rank.score + 0.5) / denom
}

/// Drop the lowest-priority non-root frontier node to free CoW pages,
/// penalizing duplicate quiescent observational states first.
fn evict_coldest<S>(frontier: &mut Vec<Node<S>>, state_visits: &BTreeMap<u64, u32>) -> bool {
    if frontier.len() <= 1 {
        return false;
    }
    let mut state_counts: BTreeMap<u64, u32> = BTreeMap::new();
    for node in frontier.iter() {
        *state_counts.entry(node.state_hash).or_insert(0) += 1;
    }
    let mut worst_idx = 1;
    let mut worst_val = f64::INFINITY;
    for (idx, node) in frontier.iter().enumerate().skip(1) {
        let dup_extra = state_counts
            .get(&node.state_hash)
            .copied()
            .unwrap_or(1)
            .saturating_sub(1);
        let sv = state_visits.get(&node.state_hash).copied().unwrap_or(0);
        let val = eviction_priority(node.rank, sv, dup_extra);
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
    let window_ns = nanos(config.step_window).unwrap_or(0);
    // Cover `[0, 3/4 * step_window]` so faults reach across the step window
    // instead of clustering in the first quarter while still leaving a quarter
    // window inside the step for the fault to deliver and take effect.
    let latest = window_ns.saturating_mul(3) / 4;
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
    let root_state_hash = observational_state_hash(&root_view, &root_features);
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
    let mut spine_branches: Vec<(Branch<M::Snapshot>, u64)> = Vec::new();
    // Run the unfaulted baseline horizon across all guidance modes (unless no
    // faults are configured and neither PC guidance nor bandit is active) to
    // prime novelty with ordinary workload logs/wire/links/PCs AND seed sparse
    // clean-spine checkpoints so depth-1 steps can branch directly into late
    // clean phases.
    let prewalk_records_baseline = guidance.uses_pc() || config.coverage.bandit;
    if !config.faults.is_empty() || prewalk_records_baseline {
        let steps = u32::try_from(config.max_depth.max(1)).unwrap_or(1);
        let mut horizon = config.step_window.saturating_mul(steps);
        if config.judging.finish_break.is_none() {
            horizon = horizon.saturating_add(config.no_break_window);
        }
        let max_extra_spine = if config.step_window.is_zero() || config.max_depth <= 1 {
            0
        } else {
            (config.max_frontier / 2)
                .clamp(1, config.max_depth)
                .min(6)
                .saturating_sub(1)
        };
        let trace_start = run.trace().len();
        let mut slice_start = trace_start;
        let horizon_at = add_duration(search.ready_at, horizon);
        let mut store_full = false;
        let mut baseline_failed = false;
        for spine_idx in 1..=max_extra_spine {
            let target = add_duration(
                search.ready_at,
                config.step_window.saturating_mul(spine_idx as u32),
            )
            .min(horizon_at);
            if run.finished().is_some() || run.now() >= target {
                break;
            }
            let _ = run.advance(target)?;
            if run.finished().is_some() {
                break;
            }
            if search.judging.detect(&mut run)?.0.is_some() {
                baseline_failed = true;
                break;
            }
            if !store_full && run.now() < horizon_at {
                match run.save() {
                    Ok(branch) => {
                        let base_fp = state_fingerprint(&mut run, slice_start)?;
                        spine_branches.push((branch, spine_state_hash(base_fp, spine_idx)));
                    }
                    Err(err) if is_transient_invalid_checkpoint(&err) => {}
                    Err(err) if is_store_full(&err) => {
                        store_full = true;
                    }
                    Err(err) => return Err(err),
                }
            }
            slice_start = run.trace().len();
        }
        if !baseline_failed && run.finished().is_none() && run.now() < horizon_at {
            let _ = run.advance(horizon_at)?;
        }
        search.clean_code(&mut run)?;
        let seen_pcs: Vec<_> = search.coverage.seen().iter().copied().collect();
        let _ = search.prime_clean(&mut run, trace_start, &seen_pcs)?;
        // For PC/bandit-guided runs, a failure found during the unfaulted
        // baseline walk is recorded as its own attempt and finding.
        if prewalk_records_baseline {
            if let Some(failure) = search.judging.detect(&mut run)?.0 {
                search.baseline_failure(failure);
                search.baseline(run.now(), true);
            }
        }
        // Everything the clean run can show is already primed, so expand
        // faulted children and late clean-spine phases on equal footing.
        root_score = 1.0;
    }
    let boot_wall = search.started.elapsed();
    // Release the initial run so workers park and rewind in place on step 0.
    drop(run);

    let mut frontier: Vec<Node<M::Snapshot>> = Vec::with_capacity(1 + spine_branches.len());
    // `frontier[0]` is always the post-boot `ready_at` shrink root.
    frontier.push(Node {
        branch: root_branch,
        step: 0,
        rank: Rank::new(0, root_score),
        state_hash: root_state_hash,
    });
    for (branch, state_hash) in spine_branches {
        frontier.push(Node {
            branch,
            step: 0,
            rank: Rank::new(0, 1.0),
            state_hash,
        });
    }

    let mut rng = Rng::new(config.seed);
    let mut branches_saved = frontier.len();
    let mut branches_evicted = 0usize;
    let mut max_depth_reached = 0usize;
    let mut fault_seq = 0usize;
    let mut bandit = FaultBandit::default();
    let mut state_visits: BTreeMap<u64, u32> = BTreeMap::new();

    for step in 0..config.budget {
        if search.done() {
            break;
        }
        let parent_idx = pick_node_with_states(
            frontier.iter().map(|n| {
                (
                    n.rank,
                    state_visits.get(&n.state_hash).copied().unwrap_or(0),
                )
            }),
            config.max_depth,
            &mut rng,
        );
        frontier[parent_idx].rank.visits += 1;
        let parent_state_hash = frontier[parent_idx].state_hash;
        *state_visits.entry(parent_state_hash).or_insert(0) += 1;
        let parent_depth = frontier[parent_idx].rank.depth;
        let trace_start = frontier[parent_idx].branch.trace().len();
        let parent = frontier[parent_idx].step;

        let started = Instant::now();
        let mut candidate = frontier[parent_idx].branch.restore(world)?;
        let now = candidate.now();
        let scene = Scene::of(&mut candidate)?;

        let chosen = pick_faults(config, &scene, now, step, &mut fault_seq, &bandit, &mut rng);
        let next_depth = parent_depth + 1;
        let until = add_duration(now, config.step_window);
        // On a fraction of non-leaf steps, capture a mid-fault snapshot while
        // the earliest injected fault is active so subsequent steps can inject
        // overlapping degraded-quorum faults and cover the tail of `step_window`.
        let mid_save_at = if next_depth < config.max_depth && rng.chance(1, 3) {
            chosen
                .iter()
                .map(|(_, _, span)| {
                    let start = span.start.at;
                    let end = span.ends_at();
                    let half =
                        Duration::from_nanos(end.as_nanos().saturating_sub(start.as_nanos()) / 2)
                            .max(Duration::from_nanos(1));
                    add_duration(start, half)
                })
                .min()
                .filter(|&at| at > now && at < until)
        } else {
            None
        };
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

        let mut mid_saved: Option<(Branch<M::Snapshot>, u64)> = None;
        if let Some(branch_at) = mid_save_at {
            let _ = candidate.advance(branch_at)?;
            if candidate.finished().is_none() {
                match candidate.save() {
                    Ok(branch) => {
                        let fp = state_fingerprint(&mut candidate, trace_start)?;
                        mid_saved = Some((branch, fp));
                    }
                    Err(err) if is_store_full(&err) || is_transient_invalid_checkpoint(&err) => {}
                    Err(err) => return Err(err),
                }
            }
        }
        if candidate.finished().is_none() && candidate.now() < until {
            let _ = candidate.advance(until)?;
        }
        let scored = search.score_with_context(
            &mut candidate,
            trace_start,
            BTreeSet::new(),
            Vec::new(),
            Some(&scene.footprint),
        )?;
        let score = scored.guided.score;
        frontier[parent_idx].rank.credit(&score);
        max_depth_reached = max_depth_reached.max(next_depth);

        let mut observation = Observation::at(candidate.now());
        let mut failure = search.judging.detect_at(&mut candidate, observation)?.0;

        let child_state = if let Some((_, fp)) = &mid_saved {
            *fp
        } else if failure.is_none()
            && candidate.finished().is_none()
            && next_depth < config.max_depth
        {
            state_fingerprint(&mut candidate, trace_start)?
        } else {
            0
        };
        let duplicate_in_frontier = frontier
            .iter()
            .filter(|n| n.state_hash == child_state)
            .count();
        let is_new_state = duplicate_in_frontier == 0 && !state_visits.contains_key(&child_state);

        // Save child branch if live, under max_depth, and novel (or a new
        // observational state, or periodic exploration avoiding duplicate states).
        let keep_child = failure.is_none()
            && candidate.finished().is_none()
            && next_depth < config.max_depth
            && (score.brand_new > 0
                || is_new_state
                || (duplicate_in_frontier == 0 && rng.chance(1, 4))
                || rng.chance(1, 16));
        let mut saved_for_judge: Option<(Branch<M::Snapshot>, u64)> = None;
        let mut saved_child = false;
        let can_judge = config.judging.finish_break.is_some() || !config.no_break_window.is_zero();
        let periodic_judge = config.judge_every > 0 && (step + 1) % config.judge_every == 0;

        if keep_child {
            let saved = if let Some((branch, fp)) = mid_saved.take() {
                while frontier.len() >= config.max_frontier {
                    if evict_coldest(&mut frontier, &state_visits) {
                        branches_evicted += 1;
                    } else {
                        break;
                    }
                }
                Some((branch, fp))
            } else {
                while frontier.len() >= config.max_frontier {
                    if evict_coldest(&mut frontier, &state_visits) {
                        branches_evicted += 1;
                    } else {
                        break;
                    }
                }
                let mut evictions = 0usize;
                loop {
                    match candidate.save() {
                        Ok(branch) => break Some((branch, child_state)),
                        Err(err) if is_transient_invalid_checkpoint(&err) => break None,
                        Err(err) if is_store_full(&err) && evictions < 3 => {
                            if evict_coldest(&mut frontier, &state_visits) {
                                branches_evicted += 1;
                                evictions += 1;
                            } else {
                                break None;
                            }
                        }
                        Err(err) if is_store_full(&err) => break None,
                        Err(err) => return Err(err),
                    }
                }
            };
            if let Some((branch, fp)) = saved {
                branches_saved += 1;
                saved_child = true;
                if can_judge && periodic_judge {
                    // Clone-free: keep the child in frontier and judge `candidate` directly!
                    saved_for_judge = Some((branch, fp));
                } else {
                    frontier.push(Node {
                        branch,
                        step: step + 1,
                        rank: Rank::from_score(next_depth, &score),
                        state_hash: fp,
                    });
                }
            }
        } else {
            drop(mid_saved);
        }

        // Judge `candidate` in place on leaves, unkept live trajectories, or
        // periodic judge steps before dropping it so silent invariant
        // violations are never discarded unjudged.
        let mut judge_pc_new = 0usize;
        if failure.is_none() && candidate.finished().is_none() && can_judge {
            let should_judge = saved_for_judge.is_some()
                || !saved_child
                || next_depth >= config.max_depth
                || periodic_judge;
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
            bandit.credit_novelty(
                &faults,
                &score,
                scored.code_new + judge_pc_new,
                failure.as_ref(),
            );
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
        if let Some((branch, fp)) = saved_for_judge.filter(|_| judged.failure.is_none()) {
            frontier.push(Node {
                branch,
                step: step + 1,
                rank: Rank::from_score(next_depth, &score),
                state_hash: fp,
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
    fn verbose_zero_novelty_child_rank_excludes_repeated_score() {
        let mut novelty = Novelty::new();
        let verbose: BTreeSet<u64> = (0..200).collect();
        let _ = novelty.observe(&verbose);
        let repeated_only = novelty.observe(&verbose);
        assert_eq!(repeated_only.brand_new, 0);
        assert!(repeated_only.repeated > 10.0);

        let child_rank = Rank::from_score(1, &repeated_only);
        assert_eq!(child_rank.score, 0.0);

        let novel = NoveltyScore {
            brand_new: 1,
            score: 2.0,
            repeated: 0.0,
            total_features: 1,
        };
        let novel_rank = Rank::from_score(1, &novel);
        assert_eq!(
            pick_node([child_rank, novel_rank], 5, &mut Rng::new(7)),
            1,
            "novel child must outrank verbose zero-novelty child"
        );
    }

    #[test]
    fn pick_node_deprioritizes_frequently_visited_duplicate_states() {
        let hot_dup = (Rank::new(1, 4.0), 10);
        let fresh_state = (Rank::new(1, 4.0), 0);
        assert_eq!(
            pick_node_with_states([hot_dup, fresh_state], 5, &mut Rng::new(1)),
            1
        );
    }

    #[test]
    fn evict_coldest_drops_duplicate_quiescent_state_before_unique_node() {
        let dup_val = eviction_priority(Rank::new(1, 3.0), 4, 1);
        let unique_val = eviction_priority(Rank::new(1, 3.0), 0, 0);
        assert!(dup_val < unique_val, "{dup_val} < {unique_val}");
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
