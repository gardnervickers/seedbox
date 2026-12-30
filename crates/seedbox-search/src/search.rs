//! What every search arm does the same way: boot a world, walk it once without
//! a fault, look at a branch, judge it, and keep what it found.
//!
//! An arm decides which checkpoint to go back to, which fault to inject there
//! and when. Everything else belongs here, so that two arms can only differ in
//! those decisions.
use crate::{
    add_duration,
    bandit::TargetRole,
    coverage::{add_events, CoverageConfig, CoverageTracker, Guidance, Pc, PcDelta},
    faults::{
        all_service_targets, build_fault_with_connections, running_targets, FaultKind, FaultSpan,
    },
    first_hit::FirstHitClock,
    links::{extract_links, Link, LinkBook, Linked},
    outcome::{Outcome, ProbeRecord, Verdict},
    repro::Judging,
    shrink::{shrink, ShrinkConfig, ShrinkReport},
    signals::{
        extract_features, extract_metrics, Detector, GuidedScore, InterestingEvent, Novelty,
    },
    sub_duration, triage_failure, Failure, FailureClass, Observation, Rng, World,
};
use seedbox_branch::{Branch, Error as BranchError, History, Program, Restore, Run, Stop, Trace};
use seedbox_driver::driver::{Connection, FrameFact, MachineId, WorldFootprint, WorldView};
use seedbox_machine::machine::{ExitReason, Timestamp};
use std::{
    collections::{BTreeMap, BTreeSet},
    time::{Duration, Instant},
};

/// Minimum simulated-time gap before a repeated rewind target caches an
/// intermediate checkpoint.
const REWIND_CACHE_REPEAT_GAP_NS: u64 = 100_000_000;
/// Simulated-time gap large enough to justify caching on the very first rewind
/// (for example after checkpoint thinning on memory-heavy workloads).
const REWIND_CACHE_IMMEDIATE_GAP_NS: u64 = 1_000_000_000;
/// Cap on checkpoints retained inside one [`Walk`] (including cached anchors).
const MAX_WALK_CHECKPOINTS: usize = 16;

/// Whether a branch error indicates the PV CoW snapshot store reached its byte cap.
pub(crate) fn is_store_full<E: std::fmt::Display>(err: &BranchError<E>) -> bool {
    let text = err.to_string().to_ascii_lowercase();
    text.contains("quota") || text.contains("store is full") || text.contains("snapshot store")
}

/// Whether a speculative checkpoint save was refused because a machine is
/// transiently suspended at a guest breakpoint or held block request.
pub(crate) fn is_transient_invalid_checkpoint<E>(err: &BranchError<E>) -> bool {
    matches!(
        err,
        BranchError::Driver(seedbox_driver::driver::Error::InvalidCheckpoint(_))
    )
}

/// Drop every second intermediate checkpoint (preserving `checkpoints[0]` and
/// keeping evenly spread coverage across the timeline) to reclaim CoW pages.
pub(crate) fn thin_checkpoints<S>(checkpoints: &mut Vec<Branch<S>>) -> bool {
    if checkpoints.len() <= 2 {
        return false;
    }
    let before = checkpoints.len();
    let mut keep_idx = 0usize;
    checkpoints.retain(|_| {
        let keep = keep_idx == 0 || keep_idx.is_multiple_of(2);
        keep_idx += 1;
        keep
    });
    checkpoints.len() < before
}

/// What a new link scores: as much as a new log line.
const LINK_BONUS: f64 = 2.0;

/// Whether the workload ran to its end and its oracle was satisfied.
pub(crate) fn finished_cleanly<M: World>(run: &Run<M>) -> bool {
    matches!(run.finished(), Some(ExitReason::ProgramExit { code: 0 }))
}

/// Which findings an arm minimizes itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Shrink {
    Never,
    First,
    Every,
    OncePerSignature,
}

impl Shrink {
    pub fn first(enabled: bool) -> Self {
        if enabled {
            Self::First
        } else {
            Self::Never
        }
    }

    pub fn every(enabled: bool) -> Self {
        if enabled {
            Self::Every
        } else {
            Self::Never
        }
    }

    pub fn once_per_signature(enabled: bool) -> Self {
        if enabled {
            Self::OncePerSignature
        } else {
            Self::Never
        }
    }
}

/// Wait for this world's services and fill in its own `ready` mark. Everything
/// an arm tries goes back into this boot, so the mark is theirs too.
///
/// Also returns why this boot cannot be measured, if a required measurement has
/// no boundary here. That is not an answer on its own: a boot whose oracle,
/// property or service health has already failed is an attempt with a finding,
/// and only a boot that nothing decided is refused.
pub(crate) fn judging_at_ready<M: World>(
    run: &mut Run<M>,
    mut judging: Judging,
) -> Result<(Judging, Option<String>), BranchError<M::Error>> {
    let (readiness, ready) = judging.acquire_ready(run)?;
    judging.ready = ready;
    let unmeasurable = (judging.needs_ready_mark() && judging.ready.is_none()).then(|| {
        format!(
            "this world never reported every service ready ({readiness:?}), so the run-wide \
             checks have no window to measure; raise --ready-timeout-s or drop them"
        )
    });
    Ok((judging, unmeasurable))
}

