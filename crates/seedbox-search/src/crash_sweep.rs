//! Systematic CoW Crash-Disk Fork Sweeper (ALICE / CrashMonkey style).
//!
//! Runs the clean workload once taking periodic checkpoints, then picks
//! write-active timestamps across the workload and forks every structured
//! [`CrashDiskMode`] (`AllLost`, `PrefixPermille`, `SuffixPermille`,
//! `DropWindowPermille`, `Tear4k`, plus optional mid-recovery double-crash)
//! from the nearest CoW checkpoint in one tight loop.
use crate::{
    add_duration,
    faults::{build_crash_disk_span, build_crash_recovery_disk_span, running_targets, FaultKind},
    first_hit::{FirstHit, FirstHitClock},
    repro::Judging,
    search::{
        checkpoint_before_index, finished_cleanly, is_store_full, is_transient_invalid_checkpoint,
        judging_at_ready,
    },
    sub_duration, triage_failure, Failure, FailureClass, FailureTriage, Observation, World,
};
use seedbox_branch::{Branch, Entry, Error as BranchError, Program, Restore, Run, Stop, Trace};
use seedbox_driver::{
    driver::{EventKind, MachineId},
    pv::CrashDiskMode,
};
use seedbox_machine::machine::{EvidenceDisposition, Timestamp};
use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant};

#[derive(Clone, Debug)]
pub struct CrashSweepConfig {
    /// Simulated time to scout for write activity after `ready`, as in every
    /// other arm: a sweep of a slow-booting cluster must not shrink because
    /// boot ate the window.
    pub horizon: Duration,
    pub probe_window: Duration,
    pub checkpoint_interval: Duration,
    /// Number of crash timestamps evenly sampled across the active write window.
    pub crash_points: usize,
    /// Downtime between Crash and Reboot for each probe.
    pub crash_duration: Duration,
    /// Also probe crash-during-recovery (`Crash(mode) -> Reboot -> Crash(AllLost) 40ms later -> Reboot`).
    pub double_crash: bool,
    /// Structured crash modes to sweep at every `(timestamp, target)` point.
    pub modes: Vec<CrashDiskMode>,
    /// The most forks to run. Each point gets its share of them, starting with
    /// the mode after the last one tried. `None` runs every mode at every point.
    pub max_probes: Option<usize>,
    pub stop_on_first_failure: bool,
    /// How every attempt reaches a verdict. Shrinking and any saved reproducer
    /// re-judge a finding with the same value.
    pub judging: Judging,
}

impl Default for CrashSweepConfig {
    fn default() -> Self {
        Self {
            judging: Judging {
                ready_timeout: Duration::from_secs(15),
                ..Judging::default()
            },
            horizon: Duration::from_secs(12),
            probe_window: Duration::from_secs(20),
            checkpoint_interval: Duration::from_millis(500),
            crash_points: 4,
            crash_duration: Duration::from_millis(40),
            double_crash: true,
            modes: default_crash_modes(),
            max_probes: None,
            stop_on_first_failure: false,
        }
    }
}

pub fn default_crash_modes() -> Vec<CrashDiskMode> {
    vec![
        CrashDiskMode::AllLost,
        CrashDiskMode::PrefixPermille { permille: 250 },
        CrashDiskMode::PrefixPermille { permille: 500 },
        CrashDiskMode::PrefixPermille { permille: 750 },
        CrashDiskMode::SuffixPermille { permille: 500 },
        CrashDiskMode::DropWindowPermille {
            start_permille: 250,
            drop_permille: 250,
        },
        CrashDiskMode::Tear4k { keep_upper: false },
        CrashDiskMode::Tear4k { keep_upper: true },
    ]
}

pub fn mode_label(mode: CrashDiskMode) -> String {
    match mode {
        CrashDiskMode::AllLost => "all-lost".to_owned(),
        CrashDiskMode::PrefixPermille { permille } => format!("prefix-{permille}"),
        CrashDiskMode::SuffixPermille { permille } => format!("suffix-{permille}"),
        CrashDiskMode::DropWindowPermille {
            start_permille,
            drop_permille,
        } => format!("drop-{start_permille}+{drop_permille}"),
        CrashDiskMode::Tear4k { keep_upper } => {
            if keep_upper {
                "tear4k-upper".to_owned()
            } else {
                "tear4k-lower".to_owned()
            }
        }
    }
}

#[derive(Debug)]
pub struct CrashSweepHit {
    pub target: MachineId,
    pub at: Timestamp,
    pub mode: CrashDiskMode,
    pub double_crash: bool,
    pub failure: Failure,
    pub triage: FailureTriage,
    pub program: Program,
    pub until: Timestamp,
    pub wall: Duration,
}

