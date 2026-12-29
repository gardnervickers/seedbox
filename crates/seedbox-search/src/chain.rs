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
    bandit::{CellMeta, Cells},
    coverage::{add_events, CoverageConfig},
    faults::{all_service_targets, FaultKind},
    links::{extract_links, Link},
    outcome::Outcome,
    repro::Judging,
    search::{Scene, Search, Shrink, Walk},
    signals::{Detector, InterestingEvent},
    sub_duration, triage_failure, Rng, World,
};
use seedbox_branch::{Branch, Error as BranchError, Input, Restore, Run, Stop};
use seedbox_driver::driver::MachineId;
use seedbox_machine::machine::Timestamp;
use std::{
    collections::{BTreeMap, BTreeSet},
    time::Duration,
};

#[derive(Clone, Debug)]
pub struct ChainConfig {
    pub seed: u64,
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
    pub coverage: CoverageConfig,
    /// How every attempt reaches a verdict. Shrinking and any saved reproducer
    /// re-judge a finding with the same value.
    pub judging: Judging,
}

impl Default for ChainConfig {
    fn default() -> Self {
        Self {
            judging: Judging {
                ready_timeout: Duration::from_secs(15),
                ..Judging::default()
            },
            seed: 1,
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
            coverage: CoverageConfig::default(),
        }
    }
}

#[derive(Debug)]
pub struct ChainReport {
    pub outcome: Outcome,
    pub stage0_events: usize,
    pub stage1_screened: usize,
    pub stage1_promoted: usize,
    pub stage2_probes: usize,
    pub total_wall: Duration,
}

/// A healthy branch with one fault in it, for Stage 2 to go back into.
struct PromotedRoot<S> {
    /// The attempt that made it.
    step: usize,
    recovery: Walk<S>,
    fault1_kind: FaultKind,
    fault1_target: MachineId,
    fault1_label: String,
    stage0_reason: String,
    healed_at: Timestamp,
    /// Everything fault #1 schedules after its start.
    fault1_rest: Vec<Input>,
    net_novelty: f64,
}

/// Summary fields used for submodular Stage-1 root diversity selection.
#[derive(Clone, Copy, Debug)]
struct RootSummary<'a> {
    step: usize,
    fault1_kind: FaultKind,
    stage0_reason: &'a str,
    net_novelty: f64,
}