/// The index of the latest checkpoint at or before `at`, or `0`.
pub(crate) fn checkpoint_before_index<S>(checkpoints: &[Branch<S>], at: Timestamp) -> usize {
    checkpoints
        .iter()
        .rposition(|branch| branch.at() <= at)
        .unwrap_or(0)
}

/// The latest checkpoint at or before `at`, or the first one.
pub(crate) fn checkpoint_before<S>(checkpoints: &[Branch<S>], at: Timestamp) -> &Branch<S> {
    &checkpoints[checkpoint_before_index(checkpoints, at)]
}

/// Maximum spaced occurrences kept per link kind so later protocol epochs
/// (e.g. post-compaction or post-election RPCs) are also targeted.
const MAX_LINK_EPOCHS: usize = 4;
/// Minimum simulated-time spacing between kept occurrences of the same link kind.
const LINK_EPOCH_SPACING_NS: u64 = 500_000_000;

/// What a fault can be aimed at in one world, now.
pub(crate) struct Scene {
    pub running: Vec<MachineId>,
    pub peers: Vec<MachineId>,
    pub connections: Vec<Connection>,
    /// Observational network/wire footprint at this exact branch point, used as
    /// the parent baseline for branch-delta wire scoring.
    pub footprint: WorldFootprint,
    /// The least latency the Driver lets a network fault have.
    min_latency_ns: u64,
}

impl Scene {
    pub fn of<M: World>(run: &mut Run<M>) -> Result<Self, BranchError<M::Error>> {
        let (view, connections, min_latency_ns, footprint) = run.barrier(|barrier| {
            Ok((
                barrier.view()?,
                barrier.all_connections()?,
                barrier.network_latency_ns()?,
                barrier.world_footprint()?,
            ))
        })?;
        Ok(Self {
            running: running_targets(&view),
            peers: all_service_targets(&view),
            connections,
            footprint,
            min_latency_ns,
        })
    }

    /// The machine an event happened on if it can take a fault, or any that can.
    pub fn target(&self, preferred: Option<MachineId>, rng: &mut Rng) -> Option<MachineId> {
        preferred
            .filter(|machine| self.running.contains(machine))
            .or_else(|| self.any(rng))
    }

    /// Pick a running peer service distinct from `preferred` when available,
    /// falling back to [`Self::target`].
    pub fn peer_target(&self, preferred: Option<MachineId>, rng: &mut Rng) -> Option<MachineId> {
        if let Some(machine) = preferred {
            let others: Vec<MachineId> = self
                .running
                .iter()
                .copied()
                .filter(|&candidate| candidate != machine)
                .collect();
            if !others.is_empty() {
                return Some(others[rng.range_usize(others.len())]);
            }
        }
        self.target(preferred, rng)
    }

    /// Pick a target machine according to `role` (`EventSelf` or `PeerReplica`).
    pub fn target_for_role(
        &self,
        preferred: Option<MachineId>,
        role: TargetRole,
        rng: &mut Rng,
    ) -> Option<MachineId> {
        match role {
            TargetRole::EventSelf => self.target(preferred, rng),
            TargetRole::PeerReplica => self.peer_target(preferred, rng),
        }
    }

    pub fn any(&self, rng: &mut Rng) -> Option<MachineId> {
        self.running
            .get(rng.range_usize(self.running.len()))
            .copied()
    }

    /// Any fault from `menu` that can be made here. One that cannot is taken off
    /// the menu and another drawn, so it does not cost the probe: a partition
    /// needs a peer, a dropped connection a live one.
    pub fn any_fault(
        &self,
        menu: &[FaultKind],
        target: MachineId,
        at: Timestamp,
        duration: Duration,
        id: &str,
        rng: &mut Rng,
    ) -> Option<(FaultKind, FaultSpan)> {
        let mut menu = menu.to_vec();
        while !menu.is_empty() {
            let kind = menu.swap_remove(rng.range_usize(menu.len()));
            if let Some(span) = self.fault(kind, target, at, duration, id, rng) {
                return Some((kind, span));
            }
        }
        None
    }

    /// `None` when this fault cannot be made here.
    pub fn fault(
        &self,
        kind: FaultKind,
        target: MachineId,
        at: Timestamp,
        duration: Duration,
        id: &str,
        rng: &mut Rng,
    ) -> Option<FaultSpan> {
        build_fault_with_connections(
            kind,
            target,
            &self.peers,
            &self.connections,
            self.min_latency_ns,
            at,
            duration,
            id,
            rng,
        )
    }
}