/// One forked world: which timestamp, target and mode it crashed with.
#[derive(Clone, Debug)]
pub struct CrashSweepProbe {
    pub at: Timestamp,
    pub target: MachineId,
    pub mode: CrashDiskMode,
    pub double_crash: bool,
    pub failed: bool,
    pub rewind_to: Timestamp,
    /// Where it was judged, whether that reached a verdict, and the signature of
    /// any failure.
    pub until: Timestamp,
    pub decided: bool,
    pub signature: Option<String>,
    pub wall: Duration,
}

/// The fault a fork makes, as other arms name it.
pub fn crash_kind(mode: CrashDiskMode, double_crash: bool) -> FaultKind {
    if double_crash {
        return FaultKind::CrashRecovery;
    }
    match mode {
        CrashDiskMode::AllLost => FaultKind::Crash,
        CrashDiskMode::PrefixPermille { .. } => FaultKind::CrashPrefix,
        CrashDiskMode::SuffixPermille { .. } => FaultKind::CrashSuffix,
        CrashDiskMode::DropWindowPermille { .. } => FaultKind::CrashDropWindow,
        CrashDiskMode::Tear4k { .. } => FaultKind::CrashTear4k,
    }
}

#[derive(Debug)]
pub struct CrashSweepReport {
    pub ready_at: Timestamp,
    /// How the run without a crash came out.
    pub scout_end: Timestamp,
    pub scout_decided: bool,
    pub first_hit: Option<FirstHit>,
    pub scout_wall: Duration,
    pub checkpoints_taken: usize,
    pub probes_run: usize,
    /// Every fork in the order it ran, so "every mode at every point, rotating
    /// the target" is a claim about this list rather than about a total.
    pub probes: Vec<CrashSweepProbe>,
    pub decided: usize,
    pub hits_by_mode: BTreeMap<String, usize>,
    pub unique_hits: Vec<CrashSweepHit>,
    pub total_wall: Duration,
}

/// One post-ready service activity observation extracted from the clean scout
/// run (log lines, lifecycle transitions, guest breakpoints, or network TX
/// bursts) used to align crash timestamps and target selection with active
/// workload phases instead of idle tails.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ActivityEvent {
    at: Timestamp,
    machine: MachineId,
    weight: u8,
}

/// Keywords indicative of persistence, WAL, replication, or state-mutation
/// work in service logs. Matching lines receive higher sampling weight so
/// crash points prefer write bursts over generic heartbeat/idle output.
const WRITE_ACTIVITY_KEYWORDS: &[&str] = &[
    "write",
    "flush",
    "fsync",
    "sync",
    "wal",
    "commit",
    "append",
    "compact",
    "snapshot",
    "checkpoint",
    "raft",
    "elect",
    "leader",
    "apply",
    "persist",
    "journal",
    "segment",
    "batch",
    "recover",
    "rejoin",
    "store",
    "txn",
    "put",
    "insert",
];

fn is_write_activity(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    WRITE_ACTIVITY_KEYWORDS.iter().any(|kw| lower.contains(kw))
}

fn collect_activity_events(
    trace: &Trace,
    ready_at: Timestamp,
    scout_end: Timestamp,
    tx_activity: &[ActivityEvent],
) -> Vec<ActivityEvent> {
    let mut events = Vec::new();
    for rec in trace.records() {
        if rec.at <= ready_at || rec.at >= scout_end {
            continue;
        }
        match &rec.entry {
            Entry::Event(kind) => {
                if let EventKind::BreakHit { machine, .. } = kind.as_ref() {
                    if *machine != MachineId::ORACLE {
                        events.push(ActivityEvent {
                            at: rec.at,
                            machine: *machine,
                            weight: 4,
                        });
                    }
                }
            }
            Entry::Line { text, .. } => {
                if let Some(machine) = rec.machine.filter(|&m| m != MachineId::ORACLE) {
                    let weight = if is_write_activity(text) { 3 } else { 1 };
                    events.push(ActivityEvent {
                        at: rec.at,
                        machine,
                        weight,
                    });
                }
            }
            Entry::Transition { .. } => {
                if let Some(machine) = rec.machine.filter(|&m| m != MachineId::ORACLE) {
                    events.push(ActivityEvent {
                        at: rec.at,
                        machine,
                        weight: 2,
                    });
                }
            }
            Entry::Ready | Entry::Exit { .. } => {}
        }
    }
    for &ev in tx_activity {
        if ev.at > ready_at && ev.at < scout_end && ev.machine != MachineId::ORACLE {
            events.push(ev);
        }
    }
    events.sort_by(|a, b| {
        a.at.cmp(&b.at)
            .then_with(|| a.machine.index().cmp(&b.machine.index()))
            .then_with(|| b.weight.cmp(&a.weight))
    });
    events
}