/// Greedy submodular selection of up to `max_roots` Stage-1 roots combining
/// net novelty with a diversity penalty against duplicate
/// `(fault1_kind, stage0_reason)` pairs (and shared fault kind / event reason).
fn select_diverse_root_indices(roots: &[RootSummary<'_>], max_roots: usize) -> Vec<usize> {
    if max_roots == 0 || roots.is_empty() {
        return Vec::new();
    }
    let target = max_roots.min(roots.len());
    let mut selected: Vec<usize> = Vec::with_capacity(target);
    let mut chosen = vec![false; roots.len()];
    for _ in 0..target {
        let mut best_idx: Option<usize> = None;
        let mut best_score = f64::NEG_INFINITY;
        for (idx, cand) in roots.iter().enumerate() {
            if chosen[idx] {
                continue;
            }
            let mut same_pair = 0usize;
            let mut same_fault = 0usize;
            let mut same_reason = 0usize;
            for &sel_idx in &selected {
                let sel = &roots[sel_idx];
                if sel.fault1_kind == cand.fault1_kind && sel.stage0_reason == cand.stage0_reason {
                    same_pair += 1;
                }
                if sel.fault1_kind == cand.fault1_kind {
                    same_fault += 1;
                }
                if sel.stage0_reason == cand.stage0_reason {
                    same_reason += 1;
                }
            }
            let penalty = 1.0
                + 2.0 * (same_pair as f64)
                + 0.5 * (same_fault as f64)
                + 0.5 * (same_reason as f64);
            let marginal = (1.0 + cand.net_novelty.max(0.0)) / penalty;
            let better = match best_idx {
                None => true,
                Some(prev) => {
                    marginal > best_score
                        || (marginal == best_score
                            && (cand.net_novelty > roots[prev].net_novelty
                                || (cand.net_novelty == roots[prev].net_novelty
                                    && cand.step < roots[prev].step)))
                }
            };
            if better {
                best_score = marginal;
                best_idx = Some(idx);
            }
        }
        let Some(idx) = best_idx else {
            break;
        };
        chosen[idx] = true;
        selected.push(idx);
    }
    selected
}

fn select_diverse_roots<S>(roots: &mut Vec<PromotedRoot<S>>, max_roots: usize) {
    if roots.len() <= max_roots {
        return;
    }
    let summaries: Vec<RootSummary<'_>> = roots
        .iter()
        .map(|r| RootSummary {
            step: r.step,
            fault1_kind: r.fault1_kind,
            stage0_reason: &r.stage0_reason,
            net_novelty: r.net_novelty,
        })
        .collect();
    let keep: BTreeSet<usize> = select_diverse_root_indices(&summaries, max_roots)
        .into_iter()
        .collect();
    let mut idx = 0usize;
    roots.retain(|_| {
        let kept = keep.contains(&idx);
        idx += 1;
        kept
    });
}

/// Exact Stage-2 events for recovery messages sent at or after `after`,
/// matching [`crate::search`]'s `message_events` rule: receiver at `sent - 1ns`
/// and sender when the receiver acted on it.
fn recovery_link_events(
    links: &[Link],
    names: &[String],
    after: Timestamp,
) -> Vec<InterestingEvent> {
    let mut seen = BTreeSet::new();
    let mut events = Vec::new();
    for link in links.iter().filter(|link| link.sent >= after) {
        let reason = link.by_kind(names);
        if !seen.insert(reason.clone()) {
            continue;
        }
        let mut add = |what: &str, at, machine| {
            events.push(InterestingEvent {
                at,
                machine: Some(machine),
                reason: format!("{what}:{reason}"),
                exact: true,
            });
        };
        // What is sent at one time is routed before a fault due then.
        let before = sub_duration(link.sent, Duration::from_nanos(1));
        add("sent", before.max(after), link.to);
        if let Some((_, at)) = link.then {
            add("acted", at.max(after), link.from);
        }
    }
    events
}

/// Order indices within a single reason bucket so early and late occurrences
/// are picked before interior duplicates.
fn spread_indices(indices: &[usize]) -> Vec<usize> {
    let mut out = Vec::with_capacity(indices.len());
    if indices.is_empty() {
        return out;
    }
    let mut lo = 0usize;
    let mut hi = indices.len() - 1;
    while lo <= hi {
        out.push(indices[lo]);
        if lo < hi {
            out.push(indices[hi]);
        }
        lo += 1;
        if hi == 0 {
            break;
        }
        hi -= 1;
    }
    out
}

/// Stratify and cap Stage-2 events per promoted root by reason rarity so one
/// chatty root with dozens of repeated log lines cannot starve a concise root
/// with a single critical snapshot or HTTP link event. The cap is the root's
/// share of the events the budget can try with every fault.
fn balanced_stage2_events(
    root_events: &[&[InterestingEvent]],
    stage2_probes: usize,
    fault_count: usize,
) -> Vec<(usize, usize)> {
    const MAX_PER_REASON: usize = 2;
    let num_roots = root_events.len();
    if num_roots == 0 {
        return Vec::new();
    }
    let affordable = stage2_probes.div_ceil(fault_count.max(1));
    let per_root_cap = if num_roots > 1 {
        affordable.div_ceil(num_roots).max(2)
    } else {
        affordable.clamp(4, 12)
    };

    let mut selected = Vec::new();
    for (root_idx, events) in root_events.iter().enumerate() {
        if events.is_empty() {
            continue;
        }
        let mut by_reason: BTreeMap<&str, (bool, Vec<usize>)> = BTreeMap::new();
        for (event_idx, event) in events.iter().enumerate() {
            let entry = by_reason
                .entry(event.reason.as_str())
                .or_insert_with(|| (false, Vec::new()));
            entry.0 |= event.exact;
            entry.1.push(event_idx);
        }
        // Rarest reasons first; exact link/breakpoint events win ties.
        let mut groups: Vec<(&str, bool, Vec<usize>)> = by_reason
            .into_iter()
            .map(|(reason, (exact, idxs))| (reason, exact, spread_indices(&idxs)))
            .collect();
        groups.sort_by(|a, b| {
            a.2.len()
                .cmp(&b.2.len())
                .then_with(|| b.1.cmp(&a.1))
                .then_with(|| a.0.cmp(b.0))
        });

        let mut picked = Vec::new();
        for round in 0..MAX_PER_REASON {
            if picked.len() >= per_root_cap {
                break;
            }
            for (_, _, idxs) in &groups {
                if picked.len() >= per_root_cap {
                    break;
                }
                if let Some(&event_idx) = idxs.get(round) {
                    picked.push(event_idx);
                }
            }
        }
        picked.sort_unstable();
        selected.extend(picked.into_iter().map(|event_idx| (root_idx, event_idx)));
    }
    selected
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
        if !keywords.iter().any(|k| k.eq_ignore_ascii_case(extra)) {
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
            stage0_events: 0,
            stage1_screened: 0,
            stage1_promoted: 0,
            stage2_probes: 0,
            total_wall: search.started.elapsed(),
            outcome: search.finish(),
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
        config.judging.clone(),
        &config.coverage,
        config.stop_on_first_failure,
        Shrink::first(config.auto_shrink),
    )?;
    if search.boot_failed(&mut run)? {
        return Ok(ChainReport::new(search));
    }
    let names = run.barrier(|b| Ok(b.world_footprint()?.per_machine_names))?;
    // Stage 0: clean scout with sparse checkpoints.
    let mut clean = search.walk(
        run,
        config.horizon,
        config.checkpoint_interval,
        &config.detector,
    )?;
    let clean_pcs = search.coverage.seen().clone();
    let lead_ns = u64::try_from(config.lead_time.as_nanos()).unwrap_or(30_000_000);
    clean.prune_for_events(Duration::from_nanos(lead_ns));

    let mut rng = Rng::new(config.seed);

    // Stage 1: Depth-1 Look-Back + Empty-Suffix Health Screen.
    let mut pairs = Vec::new();
    for event in 0..clean.events.len() {
        pairs.extend(config.faults.iter().map(|&kind| (event, kind)));
    }
    rng.shuffle(&mut pairs);
    let mut promoted: Vec<PromotedRoot<M::Snapshot>> = Vec::new();
    let mut stage1_screened = 0usize;
    for (pair, &(event_idx, kind)) in pairs.iter().enumerate() {
        // Count the roots screened, not the pairs looked at: a pair whose fault
        // cannot be made here screens nothing.
        if stage1_screened >= config.stage1_candidates || search.done() {
            break;
        }
        if kind.min_peers() > clean.max_peers {
            continue;
        }
        let event = clean.events[event_idx].clone();
        let mut back = clean.rewind_for_event(&event, kind, lead_ns, lead_ns, world)?;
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

        // Advance through fault #1 + recovery window, saving an initial
        // post-injection anchor at `save_from`, a pre-heal anchor before
        // `healed_at`, an anchor at `healed_at`, and sparse post-heal
        // checkpoints so Stage-2 rewinds never forward-clamp past early
        // recovery events even when `fault_duration < checkpoint_interval`.
        let recovery_end = add_duration(healed_at, config.recovery_window);
        let fault_span =
            Duration::from_nanos(healed_at.as_nanos().saturating_sub(back.at.as_nanos()));
        let max_settle = config.checkpoint_interval.min(Duration::from_millis(50));
        let settle_before_saving = if fault_span.is_zero() {
            if config.recovery_window.is_zero() {
                max_settle
            } else {
                max_settle.min((config.recovery_window / 2).max(Duration::from_nanos(1)))
            }
        } else {
            max_settle.min((fault_span / 2).max(Duration::from_nanos(1)))
        };
        let save_from = add_duration(back.at, settle_before_saving);
        let pre_heal_at =
            sub_duration(healed_at, config.lead_time.saturating_mul(2)).max(save_from);
        let anchors = [save_from, pre_heal_at, healed_at];
        let mut checkpoints: Vec<Branch<M::Snapshot>> = Vec::new();
        let mut recovery_pcs = BTreeSet::new();
        let mut bursts: Vec<InterestingEvent> = Vec::new();
        let run = &mut back.run;
        while run.finished().is_none() && run.now() < recovery_end {
            let mut next = add_duration(run.now(), config.checkpoint_interval).min(recovery_end);
            for anchor in anchors {
                if run.now() < anchor && anchor < next {
                    next = anchor;
                }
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

        // Capture Stage-2 events across both active degraded-quorum execution
        // (`[save_from, healed_at]`) and post-heal recovery (`[healed_at, recovery_end]`),
        // including exact HTTP/wire `--links` events when enabled without losing
        // frames before `search.judge_with_prefix_frames`.
        let mut events = recovery_detector(&config.detector, save_from.as_nanos())
            .detect(run.trace(), back.trace_base);
        add_events(&mut events, bursts);
        let prefix_frames = if config.coverage.links {
            let frames = run.take_frames();
            let links = extract_links(run.trace(), back.trace_base, &frames);
            add_events(&mut events, recovery_link_events(&links, &names, save_from));
            frames
        } else {
            Vec::new()
        };

        // Empty-suffix health screen: run to probe_window with NO further faults!
        // The recovery walk above can already have passed that point.
        let screen_until = add_duration(back.at, config.probe_window);
        if run.finished().is_none() && run.now() < screen_until {
            let _ = run.advance(screen_until)?;
        }
        let mut judged = search.judge_with_context(
            run,
            back.trace_base,
            recovery_pcs,
            prefix_frames,
            Some(&back.scene.footprint),
        )?;
        let max_peers = run.barrier(|b| Ok(all_service_targets(&b.view()?).len()))?;
        let end = run.now();
        let aim = back.aim(0, 1, &event, (target, kind), fault1_label.clone());
        let (program, trace) = back.run.into_parts();

        if let Some(failure) = &judged.failure {
            let signature = triage_failure(failure).signature;
            search.seen_signatures.insert(signature);
        }
        // Do NOT promote a broken depth-1 root to Stage 2! Only healthy ones
        // with at least one post-fault checkpoint and event.
        judged.kept = judged.failure.is_none() && !checkpoints.is_empty() && !events.is_empty();
        let (kept, score) = (judged.kept, judged.scored.guided.score);
        let step = search.record(aim, judged, &clean.checkpoints[0], world);
        if kept {
            let checkpoints_taken = checkpoints.len();
            let mut recovery = Walk {
                checkpoints,
                checkpoints_taken,
                program,
                trace,
                events,
                max_peers,
                cache_visits: std::collections::BTreeMap::new(),
                end,
            };
            let reach = Duration::from_nanos(lead_ns.saturating_mul(2));
            recovery.prune_for_window(reach, reach);
            let net_novelty = (score.score - score.repeated).max(0.0) + (score.brand_new as f64);
            promoted.push(PromotedRoot {
                step,
                recovery,
                fault1_kind: kind,
                fault1_target: target,
                fault1_label,
                stage0_reason: event.reason,
                healed_at,
                fault1_rest,
                net_novelty,
            });
            // Keep top `max_stage1_roots` by submodular net-novelty + diversity
            // score to bound snapshot RAM without monopolizing one fault/event pair.
            if promoted.len() > config.max_stage1_roots {
                select_diverse_roots(&mut promoted, config.max_stage1_roots);
            }
        }
    }

    for probe in &mut search.probes {
        let kept = promoted.iter().any(|root| root.step == probe.step);
        probe.verdict.kept &= probe.step == 0 || kept;
    }

    // Stage 2: Online UCB1 look-back into post-fault recovery events of healthy Stage-1 roots!
    // Drop Stage-0 intermediate checkpoints now that Stage 1 is done (keeping
    // `clean.checkpoints[0]` as the shrink root) to free CoW RAM for Stage 2.
    clean.checkpoints.truncate(1);
    let mut stage2_run = 0usize;
    let stage2_max_lead_ns = lead_ns.saturating_mul(2);
    if !search.done() {
        let root_events: Vec<&[InterestingEvent]> = promoted
            .iter()
            .map(|from| from.recovery.events.as_slice())
            .collect();
        let balanced =
            balanced_stage2_events(&root_events, config.stage2_probes, config.faults.len());
        let mut aims = Vec::with_capacity(balanced.len() * config.faults.len());
        for (event_id, (root, event)) in balanced.into_iter().enumerate() {
            let ev = &promoted[root].recovery.events[event];
            for &kind in &config.faults {
                aims.push((
                    (root, event, kind),
                    CellMeta {
                        event_id,
                        template: ev.reason.clone(),
                        fault: Some(kind),
                        exact: ev.exact,
                        has_machine: ev.machine.is_some(),
                    },
                ));
            }
        }
        let mut cells = Cells::with_meta(aims, lead_ns, false, &mut rng);
        while stage2_run < config.stage2_probes && !search.done() {
            let Some((cell, offset_ns, role)) = cells.choose_factorized(&mut rng) else {
                break;
            };
            let Some((from_idx, event_idx, kind)) = cells.get(cell) else {
                break;
            };
            if kind.min_peers() > promoted[from_idx].recovery.max_peers {
                cells.remove(cell);
                continue;
            }
            let event = promoted[from_idx].recovery.events[event_idx].clone();
            let mut back = promoted[from_idx].recovery.rewind_for_event_offset(
                &event,
                offset_ns,
                stage2_max_lead_ns,
                world,
            )?;
            let healed_at = promoted[from_idx].healed_at;
            if event.at >= healed_at
                && event
                    .machine
                    .is_some_and(|m| !back.scene.running.contains(&m))
            {
                // Fault #1 had this event's machine offline until `healed_at`
                // (and a reboot/restart at `healed_at` takes effect on the
                // quantum starting at `healed_at`). Rewind just past
                // `healed_at` so Stage 2 can hit the recovered target instead
                // of aiming while it is still down.
                let after_heal = add_duration(healed_at, Duration::from_nanos(1))
                    .min(promoted[from_idx].recovery.end);
                if after_heal > back.at {
                    let post_heal = InterestingEvent {
                        at: after_heal,
                        exact: true,
                        ..event.clone()
                    };
                    drop(back);
                    back = promoted[from_idx].recovery.rewind_for_event_offset(
                        &post_heal,
                        0,
                        stage2_max_lead_ns,
                        world,
                    )?;
                    back.at = back.at.max(back.run.now());
                }
            }
            let from = &promoted[from_idx];
            let target =
                pick_stage2_target(event.machine, from.fault1_target, &back.scene, &mut rng);
            let made = target.and_then(|target| {
                let (id, duration) = (format!("c2-{stage2_run}"), config.fault_duration);
                let span = back
                    .scene
                    .fault(kind, target, back.at, duration, &id, &mut rng)?;
                Some((target, span))
            });
            let Some((target, span)) = made else {
                cells.remove(cell);
                continue;
            };
            let fault_label = format!("{} -> {}", from.fault1_label, span.label);
            let mut next_inputs = span.into_inputs();
            // A rewind drops the inputs after it. If fault #1 had not finished
            // there, schedule the rest of it again: its last input alone does
            // not end every fault, since a crash-disk span reboots the machine
            // before it heals the disk mode.
            let delivered = back.run.program().delivered();
            let rest = from
                .fault1_rest
                .iter()
                .filter(|i| i.at >= back.at && !delivered.iter().any(|d| d.key == i.key));
            next_inputs.extend(rest.cloned());
            back.run.extend_pending(next_inputs)?;
            stage2_run += 1;

            let _ = back
                .run
                .advance(add_duration(back.at, config.probe_window))?;
            let judged = search.judge_with_parent(
                &mut back.run,
                back.trace_base,
                BTreeSet::new(),
                Some(&back.scene.footprint),
            )?;
            let aim = back.aim(from.step, 2, &event, (target, kind), fault_label);
            drop(back);

            cells.credit_factorized(
                cell,
                role,
                offset_ns,
                &judged.scored.guided.score,
                judged.failure.as_ref(),
                &mut search.seen_signatures,
            );
            search.record(aim, judged, &clean.checkpoints[0], world);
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn submodular_root_selection_penalizes_duplicate_fault_and_event_pairs() {
        let roots = [
            RootSummary {
                step: 1,
                fault1_kind: FaultKind::Crash,
                stage0_reason: "log:elect",
                net_novelty: 10.0,
            },
            RootSummary {
                step: 2,
                fault1_kind: FaultKind::Crash,
                stage0_reason: "log:elect",
                net_novelty: 9.5,
            },
            RootSummary {
                step: 3,
                fault1_kind: FaultKind::Partition,
                stage0_reason: "log:compact",
                net_novelty: 5.0,
            },
            RootSummary {
                step: 4,
                fault1_kind: FaultKind::DiskLatency,
                stage0_reason: "sent:n `put /snap` -> s3 `200 ok`",
                net_novelty: 4.0,
            },
        ];
        let picked = select_diverse_root_indices(&roots, 3);
        assert_eq!(
            picked,
            vec![0, 2, 3],
            "duplicate pair at index 1 must yield to diverse roots"
        );
    }

    #[test]
    fn balanced_stage2_events_prevents_chatty_root_from_starving_concise_root() {
        let make = |ns, reason: &str, exact| InterestingEvent {
            at: Timestamp::from_nanos(ns),
            machine: Some(MachineId::at(1)),
            reason: reason.to_owned(),
            exact,
        };
        let mut chatty: Vec<InterestingEvent> = (0..20)
            .map(|i| make(100 + i * 10, "log:recover", false))
            .collect();
        chatty.push(make(250, "log:snapshot", false));
        let concise = vec![make(180, "sent:n `put /tier/snap-#` -> s3 `200 ok`", true)];

        let selected = balanced_stage2_events(&[&chatty, &concise], 16, 4);
        let chatty_events: Vec<usize> = selected
            .iter()
            .filter(|&&(root, _)| root == 0)
            .map(|&(_, ev)| ev)
            .collect();
        let concise_events: Vec<usize> = selected
            .iter()
            .filter(|&&(root, _)| root == 1)
            .map(|&(_, ev)| ev)
            .collect();

        assert_eq!(
            concise_events,
            vec![0],
            "concise root must retain its event"
        );
        assert!(
            chatty_events.len() <= 2,
            "chatty root must be capped to prevent starvation: {chatty_events:?}"
        );
        assert!(
            chatty_events.contains(&20),
            "rare snapshot event in chatty root must be prioritized over 20 repeated recover logs: {chatty_events:?}"
        );
    }

    #[test]
    fn recovery_link_events_emit_exact_sent_and_acted_timestamps() {
        let names = ["oracle", "n1", "s3-a"].map(str::to_owned).to_vec();
        let links = vec![
            // Before `after` -> skipped.
            Link {
                from: MachineId::at(1),
                said: "put /early".into(),
                sent: Timestamp::from_nanos(50),
                to: MachineId::at(2),
                then: Some(("200 ok".into(), Timestamp::from_nanos(60))),
            },
            // At/after `after` -> kept as exact `sent - 1ns` on receiver and `acted` on sender.
            Link {
                from: MachineId::at(1),
                said: "put /tier/snap-#".into(),
                sent: Timestamp::from_nanos(200),
                to: MachineId::at(2),
                then: Some(("200 ok".into(), Timestamp::from_nanos(230))),
            },
            // Duplicate kind -> deduplicated.
            Link {
                from: MachineId::at(1),
                said: "put /tier/snap-#".into(),
                sent: Timestamp::from_nanos(400),
                to: MachineId::at(2),
                then: Some(("200 ok".into(), Timestamp::from_nanos(430))),
            },
        ];
        let events = recovery_link_events(&links, &names, Timestamp::from_nanos(100));
        assert_eq!(events.len(), 2, "{events:?}");
        assert!(events[0].exact && events[1].exact);
        assert_eq!(events[0].at, Timestamp::from_nanos(199));
        assert_eq!(events[0].machine, Some(MachineId::at(2)));
        assert!(
            events[0].reason.starts_with("sent:"),
            "{}",
            events[0].reason
        );
        assert_eq!(events[1].at, Timestamp::from_nanos(230));
        assert_eq!(events[1].machine, Some(MachineId::at(1)));
        assert!(
            events[1].reason.starts_with("acted:"),
            "{}",
            events[1].reason
        );
    }

    #[test]
    fn a_quiet_root_does_not_hide_the_other_roots_events() {
        let make = |ns, reason: &str| InterestingEvent {
            at: Timestamp::from_nanos(ns),
            machine: Some(MachineId::at(1)),
            reason: reason.to_owned(),
            exact: false,
        };
        // Ten different recovery moments beside a root with one.
        let rich: Vec<_> = (0..10)
            .map(|i| make(100 + i, &format!("log:kind{i}")))
            .collect();
        let quiet = vec![make(100, "log:elect")];
        let kept = balanced_stage2_events(&[&rich, &quiet], 1_000, 4);
        let rich_kept = kept.iter().filter(|(root, _)| *root == 0).count();
        assert_eq!(rich_kept, 10, "1000 probes, 4 faults, and only {rich_kept} of 10 distinct events can ever be aimed at");
    }
}