/// A run's checkpoints and the moments in it worth aiming at.
pub(crate) struct Walk<S> {
    pub checkpoints: Vec<Branch<S>>,
    /// Number of checkpoints captured during the walk before pruning/caching.
    pub checkpoints_taken: usize,
    pub program: Program,
    pub trace: Trace,
    pub events: Vec<InterestingEvent>,
    /// Upper bound on non-oracle service peers observed by the end of the walk.
    pub max_peers: usize,
    /// Deterministic count of rewinds aimed at each candidate cache timestamp,
    /// so we avoid paying checkpoint save cost for one-off targets.
    pub cache_visits: BTreeMap<u64, usize>,
    /// How far the run got.
    pub end: Timestamp,
}

/// A walk rewound to just before one of its moments.
pub(crate) struct Rewound<M: World> {
    pub run: Run<M>,
    pub at: Timestamp,
    /// Where the rewound run's own trace starts.
    pub trace_base: usize,
    pub scene: Scene,
    pub started: Instant,
}

impl<M: World> Rewound<M> {
    /// The attempt that adds `fault` here.
    pub fn aim(
        &self,
        parent: usize,
        depth: usize,
        event: &InterestingEvent,
        fault: (MachineId, FaultKind),
        fault_label: String,
    ) -> Aim {
        Aim {
            parent,
            depth,
            event: event.clone(),
            rewind_to: self.at,
            faults: vec![fault],
            fault_label,
            started: self.started,
        }
    }
}

impl<S> Walk<S> {
    /// Drop intermediate checkpoints that no event in `self.events` can ever
    /// rewind to (always retaining `checkpoints[0]` as the shrink anchor).
    pub fn prune_for_events(&mut self, max_lead: Duration) {
        self.prune_for_window(max_lead, Duration::ZERO);
    }

    /// Drop intermediate checkpoints outside `[event.at - max_lead, event.at + max_after]`
    /// for every event (always retaining `checkpoints[0]` as the shrink anchor).
    pub fn prune_for_window(&mut self, max_lead: Duration, max_after: Duration) {
        if self.checkpoints.len() <= 1 {
            return;
        }
        let root_at = self.checkpoints[0].at();
        let mut keep = vec![false; self.checkpoints.len()];
        keep[0] = true;
        for event in &self.events {
            let earliest = if event.exact && !event.is_break() {
                event.at
            } else {
                sub_duration(event.at, max_lead)
            }
            .max(root_at);
            let latest = add_duration(event.at, max_after).min(self.end).max(root_at);
            keep[checkpoint_before_index(&self.checkpoints, earliest)] = true;
            keep[checkpoint_before_index(&self.checkpoints, latest)] = true;
        }
        let mut idx = 0usize;
        self.checkpoints.retain(|_| {
            let k = keep[idx];
            idx += 1;
            k
        });
    }

    /// Go back to `lead_ns` before `event`, or to `event` itself if that is
    /// where `kind` belongs, but not to before the first checkpoint.
    ///
    /// When the nearest checkpoint is far behind the event's rewind window,
    /// opportunistically caches one intermediate checkpoint at the start of the
    /// event's look-back window (`event.at - max_lead_ns`) so subsequent probes
    /// targeting the same event skip replaying the long prefix.
    pub fn rewind_for_event<M: World<Snapshot = S>>(
        &mut self,
        event: &InterestingEvent,
        kind: FaultKind,
        lead_ns: u64,
        max_lead_ns: u64,
        world: &mut impl Restore<M>,
    ) -> Result<Rewound<M>, BranchError<M::Error>> {
        let offset_ns = if event.exact_for(kind) {
            0
        } else {
            -(lead_ns.min(i64::MAX as u64) as i64)
        };
        self.rewind_for_event_offset(event, offset_ns, max_lead_ns, world)
    }