/// Evenly sample `count` crash timestamps across the active write window, inset
/// a sixth of the scouted span at each end so no crash lands in startup or after
/// the workload has wound down. A single point lands in the middle.
pub fn sample_crash_points(
    ready_at: Timestamp,
    scout_end: Timestamp,
    count: usize,
) -> Vec<Timestamp> {
    let span_ns = scout_end.as_nanos().saturating_sub(ready_at.as_nanos());
    let lo_ns = ready_at.as_nanos().saturating_add(span_ns / 6);
    let hi_ns = scout_end.as_nanos().saturating_sub(span_ns / 6).max(lo_ns);
    let count = count.max(1);
    (0..count)
        .map(|i| {
            let frac = if count == 1 {
                0.5
            } else {
                i as f64 / (count - 1) as f64
            };
            Timestamp::from_nanos(lo_ns + ((hi_ns - lo_ns) as f64 * frac) as u64)
        })
        .collect()
}

/// Select `count` chronologically ordered crash timestamps aligned with
/// observed service activity bursts in `activity`, falling back to
/// [`sample_crash_points`] when the scout observed no post-ready service
/// activity.
fn select_activity_crash_points(
    ready_at: Timestamp,
    scout_end: Timestamp,
    count: usize,
    activity: &[ActivityEvent],
) -> Vec<Timestamp> {
    let count = count.max(1);
    if activity.is_empty() || scout_end <= ready_at {
        return sample_crash_points(ready_at, scout_end, count);
    }

    // Collapse multiple events at the same timestamp, keeping the strongest
    // signal weight per distinct timestamp so one noisy instant cannot skew
    // cumulative-weight strata.
    let mut buckets: Vec<(Timestamp, u64)> = Vec::new();
    for ev in activity {
        if let Some(last) = buckets.last_mut() {
            if last.0 == ev.at {
                last.1 = last.1.max(u64::from(ev.weight));
                continue;
            }
        }
        buckets.push((ev.at, u64::from(ev.weight)));
    }

    if buckets.len() < count {
        let mut selected: Vec<Timestamp> = buckets.iter().map(|(at, _)| *at).collect();
        for fallback in sample_crash_points(ready_at, scout_end, count) {
            if selected.len() >= count {
                break;
            }
            if !selected.contains(&fallback) {
                selected.push(fallback);
            }
        }
        while selected.len() < count {
            selected.push(sample_crash_points(ready_at, scout_end, 1)[0]);
        }
        selected.sort();
        return selected;
    }

    let n = buckets.len();
    let mut prefix = Vec::with_capacity(n);
    let mut acc = 0u64;
    for &(_, w) in &buckets {
        acc = acc.saturating_add(w);
        prefix.push(acc);
    }
    let total_w = acc.max(1);
    let mut selected = Vec::with_capacity(count);
    let mut lo = 0usize;
    for k in 0..count {
        let remaining_after = count - 1 - k;
        let max_hi = n - remaining_after;
        let hi = if k + 1 == count {
            n
        } else {
            let target_w = ((u128::from(total_w) * (k as u128 + 1)) / count as u128) as u64;
            let pos = prefix[lo..max_hi]
                .partition_point(|&w| w < target_w)
                .saturating_add(lo + 1);
            pos.clamp(lo + 1, max_hi)
        };
        let mid = lo + (hi - lo) / 2;
        let best_idx = (lo..hi)
            .max_by(|&a, &b| {
                buckets[a]
                    .1
                    .cmp(&buckets[b].1)
                    .then_with(|| b.abs_diff(mid).cmp(&a.abs_diff(mid)))
                    .then_with(|| b.cmp(&a))
            })
            .unwrap_or(lo);
        selected.push(buckets[best_idx].0);
        lo = hi;
    }
    selected
}

struct TargetSelection<'a> {
    ready_at: Timestamp,
    scout_end: Timestamp,
    total_points: usize,
    activity: &'a [ActivityEvent],
    target_hits: &'a BTreeMap<MachineId, usize>,
    stateless_targets: &'a BTreeSet<MachineId>,
}