    /// Go to `event.at + offset_ns` (negative = before the event, positive =
    /// into the active transition window after the event), clamped to
    /// `[checkpoints[0].at(), self.end]`.
    pub fn rewind_for_event_offset<M: World<Snapshot = S>>(
        &mut self,
        event: &InterestingEvent,
        offset_ns: i64,
        max_lead_ns: u64,
        world: &mut impl Restore<M>,
    ) -> Result<Rewound<M>, BranchError<M::Error>> {
        let root_at = self.checkpoints[0].at();
        let at = if offset_ns < 0 {
            sub_duration(event.at, Duration::from_nanos(offset_ns.unsigned_abs()))
                .max(root_at)
                .min(self.end)
        } else {
            // Keep positive in-phase offsets strictly before `self.end` when
            // `event.at < self.end` so we do not overshoot a workload's clean
            // exit before injecting the fault.
            let max_at = sub_duration(self.end, Duration::from_nanos(1))
                .max(event.at)
                .min(self.end)
                .max(root_at);
            add_duration(event.at, Duration::from_nanos(offset_ns as u64))
                .min(max_at)
                .max(root_at)
        };
        let started = Instant::now();
        let history = History {
            program: &self.program,
            trace: &self.trace,
        };
        let cp_idx = checkpoint_before_index(&self.checkpoints, at);
        let cp_at = self.checkpoints[cp_idx].at();
        let cache_lead = Duration::from_nanos(if event.exact && !event.is_break() {
            0
        } else {
            max_lead_ns
        });
        let cache_at = sub_duration(event.at, cache_lead).max(root_at).min(at);
        let gap_ns = cache_at.as_nanos().saturating_sub(cp_at.as_nanos());
        let visits = self.cache_visits.entry(cache_at.as_nanos()).or_insert(0);
        *visits += 1;
        let should_cache = self.checkpoints.len() < MAX_WALK_CHECKPOINTS
            && cache_at > cp_at
            && (gap_ns >= REWIND_CACHE_IMMEDIATE_GAP_NS
                || (*visits >= 2 && gap_ns >= REWIND_CACHE_REPEAT_GAP_NS));
        let mut run = if should_cache {
            let (run, cached) =
                self.checkpoints[cp_idx].rewind_caching(history, cache_at, at, world)?;
            if let Some(branch) = cached {
                if self.checkpoints[cp_idx].at() < branch.at() {
                    let pos = self
                        .checkpoints
                        .partition_point(|existing| existing.at() < branch.at());
                    if self
                        .checkpoints
                        .get(pos)
                        .is_none_or(|existing| existing.at() != branch.at())
                    {
                        self.checkpoints.insert(pos, branch);
                    }
                }
            }
            run
        } else {
            self.checkpoints[cp_idx].rewind(history, at, world)?
        };
        let trace_base = run.trace().len();
        let scene = Scene::of(&mut run)?;
        Ok(Rewound {
            run,
            at,
            trace_base,
            scene,
            started,
        })
    }
}

/// An attempt before anything is known of how it came out.
pub(crate) struct Aim {
    pub parent: usize,
    pub depth: usize,
    pub event: InterestingEvent,
    pub rewind_to: Timestamp,
    pub faults: Vec<(MachineId, FaultKind)>,
    pub fault_label: String,
    pub started: Instant,
}

/// How one branch came out.
pub(crate) struct Judged {
    pub scored: Scored,
    pub until: Timestamp,
    pub failure: Option<Failure>,
    pub decided: bool,
    pub kept: bool,
}

/// What a branch showed that nothing before it had.
#[derive(Clone)]
pub(crate) struct Scored {
    pub guided: GuidedScore,
    pub linked: Linked,
    pub code_new: usize,
}

/// Up to [`MAX_LINK_EPOCHS`] spaced moments for each kind of `links` since the
/// world was `ready`: its receiver can go before the message arrives, and its
/// sender once the receiver has acted on it.
pub(crate) fn message_events(
    links: &[Link],
    names: &[String],
    ready: Timestamp,
) -> Vec<InterestingEvent> {
    let mut epochs: BTreeMap<String, Vec<u64>> = BTreeMap::new();
    let mut events = Vec::new();
    for link in links.iter().filter(|link| link.sent >= ready) {
        let reason = link.by_kind(names);
        let sent_ns = link.sent.as_nanos();
        let kept = epochs.entry(reason.clone()).or_default();
        if kept.len() >= MAX_LINK_EPOCHS
            || kept
                .last()
                .is_some_and(|&last| sent_ns.saturating_sub(last) < LINK_EPOCH_SPACING_NS)
        {
            continue;
        }
        kept.push(sent_ns);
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
        add("sent", before.max(ready), link.to);
        if let Some((_, at)) = link.then {
            add("acted", at, link.from);
        }
    }
    events
}

/// One arm's search of one world: how it judges, what it has seen, and what it
/// has found.
pub(crate) struct Search {
    pub judging: Judging,
    pub ready_at: Timestamp,
    pub started: Instant,
    steps: usize,
    /// How much code had run when it was last asked what was new.
    known_code: usize,
    pub novelty: Novelty,
    pub coverage: CoverageTracker,
    links: LinkBook,
    /// Every machine's name in order, the oracle's first.
    names: Vec<String>,
    pub probes: Vec<ProbeRecord>,
    pub failures: Vec<Failure>,
    pub shrunk: Vec<ShrinkReport>,
    pub seen_signatures: BTreeSet<String>,
    shrunk_signatures: BTreeSet<String>,
    hits: FirstHitClock,
    unmeasurable: Option<String>,
    coverage_config: CoverageConfig,
    stop_on_first_failure: bool,
    shrink: Shrink,
}

/// Observational baseline returned by [`Search::prime_clean`].
pub(crate) struct CleanPrimed {
    pub view: WorldView,
    pub links: Vec<Link>,
    pub features: BTreeSet<u64>,
}