/// Choose which live service to crash at `crash_at`. Prefers stateful services
/// once stateless ones are identified, aligns with whichever service was active
/// around `crash_at`, enforces full coverage across all eligible services, and
/// falls back to pure `pt_idx` rotation when no activity is observed.
fn select_target_for_point(
    targets: &[MachineId],
    pt_idx: usize,
    crash_at: Timestamp,
    ctx: &TargetSelection<'_>,
) -> MachineId {
    let stateful: Vec<MachineId> = targets
        .iter()
        .copied()
        .filter(|m| !ctx.stateless_targets.contains(m))
        .collect();
    let eligible = if stateful.is_empty() {
        targets
    } else {
        stateful.as_slice()
    };

    let remaining_points = ctx.total_points.saturating_sub(pt_idx).max(1);
    let uncovered: Vec<MachineId> = eligible
        .iter()
        .copied()
        .filter(|m| ctx.target_hits.get(m).copied().unwrap_or(0) == 0)
        .collect();
    let fair_share = ctx.total_points.div_ceil(eligible.len()).max(1);
    let allowed: Vec<MachineId> = if uncovered.len() >= remaining_points {
        uncovered
    } else {
        let under_cap: Vec<MachineId> = eligible
            .iter()
            .copied()
            .filter(|m| ctx.target_hits.get(m).copied().unwrap_or(0) < fair_share)
            .collect();
        if under_cap.is_empty() {
            eligible.to_vec()
        } else {
            under_cap
        }
    };

    let span_ns = ctx
        .scout_end
        .as_nanos()
        .saturating_sub(ctx.ready_at.as_nanos());
    let window_ns = (span_ns / (ctx.total_points.max(1) as u64 * 4)).clamp(1, 250_000_000);
    let crash_ns = crash_at.as_nanos();

    let mut best: Option<(MachineId, u64, u64, usize, usize)> = None;
    let mut any_activity = false;
    for &m in &allowed {
        let mut exact_w = 0u64;
        let mut near_w = 0u64;
        for ev in ctx.activity {
            if ev.machine != m {
                continue;
            }
            let diff = ev.at.as_nanos().abs_diff(crash_ns);
            if diff == 0 {
                exact_w = exact_w.saturating_add(u64::from(ev.weight));
                near_w = near_w.saturating_add(u64::from(ev.weight));
            } else if diff <= window_ns {
                near_w = near_w.saturating_add(u64::from(ev.weight));
            }
        }
        if exact_w > 0 || near_w > 0 {
            any_activity = true;
        }
        let hits = ctx.target_hits.get(&m).copied().unwrap_or(0);
        let pos = eligible.iter().position(|&e| e == m).unwrap_or(0);
        let rot_rank = (pos + eligible.len() - (pt_idx % eligible.len())) % eligible.len();
        let cand = (m, exact_w, near_w, hits, rot_rank);
        best = match best {
            None => Some(cand),
            Some(cur) => {
                let better = (
                    cand.1,
                    cand.2,
                    std::cmp::Reverse(cand.3),
                    std::cmp::Reverse(cand.4),
                ) > (
                    cur.1,
                    cur.2,
                    std::cmp::Reverse(cur.3),
                    std::cmp::Reverse(cur.4),
                );
                if better {
                    Some(cand)
                } else {
                    Some(cur)
                }
            }
        };
    }

    if !any_activity {
        let rotated = eligible[pt_idx % eligible.len()];
        if allowed.contains(&rotated) {
            return rotated;
        }
    }
    best.map_or(eligible[pt_idx % eligible.len()], |b| b.0)
}

/// Observe how long `target` took to reach `Entry::Ready` during the clean
/// scout boot, falling back to `fallback_ready_at` when no per-machine `Ready`
/// record is present.
fn observed_boot_duration(
    trace: &Trace,
    target: MachineId,
    fallback_ready_at: Timestamp,
) -> Duration {
    let nanos = trace
        .records()
        .find(|rec| rec.machine == Some(target) && matches!(rec.entry, Entry::Ready))
        .map_or(fallback_ready_at.as_nanos(), |rec| rec.at.as_nanos());
    Duration::from_nanos(nanos)
}

/// Calibrate the post-reboot double-crash window from the observed boot-to-`Ready`
/// duration so the second crash lands during post-boot WAL/journal replay rather
/// than kernel/init startup, while keeping the 40ms default on fast sub-5ms
/// unit-test worlds.
fn calibrate_recovery_boot_window(boot_duration: Duration) -> Duration {
    const DEFAULT_MS: u64 = 40;
    const FAST_TEST_THRESHOLD_MS: u64 = 5;
    const WAL_REPLAY_OFFSET_MS: u64 = 40;
    const MAX_WINDOW_MS: u64 = 500;

    if boot_duration <= Duration::from_millis(FAST_TEST_THRESHOLD_MS) {
        Duration::from_millis(DEFAULT_MS)
    } else {
        boot_duration
            .saturating_add(Duration::from_millis(WAL_REPLAY_OFFSET_MS))
            .clamp(
                Duration::from_millis(DEFAULT_MS),
                Duration::from_millis(MAX_WINDOW_MS),
            )
    }
}

/// Run a systematic structured crash-disk sweep across `(timestamp, target, mode)`.
pub fn crash_sweep<M: World>(
    mut scout: Run<M>,
    world: &mut impl Restore<M>,
    config: &CrashSweepConfig,
) -> Result<CrashSweepReport, BranchError<M::Error>> {
    if config.checkpoint_interval.is_zero() {
        return Err(BranchError::Held(
            "checkpoint_interval must be positive".into(),
        ));
    }
    let total_started = Instant::now();
    let scout_started = Instant::now();
    let (judging, unmeasurable) = judging_at_ready(&mut scout, config.judging.clone())?;
    if let Some(why) = unmeasurable {
        if judging.detect(&mut scout)?.0.is_none() {
            return Err(BranchError::Held(why));
        }
    }
    let ready_at = scout.now();
    let horizon_at = add_duration(ready_at, config.horizon);
    let mut checkpoints: Vec<Branch<M::Snapshot>> = Vec::new();
    checkpoints.push(scout.save()?);

    // Track per-machine network TX deltas across checkpoint intervals so even
    // stdout-silent RPC/storage servers expose active I/O phases without
    // enabling full frame capture on forked branches.
    let mut prev_tx: Vec<u64> = scout.barrier(|b| b.world_footprint())?.per_machine_sent;
    let mut prev_t = ready_at;
    let mut tx_activity: Vec<ActivityEvent> = Vec::new();

    while scout.finished().is_none() && scout.now() < horizon_at {
        let next = add_duration(scout.now(), config.checkpoint_interval).min(horizon_at);
        let stop = scout.advance(next)?;
        let cur_t = scout.now();
        let (view, fp) = scout.barrier(|b| Ok((b.view()?, b.world_footprint()?)))?;
        let cur_tx = fp.per_machine_sent;
        if cur_t > prev_t {
            let mid = Timestamp::from_nanos(
                prev_t.as_nanos() + cur_t.as_nanos().saturating_sub(prev_t.as_nanos()) / 2,
            );
            for m in &view.machines {
                if m.id == MachineId::ORACLE {
                    continue;
                }
                let idx = m.id.index();
                let cur = cur_tx.get(idx).copied().unwrap_or(0);
                let prev = prev_tx.get(idx).copied().unwrap_or(0);
                if cur > prev {
                    tx_activity.push(ActivityEvent {
                        at: mid,
                        machine: m.id,
                        weight: 1,
                    });
                }
            }
        }
        prev_tx = cur_tx;
        prev_t = cur_t;

        if matches!(stop, Stop::Finished(_)) || scout.now() >= horizon_at {
            break;
        }
        if let Ok(cp) = scout.save() {
            checkpoints.push(cp);
        }
    }
    // Without a crash the workload has to pass, or every fork fails the same way
    // and the sweep names the mode it happened to be trying.
    if let Some(failure) = judging.detect(&mut scout)?.0 {
        return Err(BranchError::Held(format!(
            "the workload fails with no crash at all, so a crash sweep cannot tell what a crash \
             broke: {}",
            failure.detail
        )));
    }
    let scout_end = scout.now();
    let scout_decided = finished_cleanly(&scout);
    let scout_wall = scout_started.elapsed();
    let (scout_program, scout_trace) = scout.into_parts();
    let scout_history = seedbox_branch::History {
        program: &scout_program,
        trace: &scout_trace,
    };

    let checkpoints_taken = checkpoints.len();
    let activity = collect_activity_events(&scout_trace, ready_at, scout_end, &tx_activity);
    let points = select_activity_crash_points(ready_at, scout_end, config.crash_points, &activity);

    let mut probes_run = 0usize;
    let mut probes = Vec::new();
    let mut decided = 0usize;
    let mut hits_by_mode: BTreeMap<String, usize> = BTreeMap::new();
    let mut seen_sigs: BTreeSet<String> = BTreeSet::new();
    let mut unique_hits: Vec<CrashSweepHit> = Vec::new();
    let mut target_hits: BTreeMap<MachineId, usize> = BTreeMap::new();
    let mut stateless_targets: BTreeSet<MachineId> = BTreeSet::new();
    let mut seq = 0usize;
    let mut hits = FirstHitClock::new(total_started);
    // The modes tried so far, over all points.
    let mut turns = 0usize;

    'points: for (pt_idx, &crash_at) in points.iter().enumerate() {
        let left = (config.max_probes).map(|max| max.saturating_sub(probes_run));
        if left == Some(0) {
            break;
        }
        // Whatever a point leaves over goes to the later ones.
        let last_here = left.map(|left| probes_run + left.div_ceil(points.len() - pt_idx));
        let rewind_to = sub_duration(crash_at, Duration::from_millis(5)).max(ready_at);
        // Crash points are strictly chronological: checkpoints strictly earlier
        // than this point's anchor will never be needed again, so drop them now
        // to reclaim CoW snapshot RAM for the per-point anchor below.
        let anchor_idx = checkpoint_before_index(&checkpoints, rewind_to);
        if anchor_idx > 0 {
            checkpoints.drain(..anchor_idx);
        }

        // Rewind once to `rewind_to`, inspect live targets, and keep this run
        // alive for the first mode while caching one point-local checkpoint for
        // the remaining modes at this timestamp (skipping repeated replays).
        let mut first_run = checkpoints[0].rewind(scout_history, rewind_to, world)?;
        let view = first_run.barrier(|b| b.view())?;
        let targets = running_targets(&view);
        if targets.is_empty() {
            drop(first_run);
            continue;
        }
        let target = select_target_for_point(
            &targets,
            pt_idx,
            crash_at,
            &TargetSelection {
                ready_at,
                scout_end,
                total_points: points.len(),
                activity: &activity,
                target_hits: &target_hits,
                stateless_targets: &stateless_targets,
            },
        );
        *target_hits.entry(target).or_insert(0) += 1;

        let boot_window =
            calibrate_recovery_boot_window(observed_boot_duration(&scout_trace, target, ready_at));

        let mut tasks = Vec::new();
        for &mode in &config.modes {
            let variants: &[bool] = if config.double_crash {
                &[false, true]
            } else {
                &[false]
            };
            for &is_double in variants {
                // Only run double-crash on AllLost + Tear4k(false) + Suffix(500)
                // to keep the matrix crisp and high-signal.
                if is_double
                    && !matches!(
                        mode,
                        CrashDiskMode::AllLost
                            | CrashDiskMode::SuffixPermille { .. }
                            | CrashDiskMode::Tear4k { keep_upper: false }
                    )
                {
                    continue;
                }
                seq += 1;
                let id = format!("cs{seq}");
                let span = if is_double {
                    build_crash_recovery_disk_span(
                        target,
                        mode,
                        crash_at,
                        config.crash_duration,
                        boot_window,
                        &id,
                    )
                } else {
                    build_crash_disk_span(target, mode, crash_at, config.crash_duration, &id)
                };
                if let Some(mut span) = span {
                    // Crash points favour breakpoint hits, and a machine held
                    // there takes a crash but refuses the disk mode.
                    span.start.at = rewind_to;
                    tasks.push((mode, is_double, span));
                }
            }
        }
        if tasks.is_empty() {
            drop(first_run);
            continue;
        }
        if last_here.is_some() {
            let first = turns % tasks.len();
            tasks.rotate_left(first);
        }

        // Save a temporary point-local checkpoint right at `rewind_to` so every
        // subsequent mode at this timestamp restores in O(1) without replaying
        // `[anchor.at(), rewind_to]` again. If the snapshot store is full and
        // `checkpoints[0]` is the only remaining scout checkpoint (strictly
        // before `rewind_to`), drop it and retry: `point_anchor` is strictly
        // closer for both this point and every later chronological point.
        let mut target_is_stateless = stateless_targets.contains(&target);
        let needs_point_anchor = tasks.len() > 1 && !(target_is_stateless && !config.double_crash);
        let mut point_anchor = if needs_point_anchor && rewind_to > checkpoints[0].at() {
            match first_run.save() {
                Ok(cp) => Some(cp),
                Err(err) if is_store_full(&err) && checkpoints.len() == 1 => {
                    checkpoints.remove(0);
                    Some(first_run.save()?)
                }
                Err(err) if is_store_full(&err) => None,
                // A machine is held at a breakpoint; each mode replays instead.
                Err(err) if is_transient_invalid_checkpoint(&err) => None,
                Err(err) => return Err(err),
            }
        } else {
            None
        };
        let mut initial_run = Some(first_run);
        let mut seen_disks: BTreeSet<(bool, Vec<Option<String>>)> = BTreeSet::new();
        let mut stateless_single_done = false;
        let mut stateless_double_done = false;

        for (mode, is_double, span) in tasks {
            if last_here.is_some_and(|last| probes_run >= last) {
                break;
            }
            turns += 1;
            if target_is_stateless
                && ((is_double && stateless_double_done) || (!is_double && stateless_single_done))
            {
                continue;
            }
            // `[crash, reboot]`, twice over for a double crash.
            let crashes: Vec<(Timestamp, Timestamp)> = span
                .middle
                .as_chunks::<2>()
                .0
                .iter()
                .map(|pair| {
                    (
                        add_duration(pair[0].at, Duration::from_nanos(1)),
                        pair[1].at,
                    )
                })
                .collect();
            let until = add_duration(crash_at, config.probe_window);

            let t0 = Instant::now();
            let mut branch = match initial_run.take() {
                Some(run) => run,
                None => match &point_anchor {
                    Some(cp) => cp.restore(world)?,
                    None => checkpoints[0].rewind(scout_history, rewind_to, world)?,
                },
            };
            branch.extend_pending(span.into_inputs())?;

            // Look at the disk just past each crash, before its reboot, when the
            // backend reports it. The mode also decides what the second crash of
            // a double leaves, so only a mode that left the same disk after every
            // crash (or any other mode, for a service without a disk) repeats a
            // run, and it skips the rest of its recovery window.
            let mut disks: Vec<Option<String>> = Vec::with_capacity(crashes.len());
            for &(after_crash, reboot_at) in &crashes {
                if after_crash >= reboot_at || after_crash >= until {
                    break;
                }
                let _ = branch.advance(after_crash)?;
                if branch.finished().is_some() {
                    break;
                }
                match branch.execution_evidence(target)? {
                    Some(ev) if ev.disposition != EvidenceDisposition::Live => {
                        let stateless = ev.disk.is_none();
                        disks.push(ev.disk);
                        if stateless {
                            break;
                        }
                    }
                    _ => break,
                }
            }
            let mut skipped_duplicate = false;
            if disks.last().is_some_and(Option::is_none) {
                target_is_stateless = true;
                stateless_targets.insert(target);
                let done = if is_double {
                    &mut stateless_double_done
                } else {
                    &mut stateless_single_done
                };
                skipped_duplicate = std::mem::replace(done, true);
            } else if disks.len() == crashes.len() {
                skipped_duplicate = !seen_disks.insert((is_double, disks));
            }
            if skipped_duplicate {
                drop(branch);
                continue;
            }

            probes_run += 1;
            let probe_idx = probes.len();
            probes.push(CrashSweepProbe {
                at: crash_at,
                target,
                mode,
                double_crash: is_double,
                failed: false,
                rewind_to,
                until,
                decided: false,
                signature: None,
                wall: Duration::ZERO,
            });
            let _ = branch.advance(until)?;
            let observed_at = branch.now();
            let observation = Observation {
                until: observed_at,
                judged: judging.judge_unfinished(&mut branch)?,
            };
            let maybe_fail = judging.detect_at(&mut branch, observation)?.0;
            let probe = &mut probes[probe_idx];
            probe.until = branch.now();
            probe.wall = t0.elapsed();
            if maybe_fail.is_some() || finished_cleanly(&branch) {
                probe.decided = true;
                decided += 1;
            }
            if let Some(failure) = maybe_fail {
                probe.failed = true;
                hits.record(probe_idx + 1, &failure);
                let triage = triage_failure(&failure);
                probe.signature = Some(triage.signature.clone());
                let lbl = if is_double {
                    format!("{}+double", mode_label(mode))
                } else {
                    mode_label(mode)
                };
                let sig = format!("{}::{}", lbl, triage.signature);
                if triage.class == FailureClass::ExpectedFailStopOnEio {
                    // A node that fail-stops on the disk error this mode
                    // injected is doing what it should, and the sweep does
                    // not report it. Counting it per mode anyway made
                    // `hits_by_mode` disagree with the hits themselves.
                    drop(branch);
                    continue;
                }
                *hits_by_mode.entry(lbl.clone()).or_insert(0) += 1;
                if seen_sigs.insert(sig) {
                    let (program, _) = branch.into_parts();
                    unique_hits.push(CrashSweepHit {
                        target,
                        at: crash_at,
                        mode,
                        double_crash: is_double,
                        failure,
                        triage,
                        program,
                        until,
                        wall: t0.elapsed(),
                    });
                    if config.stop_on_first_failure {
                        break 'points;
                    }
                    continue;
                }
            }
            drop(branch);
        }
        // If we dropped `checkpoints[0]` to make room for `point_anchor`, retain
        // `point_anchor` as the anchor for any subsequent chronological point.
        if let Some(cp) = point_anchor.take() {
            if pt_idx + 1 < points.len()
                && checkpoints.first().is_none_or(|first| first.at() > cp.at())
            {
                checkpoints.insert(0, cp);
            }
        }
    }

    Ok(CrashSweepReport {
        ready_at,
        scout_end,
        scout_decided,
        first_hit: hits.first(),
        scout_wall,
        checkpoints_taken,
        probes_run,
        probes,
        decided,
        hits_by_mode,
        unique_hits,
        total_wall: total_started.elapsed(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crash_points_are_evenly_spaced_inside_the_write_window() {
        let ready = Timestamp::from_nanos(1_000);
        let end = Timestamp::from_nanos(7_000);
        // A sixth of the 6000ns span is inset at each end, leaving [2000, 6000].
        assert_eq!(
            sample_crash_points(ready, end, 5)
                .iter()
                .map(|t| t.as_nanos())
                .collect::<Vec<_>>(),
            vec![2_000, 3_000, 4_000, 5_000, 6_000]
        );
        // One point lands in the middle of that window, and zero is one.
        assert_eq!(
            sample_crash_points(ready, end, 1)
                .iter()
                .map(|t| t.as_nanos())
                .collect::<Vec<_>>(),
            vec![4_000]
        );
        assert_eq!(sample_crash_points(ready, end, 0).len(), 1);
        // A workload that never got going still yields a point to crash at.
        assert_eq!(
            sample_crash_points(ready, ready, 3)
                .iter()
                .map(|t| t.as_nanos())
                .collect::<Vec<_>>(),
            vec![1_000, 1_000, 1_000]
        );
    }

    #[test]
    fn activity_sampling_hits_write_bursts_and_skips_idle_tails() {
        let ready = Timestamp::from_nanos(100_000_000);
        let end = Timestamp::from_nanos(10_000_000_000);
        // Two write bursts in [200ms, 400ms] and [2600ms, 2800ms], then 7.2s of
        // dead idle tail (plus one low-weight heartbeat at 8s).
        let mut activity = Vec::new();
        for i in 0..8u64 {
            activity.push(ActivityEvent {
                at: Timestamp::from_nanos((200 + i * 25) * 1_000_000),
                machine: MachineId::at(1),
                weight: 3,
            });
            activity.push(ActivityEvent {
                at: Timestamp::from_nanos((2_600 + i * 25) * 1_000_000),
                machine: MachineId::at(2),
                weight: 3,
            });
        }
        activity.push(ActivityEvent {
            at: Timestamp::from_nanos(8_000_000_000),
            machine: MachineId::at(1),
            weight: 1,
        });
        activity.sort_by_key(|e| e.at);

        let points = select_activity_crash_points(ready, end, 4, &activity);
        assert_eq!(points.len(), 4);
        assert!(
            points.windows(2).all(|w| w[0] < w[1]),
            "activity crash points must stay strictly chronological: {points:?}"
        );
        let in_burst1 = points
            .iter()
            .filter(|t| (200_000_000..=400_000_000).contains(&t.as_nanos()))
            .count();
        let in_burst2 = points
            .iter()
            .filter(|t| (2_600_000_000..=2_800_000_000).contains(&t.as_nanos()))
            .count();
        assert_eq!(in_burst1, 2, "expected 2 points in burst 1, got {points:?}");
        assert_eq!(in_burst2, 2, "expected 2 points in burst 2, got {points:?}");

        // Empty activity falls back identically to the uniform arithmetic grid.
        assert_eq!(
            select_activity_crash_points(ready, end, 4, &[]),
            sample_crash_points(ready, end, 4)
        );
    }

    #[test]
    fn target_selection_dealiases_active_service_while_covering_cluster() {
        let ready = Timestamp::from_nanos(100_000_000);
        let end = Timestamp::from_nanos(4_000_000_000);
        let targets = [MachineId::at(1), MachineId::at(2), MachineId::at(3)];
        let points = [
            Timestamp::from_nanos(500_000_000),
            Timestamp::from_nanos(1_500_000_000),
            Timestamp::from_nanos(2_500_000_000),
        ];
        // Active roles inverted relative to rigid `pt_idx % 3` rotation:
        // m3 writes at pt 0, m1 writes at pt 1, m2 writes at pt 2.
        let activity = vec![
            ActivityEvent {
                at: points[0],
                machine: MachineId::at(3),
                weight: 3,
            },
            ActivityEvent {
                at: points[1],
                machine: MachineId::at(1),
                weight: 3,
            },
            ActivityEvent {
                at: points[2],
                machine: MachineId::at(2),
                weight: 3,
            },
        ];
        let mut hits = BTreeMap::new();
        let stateless = BTreeSet::new();
        let mut chosen = Vec::new();
        for (idx, &at) in points.iter().enumerate() {
            let t = select_target_for_point(
                &targets,
                idx,
                at,
                &TargetSelection {
                    ready_at: ready,
                    scout_end: end,
                    total_points: points.len(),
                    activity: &activity,
                    target_hits: &hits,
                    stateless_targets: &stateless,
                },
            );
            *hits.entry(t).or_insert(0) += 1;
            chosen.push(t);
        }
        assert_eq!(
            chosen,
            vec![MachineId::at(3), MachineId::at(1), MachineId::at(2)]
        );

        // Even if only m1 ever logs, every service is still covered across 3 points.
        let m1_only: Vec<ActivityEvent> = points
            .iter()
            .map(|&at| ActivityEvent {
                at,
                machine: MachineId::at(1),
                weight: 3,
            })
            .collect();
        let mut hits2 = BTreeMap::new();
        let mut covered = BTreeSet::new();
        for (idx, &at) in points.iter().enumerate() {
            let t = select_target_for_point(
                &targets,
                idx,
                at,
                &TargetSelection {
                    ready_at: ready,
                    scout_end: end,
                    total_points: points.len(),
                    activity: &m1_only,
                    target_hits: &hits2,
                    stateless_targets: &stateless,
                },
            );
            *hits2.entry(t).or_insert(0) += 1;
            covered.insert(t);
        }
        assert_eq!(covered.len(), targets.len());
    }

    #[test]
    fn recovery_boot_window_calibrates_from_observed_boot_duration() {
        // Nanosecond/sub-5ms unit-test worlds preserve the 40ms default.
        assert_eq!(
            calibrate_recovery_boot_window(Duration::from_nanos(10)),
            Duration::from_millis(40)
        );
        assert_eq!(
            calibrate_recovery_boot_window(Duration::from_millis(5)),
            Duration::from_millis(40)
        );
        // A 125ms boot shifts the second crash past kernel/init into WAL replay (165ms).
        assert_eq!(
            calibrate_recovery_boot_window(Duration::from_millis(125)),
            Duration::from_millis(165)
        );
        // Slow boots clamp to 500ms so the recovery window stays bounded.
        assert_eq!(
            calibrate_recovery_boot_window(Duration::from_millis(900)),
            Duration::from_millis(500)
        );
    }
}