/// Pre-judge observational state captured right before [`Search::judge_with_pre_obs`]
/// so callers that inspect pre-judge state (such as `Atlas`) avoid repeating the
/// Driver barrier, feature extraction, and TCP/HTTP link extraction when judging
/// produces no additional execution or frames.
pub(crate) struct PreJudgeObs<'a> {
    pub footprint: &'a WorldFootprint,
    pub features: &'a BTreeSet<u64>,
    pub prefix_frames: Vec<FrameFact>,
    pub prefix_links: Option<&'a [Link]>,
}

impl Search {
    /// Wait for the world to come up. Also returns the code its boot ran.
    pub fn boot<M: World>(
        run: &mut Run<M>,
        judging: Judging,
        coverage_config: &CoverageConfig,
        stop_on_first_failure: bool,
        shrink: Shrink,
    ) -> Result<(Self, PcDelta), BranchError<M::Error>> {
        let started = Instant::now();
        run.record_frames();
        let (judging, unmeasurable) = judging_at_ready(run, judging)?;
        let mut coverage = CoverageTracker::new(coverage_config);
        let booted = coverage.observe(run.take_coverage()?);
        coverage.mark_boot_complete();
        let search = Self {
            judging,
            ready_at: run.now(),
            started,
            steps: 0,
            known_code: coverage.blocks(),
            novelty: Novelty::new(),
            coverage,
            links: LinkBook::default(),
            names: run.barrier(|b| Ok(b.world_footprint()?.per_machine_names))?,
            probes: Vec::new(),
            failures: Vec::new(),
            shrunk: Vec::new(),
            seen_signatures: BTreeSet::new(),
            shrunk_signatures: BTreeSet::new(),
            hits: FirstHitClock::new(started),
            unmeasurable,
            coverage_config: coverage_config.clone(),
            stop_on_first_failure,
            shrink,
        };
        Ok((search, booted))
    }

    /// Whether the boot itself failed, which ends the search with one attempt
    /// and one finding. A boot that cannot be measured is refused.
    pub fn boot_failed<M: World>(
        &mut self,
        run: &mut Run<M>,
    ) -> Result<bool, BranchError<M::Error>> {
        let failure = self.judging.detect(run)?.0;
        if let Some(why) = self.unmeasurable.take().filter(|_| failure.is_none()) {
            return Err(BranchError::Held(why));
        }
        let failed = failure.is_some();
        if let Some(failure) = failure {
            self.baseline_failure(failure);
            self.baseline(run.now(), true);
        }
        Ok(failed)
    }

    /// Every machine's name in order, the oracle's first.
    pub fn names(&self) -> &[String] {
        &self.names
    }

    /// Merge already-minimized signatures (e.g. from sibling `Atlas-Shared`
    /// lanes) so this search does not redundantly shrink them.
    pub fn seed_shrunk_signatures(&mut self, signatures: &BTreeSet<String>) {
        self.shrunk_signatures.extend(signatures.iter().cloned());
    }

    /// Signatures already minimized by this search (or seeded from siblings).
    pub fn shrunk_signatures(&self) -> &BTreeSet<String> {
        &self.shrunk_signatures
    }

    /// Keep a failure that needed no fault.
    pub fn baseline_failure(&mut self, failure: Failure) {
        self.hits.record(0, &failure);
        self.failures.push(failure);
    }

    /// Record the run without a fault as the attempt it is. Its findings are
    /// reported like any other, so leaving it out made a campaign report more
    /// hits than attempts.
    pub fn baseline(&mut self, until: Timestamp, decided: bool) {
        self.probes.push(ProbeRecord {
            step: 0,
            parent: 0,
            depth: 0,
            event: InterestingEvent {
                at: self.ready_at,
                machine: None,
                reason: "baseline".into(),
                exact: false,
            },
            rewind_to: self.ready_at,
            faults: Vec::new(),
            fault_label: "none".into(),
            verdict: Verdict {
                until,
                decided,
                failure: self.failures.first().map(|f| triage_failure(f).signature),
                score: 0.0,
                brand_new: 0,
                log_new: 0,
                wire_new: 0,
                linked: Linked::default(),
                code_new: 0,
                kept: true,
                elapsed: self.started.elapsed(),
            },
        });
    }

    pub fn links(&self) -> &LinkBook {
        &self.links
    }

    /// Count how this run without a fault has linked its services as seen.
    pub fn clean_links<M: World>(&mut self, run: &mut Run<M>) -> Vec<Link> {
        let frames = run.take_frames();
        let links = extract_links(run.trace(), 0, &frames);
        self.links.observe(&links, &self.names);
        links
    }

    /// Count the code this run without a fault has run as seen.
    pub fn clean_code<M: World>(&mut self, run: &mut Run<M>) -> Result<(), BranchError<M::Error>> {
        let ran = self.coverage.observe(run.take_coverage()?);
        self.novelty.prime_pcs(ran.pcs);
        self.known_code = self.coverage.blocks();
        Ok(())
    }

    /// Prime all observational signals (`WorldView`, trace features, `METRIC`
    /// peaks, `WorldFootprint` wire edges & residual watermarks, service links,
    /// and PCs) from an unfaulted run so the first faulted probe does not
    /// absorb clean-baseline signals as fault novelty.
    pub fn prime_clean<M: World>(
        &mut self,
        run: &mut Run<M>,
        from: usize,
        extra_pcs: &[Pc],
    ) -> Result<CleanPrimed, BranchError<M::Error>> {
        let (view, footprint) = run.barrier(|b| Ok((b.view()?, b.world_footprint()?)))?;
        let features = extract_features(run.trace(), from, Some(&view));
        let _ = self.novelty.observe_guided(
            Guidance::All,
            &features,
            &extract_metrics(run.trace(), from),
            Some(&footprint),
            extra_pcs,
        );
        self.novelty.prime_wire_footprint(&footprint);
        let links = self.clean_links(run);
        self.known_code = self.coverage.blocks();
        Ok(CleanPrimed {
            view,
            links,
            features,
        })
    }

    /// Run the world on for `horizon` without a fault, with a checkpoint every
    /// `interval`, and find the moments worth aiming at. What it does counts as
    /// seen from here on.
    pub fn walk<M: World>(
        &mut self,
        mut run: Run<M>,
        horizon: Duration,
        interval: Duration,
        detector: &Detector,
    ) -> Result<Walk<M::Snapshot>, BranchError<M::Error>> {
        if interval.is_zero() {
            return Err(BranchError::Held(
                "checkpoint_interval must be positive".into(),
            ));
        }
        let horizon_at = add_duration(self.ready_at, horizon);
        // The first checkpoint is at `ready`, so there is one before every event.
        let mut checkpoints = vec![run.save()?];
        let mut bursts = Vec::new();
        // One persistent failure is still one finding, however many checkpoints
        // the walk re-detects it at.
        let mut signatures = BTreeSet::new();
        while run.finished().is_none() && run.now() < horizon_at {
            let next = add_duration(run.now(), interval).min(horizon_at);
            let stop = run.advance(next)?;
            bursts.extend(self.coverage.observe_bursts(run.take_coverage()?));
            if let Some(failure) = self.judging.detect(&mut run)?.0 {
                if signatures.insert(triage_failure(&failure).signature) {
                    self.baseline_failure(failure);
                }
                if self.stop_on_first_failure {
                    break;
                }
            }
            if matches!(stop, Stop::Finished(_)) {
                break;
            }
            if run.now() < horizon_at {
                let saved = match run.save() {
                    Ok(cp) => Some(cp),
                    Err(err) if is_transient_invalid_checkpoint(&err) => None,
                    Err(err) if is_store_full(&err) => {
                        if thin_checkpoints(&mut checkpoints) {
                            match run.save() {
                                Ok(cp) => Some(cp),
                                Err(err)
                                    if is_store_full(&err)
                                        || is_transient_invalid_checkpoint(&err) =>
                                {
                                    None
                                }
                                Err(err) => return Err(err),
                            }
                        } else {
                            None
                        }
                    }
                    Err(err) => return Err(err),
                };
                if let Some(cp) = saved {
                    checkpoints.push(cp);
                }
            }
        }
        let decided = !self.failures.is_empty() || finished_cleanly(&run);
        self.baseline(run.now(), decided);

        let seen_pcs: Vec<Pc> = self.coverage.seen().iter().copied().collect();
        let primed = self.prime_clean(&mut run, 0, &seen_pcs)?;
        let max_peers = all_service_targets(&primed.view).len();
        let mut detector = detector.clone();
        detector.after_ns = detector.after_ns.max(self.ready_at.as_nanos());
        let mut events = detector.detect(run.trace(), 0);
        add_events(&mut events, bursts);
        if self.coverage_config.links {
            add_events(
                &mut events,
                message_events(&primed.links, &self.names, self.ready_at),
            );
        }
        let end = run.now();
        // This ends the Driver, so parked workers rewind in place.
        let (program, trace) = run.into_parts();
        let checkpoints_taken = checkpoints.len();
        Ok(Walk {
            checkpoints,
            checkpoints_taken,
            program,
            trace,
            events,
            max_peers,
            cache_visits: BTreeMap::new(),
            end,
        })
    }

    /// Score what a branch did since `trace_base`, scoring wire-protocol edges
    /// and residual counters by branch delta relative to `parent_footprint`
    /// when provided.
    pub fn score_with_context<M: World>(
        &mut self,
        run: &mut Run<M>,
        trace_base: usize,
        mut recovered: BTreeSet<Pc>,
        mut frames: Vec<FrameFact>,
        parent_footprint: Option<&WorldFootprint>,
    ) -> Result<Scored, BranchError<M::Error>> {
        let (view, footprint) = run.barrier(|b| Ok((b.view()?, b.world_footprint()?)))?;
        recovered.extend(self.coverage.observe(run.take_coverage()?).pcs);
        let pcs: Vec<Pc> = recovered.into_iter().collect();
        let mut guided = self.novelty.observe_guided_with_parent(
            self.coverage_config.guidance,
            &extract_features(run.trace(), trace_base, Some(&view)),
            &extract_metrics(run.trace(), trace_base),
            Some(&footprint),
            parent_footprint,
            &pcs,
        );
        if frames.is_empty() {
            frames = run.take_frames();
        } else {
            frames.extend(run.take_frames());
        }
        let links = extract_links(run.trace(), trace_base, &frames);
        let linked = self.links.observe(&links, &self.names);
        if self.coverage_config.links {
            for _ in 0..linked.new {
                guided.score.add(LINK_BONUS);
            }
        }
        let known = std::mem::replace(&mut self.known_code, self.coverage.blocks());
        Ok(Scored {
            guided,
            linked,
            code_new: self.known_code - known,
        })
    }

    /// Take a branch from where it stands to a verdict, scoring wire coverage
    /// relative to `parent_footprint`.
    pub fn judge_with_parent<M: World>(
        &mut self,
        run: &mut Run<M>,
        trace_base: usize,
        recovered: BTreeSet<Pc>,
        parent_footprint: Option<&WorldFootprint>,
    ) -> Result<Judged, BranchError<M::Error>> {
        self.judge_with_context(run, trace_base, recovered, Vec::new(), parent_footprint)
    }

    pub fn judge_with_context<M: World>(
        &mut self,
        run: &mut Run<M>,
        trace_base: usize,
        recovered: BTreeSet<Pc>,
        prefix_frames: Vec<FrameFact>,
        parent_footprint: Option<&WorldFootprint>,
    ) -> Result<Judged, BranchError<M::Error>> {
        // Where the run actually got to, which is not always where it was asked
        // to go: a run that finished early stopped sooner, and one that
        // overshot a window stopped later. A finding is observed here.
        let until = run.now();
        let judged = self.judging.judge_unfinished(run)?;
        let scored =
            self.score_with_context(run, trace_base, recovered, prefix_frames, parent_footprint)?;
        let failure = self
            .judging
            .detect_at(run, Observation { until, judged })?
            .0;
        Ok(Judged {
            scored,
            until,
            decided: failure.is_some() || finished_cleanly(run),
            failure,
            kept: false,
        })
    }

    /// Like [`Self::judge_with_context`], reusing pre-judge `WorldFootprint`,
    /// features, and extracted links whenever judging does not advance the run
    /// or emit additional frames.
    pub(crate) fn judge_with_pre_obs<M: World>(
        &mut self,
        run: &mut Run<M>,
        trace_base: usize,
        mut recovered: BTreeSet<Pc>,
        mut pre: PreJudgeObs<'_>,
        parent_footprint: Option<&WorldFootprint>,
    ) -> Result<Judged, BranchError<M::Error>> {
        let until = run.now();
        let judged = self.judging.judge_unfinished(run)?;
        let fresh_obs = if judged {
            let (view, fp) = run.barrier(|b| Ok((b.view()?, b.world_footprint()?)))?;
            let feats = extract_features(run.trace(), trace_base, Some(&view));
            Some((fp, feats))
        } else {
            None
        };
        let (footprint, features) = match &fresh_obs {
            Some((fp, feats)) => (fp, feats),
            None => (pre.footprint, pre.features),
        };
        recovered.extend(self.coverage.observe(run.take_coverage()?).pcs);
        let pcs: Vec<Pc> = recovered.into_iter().collect();
        let mut guided = self.novelty.observe_guided_with_parent(
            self.coverage_config.guidance,
            features,
            &extract_metrics(run.trace(), trace_base),
            Some(footprint),
            parent_footprint,
            &pcs,
        );
        let post_frames = run.take_frames();
        let fresh_links;
        let links: &[Link] = if post_frames.is_empty() {
            if let Some(pre_links) = pre.prefix_links {
                pre_links
            } else {
                fresh_links = extract_links(run.trace(), trace_base, &pre.prefix_frames);
                &fresh_links
            }
        } else {
            pre.prefix_frames.extend(post_frames);
            fresh_links = extract_links(run.trace(), trace_base, &pre.prefix_frames);
            &fresh_links
        };
        let linked = self.links.observe(links, &self.names);
        if self.coverage_config.links {
            for _ in 0..linked.new {
                guided.score.add(LINK_BONUS);
            }
        }
        let known = std::mem::replace(&mut self.known_code, self.coverage.blocks());
        let scored = Scored {
            guided,
            linked,
            code_new: self.known_code - known,
        };
        let failure = self
            .judging
            .detect_at(run, Observation { until, judged })?
            .0;
        Ok(Judged {
            scored,
            until,
            decided: failure.is_some() || finished_cleanly(run),
            failure,
            kept: false,
        })
    }

    /// Record an attempt and keep what it found, minimized from `root` if
    /// asked. Returns its number. The branch it ran has to be gone by now, or
    /// shrinking cannot rewind the workers in place.
    pub fn record<M: World>(
        &mut self,
        aim: Aim,
        judged: Judged,
        root: &Branch<M::Snapshot>,
        world: &mut impl Restore<M>,
    ) -> usize {
        self.steps += 1;
        let score = judged.scored.guided;
        self.probes.push(ProbeRecord {
            step: self.steps,
            parent: aim.parent,
            depth: aim.depth,
            event: aim.event,
            rewind_to: aim.rewind_to,
            faults: aim.faults,
            fault_label: aim.fault_label,
            verdict: Verdict {
                until: judged.until,
                decided: judged.decided,
                failure: (judged.failure.as_ref()).map(|f| triage_failure(f).signature),
                score: score.score.score,
                brand_new: score.score.brand_new,
                log_new: score.log_new,
                wire_new: score.wire_new,
                linked: judged.scored.linked,
                code_new: judged.scored.code_new,
                kept: judged.kept,
                elapsed: aim.started.elapsed(),
            },
        });
        if let Some(failure) = judged.failure {
            self.found(failure, root, world);
        }
        self.steps
    }

    /// Keep a failure attempt `step` found, minimized from `root` if asked. A
    /// service that stopped on an injected disk error did as it should, and is
    /// not worth minimizing.
    fn found<M: World>(
        &mut self,
        failure: Failure,
        root: &Branch<M::Snapshot>,
        world: &mut impl Restore<M>,
    ) {
        self.hits.record(self.steps, &failure);
        let triage = triage_failure(&failure);
        let minimize = triage.class != FailureClass::ExpectedFailStopOnEio
            && match self.shrink {
                Shrink::Never => false,
                Shrink::First if self.stop_on_first_failure => self.shrunk.is_empty(),
                Shrink::First | Shrink::Every | Shrink::OncePerSignature => {
                    !self.shrunk_signatures.contains(&triage.signature)
                }
            };
        if minimize {
            let config = ShrinkConfig {
                observation: failure.observed,
                judging: self.judging.clone(),
                ..ShrinkConfig::default()
            };
            if let Ok(mut report) = shrink(root, &failure, world, &config) {
                report.source_index = Some(self.failures.len());
                self.shrunk.push(report);
                self.shrunk_signatures.insert(triage.signature);
            }
        }
        self.failures.push(failure);
    }

    /// Whether the arm was told to stop at its first hit, and has one.
    pub fn done(&self) -> bool {
        self.stop_on_first_failure && self.hits.first().is_some()
    }

    pub fn finish(self) -> Outcome {
        Outcome {
            ready_at: self.ready_at,
            probes: self.probes,
            unique_features: self.novelty.unique_features(),
            links: self.links,
            first_hit: self.hits.first(),
            coverage: self.coverage,
            failures: self.failures,
            shrunk: self.shrunk,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_fault_aimed_at_a_message_is_due_before_it_is_routed() {
        let at = Timestamp::from_nanos;
        let link = |sent, then: Option<u64>| Link {
            from: MachineId::at(1),
            said: "get /tail".into(),
            sent: at(sent),
            to: MachineId::at(2),
            then: then.map(|then| ("200 ok".into(), at(then))),
        };
        let names = ["oracle", "n1", "s3-a"].map(str::to_owned);
        // One from before the world was ready, and a second of the same kind.
        let links = [
            link(5, Some(9)),
            link(100, Some(140)),
            link(300, Some(340)),
            link(400, None),
        ];
        let events: Vec<_> = (message_events(&links, &names, at(10)).iter())
            .map(|event| (event.at.as_nanos(), event.machine.unwrap().index()))
            .collect();
        assert_eq!(events, [(99, 2), (140, 1), (399, 2)]);
    }

    #[test]
    fn message_events_retains_spaced_multi_epoch_occurrences_up_to_cap() {
        let ms = |n: u64| Timestamp::from_nanos(n * 1_000_000);
        let link = |sent_ms: u64| Link {
            from: MachineId::at(1),
            said: "put /tier/snap".into(),
            sent: ms(sent_ms),
            to: MachineId::at(2),
            then: Some(("200 ok".into(), ms(sent_ms + 10))),
        };
        let names = ["oracle", "n1", "s3"].map(str::to_owned);
        // 100ms kept, 250ms skipped (<500ms), 700ms kept, 1300ms kept, 1900ms kept,
        // 2600ms skipped (cap = MAX_LINK_EPOCHS = 4).
        let links = [
            link(100),
            link(250),
            link(700),
            link(1_300),
            link(1_900),
            link(2_600),
        ];
        let sent_events: Vec<u64> = message_events(&links, &names, ms(50))
            .into_iter()
            .filter(|e| e.reason.starts_with("sent:"))
            .map(|e| e.at.as_nanos())
            .collect();
        assert_eq!(
            sent_events,
            vec![
                ms(100).as_nanos() - 1,
                ms(700).as_nanos() - 1,
                ms(1_300).as_nanos() - 1,
                ms(1_900).as_nanos() - 1,
            ]
        );
    }
}
