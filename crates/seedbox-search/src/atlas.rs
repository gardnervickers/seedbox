//! Unified causal state-abstracted branching search (`Atlas` and deterministic
//! multi-lane `Atlas-Shared`).
//!
//! `Atlas` unifies clean-spine look-back (`scout` / `reallocate`), depth-2+
//! recovery chaining (`chain`), state-abstracted tree exploration (`explore`),
//! and disk-evidence crash deduplication (`crash_sweep`) into a single loop:
//!
//! 1. **Phase 0 (Clean Spine & Full Priming)**: Boot once, record per-service
//!    clean boot latency, walk `ready_at -> ready_at + horizon` taking sparse
//!    `(Branch, WorldFootprint)` checkpoints (`checkpoints[0]` permanently
//!    pinned at `ready_at`), track stateful persistent disks via
//!    [`Run::execution_evidence`], and prime all observational signals so
//!    routine baseline traffic earns zero novelty on faulted probes.
//! 2. **Unified Causal Trigger Extraction**: Extract rarity-weighted log
//!    milestones (priority structural keywords first), transitions, exact guest
//!    breakpoints ([`Happening::on`], skipping `MachineId::ORACLE`), ARM64 PC
//!    bursts, spaced multi-epoch HTTP/1 [`ServiceLink`](TriggerSource::ServiceLink)
//!    anchors, and [`DirtyDiskEpoch`](TriggerSource::DirtyDiskEpoch) anchors on
//!    both the clean spine and promoted child trajectories.
//! 3. **Factorized Marginal PUCT & Fault Physics**: Score `(trajectory, trigger,
//!    fault, target_role)` tuples using an Empirical-Bayes value estimate plus a
//!    4-term marginal exploration bonus (`template`, `trigger + abstract state`,
//!    `fault`, `cell`), apply signed fault-physics timing offsets and adaptive
//!    WAL-replay double-crash windows, and short-circuit duplicate post-crash
//!    `surviving_disk` digests without spending probe budget.
//! 4. **Dual-Phase Promotion & Always-Judge**: Capture degraded-quorum and
//!    post-heal child anchors under a 4-step quota-reclamation cascade, always
//!    judge every probe in place before dropping the live [`Run`], propagate
//!    undelivered ancestor fault tails on rewind, and promote healthy novel
//!    trajectories back into the pool.
//! 5. **Deterministic Multi-Lane `Atlas-Shared`**: Synchronize semantic
//!    [`FactorizedPosterior`] snapshots across lanes at fixed epoch boundaries
//!    (`sync_epoch_probes`), reducing [`EpochDelta`]s in strictly ascending
//!    `lane_slot` order so results are independent of host thread scheduling.
use crate::{
    add_duration,
    bandit::is_point_or_freeze_fault,
    coverage::{CoverageConfig, Pc},
    crash_sweep::default_crash_modes,
    events::{happenings, What},
    faults::{all_service_targets, build_crash_disk_span, build_crash_recovery_span, FaultKind},
    links::{extract_links, service_kind, Link},
    oracle_failure_tag,
    outcome::Outcome,
    repro::Judging,
    search::{
        checkpoint_before_index, finished_cleanly, is_store_full, is_transient_invalid_checkpoint,
        thin_checkpoints, Aim, PreJudgeObs, Scene, Search, Shrink,
    },
    signals::{extract_features, Detector, InterestingEvent},
    sub_duration, triage_failure, Failure, FailureClass, Rng, World,
};
use seedbox_branch::{
    Branch, Entry, Error as BranchError, History, Input, Program, Restore, Run, Stop, Trace,
};
use seedbox_driver::{
    driver::{MachineId, MachineState, WorldFootprint, WorldView},
    pv::CrashDiskMode,
};
use seedbox_engine_protocol::control::DiskOp;
use seedbox_machine::machine::{EvidenceDisposition, Timestamp};
use sha2::{Digest, Sha256};
use std::{
    cmp::Reverse,
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Condvar, Mutex},
    time::{Duration, Instant},
};

/// High-value structural keywords checked before generic `detector.keywords`
/// so lines like `"raft: starting snapshot"` classify under `"log:snapshot"`.
const PRIORITY_STRUCTURAL_KEYWORDS: &[&str] = &[
    "compact", "snapshot", "rotation", "rejoin", "catchup", "recover", "restore", "install",
    "elect", "leader", "failover",
];

/// Additional recovery keywords scanned on promoted child trajectories.
const RECOVERY_EXTRA_KEYWORDS: &[&str] = &[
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
];

/// Maximum spaced epochs retained per service-link kind on one trajectory.
const MAX_LINK_EPOCHS: usize = 3;
/// Minimum simulated-time gap before a repeated rewind target caches an anchor.
const REWIND_CACHE_REPEAT_GAP_NS: u64 = 100_000_000;
/// Simulated-time gap large enough to cache on the first rewind.
const REWIND_CACHE_IMMEDIATE_GAP_NS: u64 = 1_000_000_000;
/// Empirical-Bayes prior mean for unobserved marginal factors.
const PRIOR_MEAN: f64 = 1.0;

/// Configuration for single-lane `Atlas` or cooperative multi-lane `Atlas-Shared`.
#[derive(Clone, Debug)]
pub struct AtlasConfig {
    pub seed: u64,
    /// Clean spine horizon after `ready_at`.
    pub horizon: Duration,
    /// Spacing between sparse CoW checkpoints on the clean spine.
    pub checkpoint_interval: Duration,
    /// Base pre-event lead window for sustained environmental faults.
    pub lead_time: Duration,
    /// Nominal fault span duration before heal/reboot.
    pub fault_duration: Duration,
    /// Simulated observation window after fault injection before judging.
    pub probe_window: Duration,
    /// Total probe budget for this lane (excludes the Phase-0 clean spine).
    pub max_probes: usize,
    /// Maximum causal fault depth (`0` = clean spine, `1..=max_depth` = faulted).
    pub max_depth: usize,
    /// Maximum trajectories retained simultaneously (including clean spine at index 0).
    pub max_trajectories: usize,
    /// Cap on checkpoints stored per trajectory (including cached rewind anchors).
    pub max_checkpoints_per_trajectory: usize,
    /// Fault menu available to the selector.
    pub faults: Vec<FaultKind>,
    /// Structured crash-disk modes paired with `DirtyDiskEpoch` triggers.
    pub crash_modes: Vec<CrashDiskMode>,
    /// Keyword/cooldown config used for log trigger extraction.
    pub detector: Detector,
    pub stop_on_first_failure: bool,
    /// Uses `Shrink::OncePerSignature` internally when `true`.
    pub auto_shrink: bool,
    pub coverage: CoverageConfig,
    /// Verdict policy shared identically with `shrink` and saved `Reproducer`s.
    pub judging: Judging,
    /// Number of probes per deterministic synchronization epoch in `Atlas-Shared`.
    /// Ignored when `shared` is `None`.
    pub sync_epoch_probes: usize,
    /// Optional cooperative multi-lane epoch coordinator (`Atlas-Shared`).
    /// `None` runs standalone single-lane `Atlas`.
    pub shared: Option<Arc<SharedCampaignMemory>>,
    /// Stable slot index within `shared` (`0..total_slots`), used purely for
    /// canonical reduction ordering across deterministic epoch barriers.
    pub lane_slot: usize,
}

impl Default for AtlasConfig {
    fn default() -> Self {
        Self {
            seed: 1,
            horizon: Duration::from_secs(10),
            checkpoint_interval: Duration::from_secs(1),
            lead_time: Duration::from_millis(50),
            fault_duration: Duration::from_millis(500),
            probe_window: Duration::from_secs(15),
            max_probes: 16,
            max_depth: 3,
            max_trajectories: 8,
            max_checkpoints_per_trajectory: 12,
            faults: FaultKind::standard(),
            crash_modes: default_crash_modes(),
            detector: Detector::default(),
            stop_on_first_failure: true,
            auto_shrink: true,
            coverage: CoverageConfig::default(),
            judging: Judging {
                ready_timeout: Duration::from_secs(15),
                ..Judging::default()
            },
            sync_epoch_probes: 4,
            shared: None,
            lane_slot: 0,
        }
    }
}

/// Summary report returned by [`run_atlas`].
#[derive(Debug)]
pub struct AtlasReport {
    pub outcome: Outcome,
    /// Why the search stopped early, if it did after finding something. With
    /// nothing found, [`run_atlas`] returns the error itself.
    pub error: Option<String>,
    pub spine_end: Timestamp,
    pub checkpoints_taken: usize,
    pub triggers_extracted: usize,
    pub trajectories_promoted: usize,
    pub trajectories_evicted: usize,
    pub abstract_states_seen: usize,
    /// Structured crash-disk probes skipped via post-crash `surviving_disk` digest dedup.
    pub crash_modes_deduped: usize,
    pub scout_wall: Duration,
    pub search_wall: Duration,
}

/// Origin of a causal trigger, governing both timing physics and fault compatibility.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TriggerSource {
    /// Guest or host breakpoint (`EventKind::BreakHit`), machine recovered via `Happening::on()`.
    Breakpoint { name: String },
    /// Rare or structural log line milestone matched by priority keyword.
    LogMilestone { keyword: String },
    /// Driver lifecycle transition (`Crashed`, `Rebooted`, `Stopped`, etc.).
    Transition { label: String },
    /// First-translation ARM64 basic-block burst (`--pc-triggers`).
    PcBurst { blocks: usize },
    /// Causal service-to-service HTTP/1 or log-linked message (`links::extract_links`).
    ServiceLink { kind: String, phase: LinkPhase },
    /// Write-active persistent disk epoch observed on a stateful machine.
    DirtyDiskEpoch { op: DiskOp, nth: Option<u64> },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum LinkPhase {
    /// `link.sent - 1ns`, targeting `link.to` (receiver before delivery).
    Sent,
    /// `acted_at`, targeting `link.from` (sender after receiver acted).
    Acted,
}

/// Unified causal trigger attached to a specific trajectory.
#[derive(Clone, Debug)]
pub struct CausalTrigger {
    pub at: Timestamp,
    pub machine: Option<MachineId>,
    /// Canonical template key shared across seeds/lanes for Empirical-Bayes pooling.
    pub template: String,
    pub source: TriggerSource,
    /// `true` for breakpoints, message links, and dirty-flush anchors (exact-point physics).
    pub exact_point: bool,
    /// `true` for `DirtyDiskEpoch` (gates structured `CrashDiskMode` compatibility).
    pub dirty_disk: bool,
    /// Inverse-sqrt frequency prior `1.0 / sqrt(freq(template))` within its trajectory.
    pub rarity_weight: f64,
}

/// Canonical 64-bit observational abstract protocol-state identifier.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct AbstractStateId(pub u64);

/// Target selection role relative to a trigger's originating machine.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum TargetRole {
    /// Inject on the machine that emitted the trigger.
    EventSelf,
    /// Inject on a distinct running peer service (exposes quiet-follower bugs).
    PeerReplica,
}

/// Empirical-Bayes sufficient statistics for one marginal factor.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct ArmStats {
    pub pulls: usize,
    pub reward_sum: f64,
}

impl ArmStats {
    fn add(&mut self, other: ArmStats) {
        self.pulls = self.pulls.saturating_add(other.pulls);
        self.reward_sum += other.reward_sum;
    }

    fn record(&mut self, reward: f64) {
        self.pulls = self.pulls.saturating_add(1);
        self.reward_sum += reward;
    }

    fn shrunk_mean(self) -> f64 {
        (self.reward_sum + PRIOR_MEAN) / (self.pulls as f64 + 1.0)
    }
}

/// Seed-independent semantic posteriors shared across `Atlas-Shared` lanes.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct FactorizedPosterior {
    pub by_template: BTreeMap<String, ArmStats>,
    pub by_fault: BTreeMap<FaultKind, ArmStats>,
    pub by_role: BTreeMap<TargetRole, ArmStats>,
    /// Learned signed timing offset (`ns`) for high-reward `(template, fault_kind)` pairs.
    pub best_offset_ns: BTreeMap<(String, FaultKind), (f64, i64)>,
    /// Number of times each failure signature has been rewarded.
    pub seen_bug_counts: BTreeMap<String, usize>,
    /// Signatures already minimized by some lane (prevents redundant shrinking across lanes).
    pub shrunk_signatures: BTreeSet<String>,
    /// Global visitation count `N(s_abs)` per observational abstract state.
    pub abstract_state_visits: BTreeMap<AbstractStateId, usize>,
    pub total_pulls: usize,
}

impl FactorizedPosterior {
    /// Fold `delta` into this posterior in deterministic reduction order.
    ///
    /// Because [`SharedCampaignMemory`] invokes this in strictly ascending
    /// `lane_slot` order, IEEE-754 floating-point additions and `best_offset_ns`
    /// tie-breaking (`max_by` on `(best_reward, Reverse(lane_slot))`) are
    /// completely independent of thread arrival order.
    pub fn merge_delta(&mut self, delta: &EpochDelta) {
        for (tmpl, &stats) in &delta.by_template {
            self.by_template.entry(tmpl.clone()).or_default().add(stats);
        }
        for (&fault, &stats) in &delta.by_fault {
            self.by_fault.entry(fault).or_default().add(stats);
        }
        for (&role, &stats) in &delta.by_role {
            self.by_role.entry(role).or_default().add(stats);
        }
        for (key, &(reward, offset_ns)) in &delta.best_offset_ns {
            match self.best_offset_ns.get_mut(key) {
                Some(existing) => {
                    if reward > existing.0 {
                        *existing = (reward, offset_ns);
                    }
                }
                None => {
                    self.best_offset_ns.insert(key.clone(), (reward, offset_ns));
                }
            }
        }
        for (sig, &count) in &delta.bug_hits {
            let entry = self.seen_bug_counts.entry(sig.clone()).or_insert(0);
            *entry = entry.saturating_add(count);
        }
        self.shrunk_signatures
            .extend(delta.shrunk_signatures.iter().cloned());
        for (&abs_state, &visits) in &delta.abstract_state_visits {
            let entry = self.abstract_state_visits.entry(abs_state).or_insert(0);
            *entry = entry.saturating_add(visits);
        }
        self.total_pulls = self.total_pulls.saturating_add(delta.pulls);
    }

    /// Consume `delta` by value, moving owned `String` keys into this posterior
    /// without cloning (used under the [`SharedCampaignMemory`] mutex).
    fn merge_delta_owned(&mut self, delta: EpochDelta) {
        for (tmpl, stats) in delta.by_template {
            if let Some(existing) = self.by_template.get_mut(&tmpl) {
                existing.add(stats);
            } else {
                self.by_template.insert(tmpl, stats);
            }
        }
        for (fault, stats) in delta.by_fault {
            self.by_fault.entry(fault).or_default().add(stats);
        }
        for (role, stats) in delta.by_role {
            self.by_role.entry(role).or_default().add(stats);
        }
        for (key, (reward, offset_ns)) in delta.best_offset_ns {
            match self.best_offset_ns.get_mut(&key) {
                Some(existing) => {
                    if reward > existing.0 {
                        *existing = (reward, offset_ns);
                    }
                }
                None => {
                    self.best_offset_ns.insert(key, (reward, offset_ns));
                }
            }
        }
        for (sig, count) in delta.bug_hits {
            if let Some(entry) = self.seen_bug_counts.get_mut(&sig) {
                *entry = entry.saturating_add(count);
            } else {
                self.seen_bug_counts.insert(sig, count);
            }
        }
        self.shrunk_signatures.extend(delta.shrunk_signatures);
        for (abs_state, visits) in delta.abstract_state_visits {
            let entry = self.abstract_state_visits.entry(abs_state).or_insert(0);
            *entry = entry.saturating_add(visits);
        }
        self.total_pulls = self.total_pulls.saturating_add(delta.pulls);
    }

    /// Record one probe outcome directly in place (used by single-lane `Atlas`
    /// to avoid allocating and merging a transient `EpochDelta` every probe).
    #[allow(clippy::too_many_arguments)]
    fn record_probe(
        &mut self,
        template: &str,
        kind: FaultKind,
        role: TargetRole,
        offset_ns: i64,
        abs_state: AbstractStateId,
        reward: f64,
        bug_sig: Option<String>,
        is_expected_eio: bool,
    ) {
        if let Some(stats) = self.by_template.get_mut(template) {
            stats.record(reward);
        } else {
            let mut stats = ArmStats::default();
            stats.record(reward);
            self.by_template.insert(template.to_owned(), stats);
        }
        self.by_fault.entry(kind).or_default().record(reward);
        self.by_role.entry(role).or_default().record(reward);
        self.total_pulls = self.total_pulls.saturating_add(1);
        *self.abstract_state_visits.entry(abs_state).or_insert(0) += 1;
        if let Some(sig) = bug_sig {
            *self.seen_bug_counts.entry(sig).or_insert(0) += 1;
        }
        if reward >= 1.2 && !is_expected_eio {
            let key = (template.to_owned(), kind);
            match self.best_offset_ns.get_mut(&key) {
                Some(cur) => {
                    if reward > cur.0 {
                        *cur = (reward, offset_ns);
                    }
                }
                None => {
                    self.best_offset_ns.insert(key, (reward, offset_ns));
                }
            }
        }
    }
}

/// Pure additive delta emitted by one lane over a single synchronization epoch.
#[derive(Clone, Debug, Default)]
pub struct EpochDelta {
    pub by_template: BTreeMap<String, ArmStats>,
    pub by_fault: BTreeMap<FaultKind, ArmStats>,
    pub by_role: BTreeMap<TargetRole, ArmStats>,
    pub best_offset_ns: BTreeMap<(String, FaultKind), (f64, i64)>,
    pub bug_hits: BTreeMap<String, usize>,
    pub shrunk_signatures: BTreeSet<String>,
    pub abstract_state_visits: BTreeMap<AbstractStateId, usize>,
    pub pulls: usize,
}

/// How many `Atlas-Shared` lanes learn from each other. It is fixed, because it
/// decides what each lane knows and so what it tries: `--lanes` may only decide
/// how many of them run at once.
pub const ATLAS_SHARED_GROUP: usize = 3;

/// How many worlds may run at once. A lane waiting for its siblings gives its
/// place up, so a group larger than `--lanes` still finishes.
pub struct Lanes {
    free: Mutex<usize>,
    cv: Condvar,
}

impl Lanes {
    pub fn new(lanes: usize) -> Self {
        Self {
            free: Mutex::new(lanes.max(1)),
            cv: Condvar::new(),
        }
    }

    /// Hold a place until the guard drops.
    pub fn enter(&self) -> LaneGuard<'_> {
        self.take();
        LaneGuard(self)
    }

    fn take(&self) {
        let mut free = self.free.lock().unwrap_or_else(|e| e.into_inner());
        while *free == 0 {
            free = self.cv.wait(free).unwrap_or_else(|e| e.into_inner());
        }
        *free -= 1;
    }

    fn give_up(&self) {
        *self.free.lock().unwrap_or_else(|e| e.into_inner()) += 1;
        self.cv.notify_one();
    }
}

pub struct LaneGuard<'a>(&'a Lanes);

impl Drop for LaneGuard<'_> {
    fn drop(&mut self) {
        self.0.give_up();
    }
}

/// Deterministic epoch-batched shared memory for `Atlas-Shared` multi-lane campaigns.
pub struct SharedCampaignMemory {
    state: Mutex<SyncState>,
    cv: Condvar,
    /// Where each lane holds a place while it is not waiting here.
    lanes: Option<Arc<Lanes>>,
}

struct SyncState {
    epoch: usize,
    total_slots: usize,
    /// Slots that have permanently exited (finished budget, hit `stop_on_first_failure`, or errored).
    departed: BTreeSet<usize>,
    /// Pending deltas for the current `epoch`, keyed by canonical `lane_slot`,
    /// paired with whether that slot departs immediately after this epoch commits.
    submitted: BTreeMap<usize, (EpochDelta, bool)>,
    /// Immutable snapshots indexed by epoch (`snapshots[e]` is `P(e)`).
    snapshots: Vec<Arc<FactorizedPosterior>>,
}

impl std::fmt::Debug for SharedCampaignMemory {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let total_pulls = state.snapshots.last().map_or(0, |s| s.total_pulls);
        f.debug_struct("SharedCampaignMemory")
            .field("epoch", &state.epoch)
            .field("total_slots", &state.total_slots)
            .field("departed", &state.departed.len())
            .field("submitted", &state.submitted.len())
            .field("total_pulls", &total_pulls)
            .finish()
    }
}

impl SharedCampaignMemory {
    /// Create a fresh epoch coordinator for `total_slots` concurrent lanes.
    pub fn new(total_slots: usize) -> Self {
        Self::from_posterior(total_slots, FactorizedPosterior::default())
    }

    /// Create an epoch coordinator initialized from a prior wave's posterior.
    pub fn from_posterior(total_slots: usize, initial: FactorizedPosterior) -> Self {
        Self {
            state: Mutex::new(SyncState {
                epoch: 0,
                total_slots,
                departed: BTreeSet::new(),
                submitted: BTreeMap::new(),
                snapshots: vec![Arc::new(initial)],
            }),
            cv: Condvar::new(),
            lanes: None,
        }
    }

    /// Give a lane's place in `lanes` up while it waits for its siblings. Every
    /// lane has to hold one, from [`Lanes::enter`].
    pub fn sharing(self, lanes: Arc<Lanes>) -> Self {
        Self {
            lanes: Some(lanes),
            ..self
        }
    }

    /// Return the latest committed immutable [`FactorizedPosterior`] snapshot.
    pub fn snapshot(&self) -> Arc<FactorizedPosterior> {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        Arc::clone(
            state
                .snapshots
                .last()
                .expect("at least initial epoch snapshot"),
        )
    }

    /// Return the exact immutable [`FactorizedPosterior`] snapshot committed for `epoch`.
    pub fn epoch_snapshot(&self, epoch: usize) -> Arc<FactorizedPosterior> {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let idx = epoch.min(state.snapshots.len().saturating_sub(1));
        Arc::clone(&state.snapshots[idx])
    }

    /// Submit `delta` for `lane_slot` at `expected_epoch`, waiting until every
    /// active slot has submitted (or departed) before returning the exact
    /// immutable snapshot committed for `expected_epoch + 1`.
    pub fn sync_epoch(
        &self,
        lane_slot: usize,
        expected_epoch: usize,
        delta: EpochDelta,
        departing: bool,
    ) -> Arc<FactorizedPosterior> {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.total_slots == 0 || lane_slot >= state.total_slots {
            return Arc::clone(
                state
                    .snapshots
                    .last()
                    .expect("at least initial epoch snapshot"),
            );
        }
        // Wait if a sibling somehow raced ahead/behind (normally `state.epoch == expected_epoch`).
        while state.epoch < expected_epoch && !state.departed.contains(&lane_slot) {
            state = self.cv.wait(state).unwrap_or_else(|e| e.into_inner());
        }
        if state.departed.contains(&lane_slot) {
            return Arc::clone(
                state
                    .snapshots
                    .last()
                    .expect("at least initial epoch snapshot"),
            );
        }
        let target_epoch = state.epoch + 1;
        state.submitted.insert(lane_slot, (delta, departing));
        if try_commit_epoch(&mut state) {
            self.cv.notify_all();
        }
        if state.epoch < target_epoch {
            if let Some(lanes) = &self.lanes {
                lanes.give_up();
            }
            while state.epoch < target_epoch {
                state = self.cv.wait(state).unwrap_or_else(|e| e.into_inner());
            }
            if let Some(lanes) = &self.lanes {
                // Siblings still have to reach `state` to depart.
                drop(state);
                lanes.take();
                state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            }
        }
        Arc::clone(&state.snapshots[target_epoch])
    }

    /// Permanently depart `lane_slot` without waiting (idempotent).
    ///
    /// Called automatically by [`SlotGuard`] if a lane exits early via an error
    /// or unwind, ensuring sibling lanes can never hang at the epoch barrier.
    pub fn depart(&self, lane_slot: usize) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if lane_slot >= state.total_slots {
            return;
        }
        if state.departed.insert(lane_slot) && try_commit_epoch(&mut state) {
            self.cv.notify_all();
        }
    }
}

fn try_commit_epoch(state: &mut SyncState) -> bool {
    let mut any_active = false;
    for slot in 0..state.total_slots {
        if state.departed.contains(&slot) {
            continue;
        }
        any_active = true;
        if !state.submitted.contains_key(&slot) {
            return false;
        }
    }
    if any_active || !state.submitted.is_empty() {
        commit_epoch(state);
        return true;
    }
    false
}

fn commit_epoch(state: &mut SyncState) {
    let mut next = (**state
        .snapshots
        .last()
        .expect("at least initial epoch snapshot"))
    .clone();
    let submitted = std::mem::take(&mut state.submitted);
    // `BTreeMap` iterates in strictly ascending `lane_slot` order!
    for (slot, (delta, will_depart)) in submitted {
        next.merge_delta_owned(delta);
        if will_depart {
            state.departed.insert(slot);
        }
    }
    state.snapshots.push(Arc::new(next));
    state.epoch += 1;
}

/// RAII guard guaranteeing a lane departs its [`SharedCampaignMemory`] slot if
/// it returns an error or unwinds before reaching a normal epoch departure.
struct SlotGuard {
    shared: Option<(Arc<SharedCampaignMemory>, usize)>,
    departed: bool,
}

impl SlotGuard {
    fn new(shared: Option<Arc<SharedCampaignMemory>>, lane_slot: usize) -> Self {
        Self {
            shared: shared.map(|s| (s, lane_slot)),
            departed: false,
        }
    }

    fn mark_departed(&mut self) {
        self.departed = true;
    }
}

impl Drop for SlotGuard {
    fn drop(&mut self) {
        if !self.departed {
            if let Some((shared, slot)) = &self.shared {
                shared.depart(*slot);
            }
        }
    }
}

/// One CoW execution trajectory (index `0` is always the unfaulted clean spine).
struct TrajectoryNode<S> {
    /// Monotonic local ID (never reused after eviction so `LaneLocalState` keys stay valid).
    id: usize,
    /// Ordered CoW checkpoints along this trajectory.
    /// Invariant: for `id == 0`, `checkpoints[0]` is pinned at `ready_at` forever.
    checkpoints: Vec<Branch<S>>,
    program: Program,
    trace: Trace,
    triggers: Vec<CausalTrigger>,
    /// Causal fault depth (`0` for clean spine, `parent.depth + 1` for promoted children).
    depth: usize,
    /// `ProbeRecord::step` that created this trajectory (`0` for clean spine).
    parent_step: usize,
    /// Observational abstract state reached at this trajectory's end.
    abs_state: AbstractStateId,
    /// Human-readable chain prefix for `ProbeRecord::fault_label` (`"f1 -> f2"`).
    fault_prefix_label: String,
    /// Undelivered future inputs from ancestor fault spans (heals/reboots).
    pending_tail: Vec<Input>,
    max_peers: usize,
    cache_visits: BTreeMap<u64, usize>,
    net_novelty: f64,
    visits: u32,
    end: Timestamp,
}

/// Lane-private bookkeeping that MUST NOT be shared across different seeds/trajectories.
#[derive(Default)]
struct LaneLocalState {
    trig_pulls: BTreeMap<(usize, usize), usize>,
    exact_pulls: BTreeMap<(usize, usize, FaultKind, TargetRole), usize>,
    crash_mode_cursor: BTreeMap<(usize, usize, FaultKind, TargetRole), usize>,
    blocked: BTreeSet<(usize, usize, FaultKind, TargetRole)>,
    /// Post-crash `surviving_disk` SHA-256 digests already evaluated at `(traj_id, anchor_ns, machine)`.
    seen_crash_digests: BTreeMap<(usize, u64, MachineId), BTreeSet<String>>,
    /// Measured per-service clean boot-to-ready durations (`ns`) for adaptive double-crash timing.
    service_boot_ns: BTreeMap<MachineId, u64>,
    /// Machines observed with a persistent disk (`ExecutionEvidence.disk == Some(_)`).
    stateful_machines: BTreeSet<MachineId>,
}

/// Combined read-only view of the committed epoch snapshot plus this lane's
/// intra-epoch delta so a lane immediately avoids repeating itself within an epoch.
struct PosteriorView<'a> {
    base: &'a FactorizedPosterior,
    local: &'a EpochDelta,
}

impl<'a> PosteriorView<'a> {
    fn template(&self, tmpl: &str) -> ArmStats {
        let mut s = self.base.by_template.get(tmpl).copied().unwrap_or_default();
        if let Some(&d) = self.local.by_template.get(tmpl) {
            s.add(d);
        }
        s
    }

    fn fault(&self, kind: FaultKind) -> ArmStats {
        let mut s = self.base.by_fault.get(&kind).copied().unwrap_or_default();
        if let Some(&d) = self.local.by_fault.get(&kind) {
            s.add(d);
        }
        s
    }

    fn role(&self, role: TargetRole) -> ArmStats {
        let mut s = self.base.by_role.get(&role).copied().unwrap_or_default();
        if let Some(&d) = self.local.by_role.get(&role) {
            s.add(d);
        }
        s
    }

    fn total_pulls(&self) -> usize {
        self.base.total_pulls.saturating_add(self.local.pulls)
    }

    fn abstract_visits(&self, id: AbstractStateId) -> usize {
        self.base
            .abstract_state_visits
            .get(&id)
            .copied()
            .unwrap_or(0)
            .saturating_add(
                self.local
                    .abstract_state_visits
                    .get(&id)
                    .copied()
                    .unwrap_or(0),
            )
    }

    fn best_offset_ns(&self, tmpl: &str, kind: FaultKind) -> Option<(f64, i64)> {
        if self.base.best_offset_ns.is_empty() && self.local.best_offset_ns.is_empty() {
            return None;
        }
        let key = (tmpl.to_owned(), kind);
        match (
            self.base.best_offset_ns.get(&key).copied(),
            self.local.best_offset_ns.get(&key).copied(),
        ) {
            (Some(b), Some(l)) => Some(if l.0 > b.0 { l } else { b }),
            (Some(b), None) => Some(b),
            (None, Some(l)) => Some(l),
            (None, None) => None,
        }
    }

    fn bug_count(&self, sig: &str) -> usize {
        self.base
            .seen_bug_counts
            .get(sig)
            .copied()
            .unwrap_or(0)
            .saturating_add(self.local.bug_hits.get(sig).copied().unwrap_or(0))
    }

    fn distinct_abstract_states(&self) -> usize {
        let mut count = self.base.abstract_state_visits.len();
        for id in self.local.abstract_state_visits.keys() {
            if !self.base.abstract_state_visits.contains_key(id) {
                count += 1;
            }
        }
        count
    }
}

/// Whether `kind` is a structured crash-disk sector-loss mode (`CrashPrefix`,
/// `CrashSuffix`, `CrashDropWindow`, `CrashTear4k`).
pub(crate) fn is_structured_crash_disk(kind: FaultKind) -> bool {
    matches!(
        kind,
        FaultKind::CrashPrefix
            | FaultKind::CrashSuffix
            | FaultKind::CrashDropWindow
            | FaultKind::CrashTear4k
    )
}

/// Compute a canonical 64-bit observational abstract protocol-state ID strictly
/// from non-oracle `WorldView` machine states, capped active fault handles,
/// top-8 divergent normalized features vs the clean baseline (collapsing
/// quiescent post-heal slices when no divergent features exist), the text of
/// service links the clean run did not make, and branch-delta wire edge IDs.
/// Lanes share these IDs, so nothing here may depend on one lane's history.
pub(crate) fn compute_abstract_state_id(
    view: &WorldView,
    slice_features: &BTreeSet<u64>,
    clean_features: &BTreeSet<u64>,
    new_links: &BTreeSet<&str>,
    delta_wire: &[(u16, u8)],
) -> AbstractStateId {
    let mut h = Sha256::new();
    h.update(b"seedbox-atlas-state-v1\0");

    // 1. Canonical per-machine lifecycle topology (identity order, excludes oracle).
    for m in &view.machines {
        if m.id == MachineId::ORACLE {
            continue;
        }
        h.update((m.id.index() as u32).to_le_bytes());
        let code: u8 = match m.state {
            MachineState::Running => 1,
            MachineState::Paused => 2,
            MachineState::Down => 3,
            MachineState::Stopped => 4,
            MachineState::Frozen => 5,
            MachineState::Exited(0) => 6,
            MachineState::Exited(_) => 7,
            _ => 8,
        };
        h.update([code]);
    }

    // 2. Active fault-handle bucket (capped at 4 so handle names don't fragment state).
    h.update([(view.handles.len().min(4)) as u8]);

    // 3. Top-8 non-clean (divergent) normalized log/2-gram hashes from this branch slice.
    //    When all slice features already appeared on the clean spine, hash only the
    //    quiescent tag `0u8` so time-shifted quiescent post-heal slices collapse to
    //    one canonical state ID.
    let mut divergent = slice_features
        .iter()
        .filter(|f| !clean_features.contains(f))
        .copied()
        .take(8)
        .peekable();
    if divergent.peek().is_some() {
        h.update([1u8]);
        for f in divergent {
            h.update(f.to_le_bytes());
        }
    } else {
        h.update([0u8]);
    }

    // 4. Six of the service links observed on this branch but not the clean run.
    for link in new_links.iter().take(6) {
        h.update(link.as_bytes());
        h.update([0u8]);
    }

    // 5. Top-6 branch-delta wire edge IDs (edge topology only, excluding raw counts).
    for &(edge_id, _) in delta_wire.iter().take(6) {
        h.update(edge_id.to_le_bytes());
    }

    let digest = h.finalize();
    AbstractStateId(u64::from_le_bytes(digest[..8].try_into().expect("8 bytes")))
}

/// Sorted `(edge_id, delta_bucket)` wire edges strictly exceeding `parent`.
fn compute_delta_wire(fp: &WorldFootprint, parent: &WorldFootprint) -> Vec<(u16, u8)> {
    let parent_slice = &parent.wire_edges;
    let parent_sorted = parent_slice.windows(2).all(|w| w[0].0 < w[1].0);
    let mut out = Vec::new();
    for &(edge_id, bucket) in &fp.wire_edges {
        let prev = if parent_sorted {
            parent_slice
                .binary_search_by_key(&edge_id, |&(id, _)| id)
                .map_or(0, |idx| parent_slice[idx].1)
        } else {
            parent_slice
                .iter()
                .find(|&&(id, _)| id == edge_id)
                .map_or(0, |&(_, b)| b)
        };
        if bucket > prev {
            out.push((edge_id, bucket - prev));
        }
    }
    out.sort_unstable_by_key(|&(edge_id, _)| edge_id);
    out
}

/// Deterministic per-slot tie-spread in `[0.0, scale)` for untried
/// `(template, fault)` pairs in multi-lane `Atlas-Shared`, preventing concurrent
/// lanes from duplicating the exact same Epoch-0 probes before their first barrier.
fn shared_slot_spread(lane_slot: usize, template: &str, kind: FaultKind, scale: f64) -> f64 {
    let mut x = (lane_slot as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ (kind as u64);
    for &b in template.as_bytes() {
        x = x.wrapping_mul(0xbf58_476d_1ce4_e5b9) ^ u64::from(b);
    }
    x ^= x >> 30;
    x = x.wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^= x >> 31;
    ((x & 0xffff) as f64 / 65536.0) * scale
}

/// Precomputed per-probe PUCT invariants hoisted out of the inner
/// `(trajectory × trigger × fault × role)` loop.
struct PrecomputedFaultScore {
    kind: FaultKind,
    min_peers: usize,
    hits_target: bool,
    structured_crash: bool,
    untried: bool,
    q_plus_u: f64,
}

struct ProbeScorer {
    ln_n: f64,
    u_cell_zero: f64,
    role_q: [f64; 2],
    faults: Vec<PrecomputedFaultScore>,
    has_structured_crash: bool,
    shared_slot: Option<(usize, f64)>,
}

impl ProbeScorer {
    fn new(
        posterior: &PosteriorView<'_>,
        faults: &[FaultKind],
        shared_slot: Option<(usize, f64)>,
    ) -> Self {
        let ln_n = ((posterior.total_pulls() + 2) as f64).ln();
        let u_cell_zero = 0.35 * ln_n.sqrt();
        let role_q = [
            0.15 * posterior.role(TargetRole::EventSelf).shrunk_mean(),
            0.15 * posterior.role(TargetRole::PeerReplica).shrunk_mean(),
        ];
        let pooled_crash_pulls: usize = [
            FaultKind::CrashPrefix,
            FaultKind::CrashSuffix,
            FaultKind::CrashDropWindow,
            FaultKind::CrashTear4k,
        ]
        .into_iter()
        .map(|k| posterior.fault(k).pulls)
        .sum();
        let has_structured_crash = faults.iter().any(|&k| is_structured_crash_disk(k));
        let pre_faults = faults
            .iter()
            .map(|&kind| {
                let stats = posterior.fault(kind);
                let structured = is_structured_crash_disk(kind);
                let n_fault = if structured {
                    pooled_crash_pulls as f64
                } else {
                    stats.pulls as f64
                };
                let q_fault = 0.40 * stats.shrunk_mean();
                let u_fault = 0.75 * (ln_n / (1.0 + n_fault)).sqrt();
                PrecomputedFaultScore {
                    kind,
                    min_peers: kind.min_peers(),
                    hits_target: kind.hits_target(),
                    structured_crash: structured,
                    untried: stats.pulls == 0,
                    q_plus_u: q_fault + u_fault,
                }
            })
            .collect();
        Self {
            ln_n,
            u_cell_zero,
            role_q,
            faults: pre_faults,
            has_structured_crash,
            shared_slot,
        }
    }

    fn select<S>(
        &self,
        trajectories: &[TrajectoryNode<S>],
        max_depth: usize,
        posterior: &PosteriorView<'_>,
        local: &LaneLocalState,
        rng: &mut Rng,
    ) -> Option<(usize, usize, FaultKind, TargetRole)> {
        let mut best: Option<(usize, usize, FaultKind, TargetRole, f64)> = None;
        for (traj_idx, traj) in trajectories.iter().enumerate() {
            if traj.depth >= max_depth {
                continue;
            }
            let depth_bonus = if traj.depth == 1 { 0.45 } else { 0.0 };
            let n_abs = if traj.depth == 0 {
                0.0
            } else {
                posterior.abstract_visits(traj.abs_state) as f64
            };
            let max_peers = traj.max_peers;
            for (trig_idx, trig) in traj.triggers.iter().enumerate() {
                let tmpl_stats = posterior.template(&trig.template);
                let n_tmpl = tmpl_stats.pulls as f64;
                let n_trig = local
                    .trig_pulls
                    .get(&(traj.id, trig_idx))
                    .copied()
                    .unwrap_or(0) as f64;
                let prior =
                    (0.40 + 0.60 * trig.rarity_weight) * if trig.exact_point { 1.15 } else { 1.0 };
                let trig_base = 0.45 * tmpl_stats.shrunk_mean()
                    + depth_bonus
                    + 1.35 * prior * (self.ln_n / (1.0 + n_tmpl)).sqrt()
                    + 0.85 * prior * (self.ln_n / (1.0 + n_trig + 0.5 * n_abs)).sqrt();
                let tmpl_untried = tmpl_stats.pulls == 0;
                let can_peer_on_trig = !trig.dirty_disk
                    && !trig.exact_point
                    && trig.machine.is_some()
                    && max_peers >= 2;

                for f in &self.faults {
                    if trig.dirty_disk {
                        let allowed = if self.has_structured_crash {
                            f.structured_crash
                        } else {
                            f.kind == FaultKind::CrashRecovery
                        };
                        if !allowed {
                            continue;
                        }
                    } else if f.structured_crash {
                        continue;
                    }
                    if f.min_peers > max_peers {
                        continue;
                    }
                    let slot_bonus = match self.shared_slot {
                        Some((slot, scale)) if tmpl_untried || f.untried => {
                            shared_slot_spread(slot, &trig.template, f.kind, scale)
                        }
                        _ => 0.0,
                    };
                    let tf_base = trig_base + f.q_plus_u + slot_bonus;
                    let allow_peer = can_peer_on_trig && f.hits_target;
                    let roles: &[TargetRole] = if allow_peer {
                        &[TargetRole::EventSelf, TargetRole::PeerReplica]
                    } else {
                        &[TargetRole::EventSelf]
                    };
                    for &role in roles {
                        let key = (traj.id, trig_idx, f.kind, role);
                        if local.blocked.contains(&key) {
                            continue;
                        }
                        let role_idx = usize::from(role == TargetRole::PeerReplica);
                        let u_cell = match local.exact_pulls.get(&key).copied() {
                            None | Some(0) => self.u_cell_zero,
                            Some(n) => 0.35 * (self.ln_n / (1.0 + n as f64)).sqrt(),
                        };
                        let jitter = (rng.next_u64() & 0xffff) as f64 / 65536.0 * 0.06;
                        let score = tf_base + self.role_q[role_idx] + u_cell + jitter;
                        if best.is_none_or(|b| score > b.4) {
                            best = Some((traj_idx, trig_idx, f.kind, role, score));
                        }
                    }
                }
            }
        }
        best.map(|(ti, tri, k, r, _)| (ti, tri, k, r))
    }
}

/// Compute log-compressed per-fault reward with EIO suppression and signature
/// deflation. Returns `(reward, optional_bug_signature_if_non_eio, is_expected_eio)`.
fn compute_probe_reward(
    delta_net: f64,
    prev_abs_visits: usize,
    failure: Option<&Failure>,
    posterior: &PosteriorView<'_>,
    num_faults: usize,
) -> (f64, Option<String>, bool) {
    let mut is_expected_eio = false;
    let mut bug_sig_for_count = None;
    let fail_bonus = match failure {
        None => 0.0,
        Some(f) => {
            let triage = triage_failure(f);
            if triage.class == FailureClass::ExpectedFailStopOnEio {
                is_expected_eio = true;
                -0.3
            } else {
                let sig = oracle_failure_tag(f).unwrap_or(triage.signature);
                let seen = posterior.bug_count(&sig);
                bug_sig_for_count = Some(sig);
                match seen {
                    0 => 4.5,
                    1 => 0.4,
                    _ => 0.0,
                }
            }
        }
    };
    let state_bonus = if prev_abs_visits == 0 { 2.0 } else { 0.0 };
    let k = num_faults.max(1) as f64;
    let raw = 0.65 * (1.0 + delta_net.max(0.0) + state_bonus).ln() + fail_bonus;
    let reward = raw.max(0.0) / k;
    (reward, bug_sig_for_count, is_expected_eio)
}

/// Record a probe's outcome into `delta` (for `Atlas-Shared` or immediate merge
/// in single-lane `Atlas`) and into lane-local counters.
#[allow(clippy::too_many_arguments)]
fn record_probe_credit(
    delta: &mut EpochDelta,
    local: &mut LaneLocalState,
    traj_id: usize,
    trig_idx: usize,
    template: &str,
    kind: FaultKind,
    role: TargetRole,
    offset_ns: i64,
    abs_state: AbstractStateId,
    reward: f64,
    bug_sig: Option<String>,
    is_expected_eio: bool,
) {
    if let Some(stats) = delta.by_template.get_mut(template) {
        stats.record(reward);
    } else {
        let mut stats = ArmStats::default();
        stats.record(reward);
        delta.by_template.insert(template.to_owned(), stats);
    }
    delta.by_fault.entry(kind).or_default().record(reward);
    delta.by_role.entry(role).or_default().record(reward);
    delta.pulls = delta.pulls.saturating_add(1);
    *delta.abstract_state_visits.entry(abs_state).or_insert(0) += 1;
    if let Some(sig) = bug_sig {
        *delta.bug_hits.entry(sig).or_insert(0) += 1;
    }
    if reward >= 1.2 && !is_expected_eio {
        let key = (template.to_owned(), kind);
        match delta.best_offset_ns.get_mut(&key) {
            Some(cur) => {
                if reward > cur.0 {
                    *cur = (reward, offset_ns);
                }
            }
            None => {
                delta.best_offset_ns.insert(key, (reward, offset_ns));
            }
        }
    }

    *local.trig_pulls.entry((traj_id, trig_idx)).or_insert(0) += 1;
    *local
        .exact_pulls
        .entry((traj_id, trig_idx, kind, role))
        .or_insert(0) += 1;
}

/// Draw a signed timing offset (`ns`) relative to `trig.at` according to fault
/// physics and any learned `best_offset_ns` refinement.
fn draw_physics_offset_ns(
    trig: &CausalTrigger,
    kind: FaultKind,
    best_offset_ns: Option<(f64, i64)>,
    lead_time: Duration,
    rng: &mut Rng,
) -> i64 {
    let lead_ns = u64::try_from(lead_time.as_nanos()).unwrap_or(50_000_000);
    if trig.dirty_disk {
        return 0;
    }
    if matches!(
        trig.source,
        TriggerSource::ServiceLink {
            phase: LinkPhase::Sent,
            ..
        }
    ) {
        return 0;
    }
    // A machine held at a breakpoint refuses this fault, so it goes before.
    let before_hit =
        matches!(trig.source, TriggerSource::Breakpoint { .. }) && !kind.reaches_held_machine();
    if let Some((_, best)) = best_offset_ns {
        let min_spread = 4_000_000u64.min(lead_ns.max(1));
        let spread = (lead_ns / 3).max(min_spread);
        let spread_i = spread.min(i64::MAX as u64) as i64;
        let delta = rng.range_u64(0, spread.saturating_mul(2)) as i64 - spread_i;
        let offset = best.saturating_add(delta);
        return if before_hit {
            offset.min(-((lead_ns / 4).clamp(1, i64::MAX as u64) as i64))
        } else {
            offset
        };
    }
    if !before_hit
        && matches!(
            trig.source,
            TriggerSource::Breakpoint { .. }
                | TriggerSource::ServiceLink {
                    phase: LinkPhase::Acted,
                    ..
                }
        )
    {
        let hi = 15_000_000u64.min((lead_ns / 3).max(1));
        return rng.range_u64(0, hi).min(i64::MAX as u64) as i64;
    }
    if !before_hit && is_point_or_freeze_fault(kind) {
        // Point/kill/freeze faults strike at or into the active phase:
        // `[-4ms, +65ms]` at `lead_time = 50ms`, scaling smoothly on short timelines.
        let before = 4_000_000u64.min((lead_ns / 4).max(1));
        let after = 65_000_000u64.min(lead_ns.saturating_mul(4) / 3).max(before);
        let draw = rng.range_u64(0, before.saturating_add(after));
        return (draw as i64).saturating_sub(before as i64);
    }
    // Sustained environmental faults install before `trig.at` so they wrap the phase.
    let (lo, hi) = if lead_ns >= 10_000_000 {
        (10_000_000u64, lead_ns.max(20_000_000))
    } else {
        let lo = (lead_ns / 4).max(1);
        (lo, lead_ns.max(lo))
    };
    let lead = rng.range_u64(lo, hi).min(i64::MAX as u64) as i64;
    -lead
}

fn apply_signed_offset(at: Timestamp, offset_ns: i64) -> Timestamp {
    if offset_ns < 0 {
        sub_duration(at, Duration::from_nanos(offset_ns.unsigned_abs()))
    } else {
        add_duration(at, Duration::from_nanos(offset_ns as u64))
    }
}

/// Adaptive post-reboot WAL-replay double-crash window derived from a service's
/// measured clean boot duration (`boot_ns`).
fn adaptive_wal_boot_window(boot_ns: u64, rng: &mut Rng) -> Option<Duration> {
    const FAST_TEST_THRESHOLD_NS: u64 = 5_000_000;
    const MIN_NS: u64 = 40_000_000;
    const MAX_NS: u64 = 500_000_000;
    if boot_ns <= FAST_TEST_THRESHOLD_NS {
        return None;
    }
    let candidates = [
        (boot_ns.saturating_mul(6) / 10).clamp(MIN_NS, MAX_NS),
        boot_ns.clamp(MIN_NS, MAX_NS),
        boot_ns.saturating_add(40_000_000).clamp(MIN_NS, MAX_NS),
        boot_ns.saturating_add(120_000_000).clamp(MIN_NS, MAX_NS),
    ];
    Some(Duration::from_nanos(candidates[rng.range_usize(4)]))
}

/// Select target machine according to `role`, preferring same-service-kind peers
/// for `TargetRole::PeerReplica`.
fn pick_target_for_role(
    scene: &Scene,
    preferred: Option<MachineId>,
    role: TargetRole,
    names: &[String],
    rng: &mut Rng,
) -> Option<MachineId> {
    match role {
        TargetRole::EventSelf => scene.target(preferred, rng),
        TargetRole::PeerReplica => {
            if let Some(orig) = preferred {
                let orig_kind = names
                    .get(orig.index())
                    .map(|n| service_kind(n.as_str()))
                    .unwrap_or("");
                let same_kind: Vec<MachineId> = scene
                    .running
                    .iter()
                    .copied()
                    .filter(|&m| {
                        m != orig
                            && names
                                .get(m.index())
                                .is_some_and(|n| service_kind(n.as_str()) == orig_kind)
                    })
                    .collect();
                if !same_kind.is_empty() {
                    return Some(same_kind[rng.range_usize(same_kind.len())]);
                }
                let others: Vec<MachineId> = scene
                    .running
                    .iter()
                    .copied()
                    .filter(|&m| m != orig)
                    .collect();
                if !others.is_empty() {
                    return Some(others[rng.range_usize(others.len())]);
                }
            }
            scene.target(preferred, rng)
        }
    }
}

/// Structured [`CrashDiskMode`] candidates associated with `kind`, honoring
/// `configured_modes` while prioritizing asymmetric `Tear4k { keep_upper: true }`
/// ahead of `keep_upper: false` (which overlaps `PrefixPermille(500)` on a 4 KiB page).
fn crash_modes_for_kind(kind: FaultKind, configured_modes: &[CrashDiskMode]) -> Vec<CrashDiskMode> {
    let mut matched: Vec<CrashDiskMode> = configured_modes
        .iter()
        .copied()
        .filter(|mode| {
            matches!(
                (kind, mode),
                (FaultKind::CrashPrefix, CrashDiskMode::PrefixPermille { .. })
                    | (FaultKind::CrashSuffix, CrashDiskMode::SuffixPermille { .. })
                    | (
                        FaultKind::CrashDropWindow,
                        CrashDiskMode::DropWindowPermille { .. }
                    )
                    | (FaultKind::CrashTear4k, CrashDiskMode::Tear4k { .. })
            )
        })
        .collect();
    if !matched.is_empty() {
        if kind == FaultKind::CrashTear4k {
            matched.sort_by_key(|m| !matches!(m, CrashDiskMode::Tear4k { keep_upper: true }));
        }
        return matched;
    }
    match kind {
        FaultKind::CrashPrefix => vec![
            CrashDiskMode::PrefixPermille { permille: 250 },
            CrashDiskMode::PrefixPermille { permille: 500 },
            CrashDiskMode::PrefixPermille { permille: 750 },
        ],
        FaultKind::CrashSuffix => vec![
            CrashDiskMode::SuffixPermille { permille: 250 },
            CrashDiskMode::SuffixPermille { permille: 500 },
            CrashDiskMode::SuffixPermille { permille: 750 },
        ],
        FaultKind::CrashDropWindow => vec![
            CrashDiskMode::DropWindowPermille {
                start_permille: 0,
                drop_permille: 250,
            },
            CrashDiskMode::DropWindowPermille {
                start_permille: 250,
                drop_permille: 250,
            },
            CrashDiskMode::DropWindowPermille {
                start_permille: 500,
                drop_permille: 250,
            },
        ],
        FaultKind::CrashTear4k => vec![
            CrashDiskMode::Tear4k { keep_upper: true },
            CrashDiskMode::Tear4k { keep_upper: false },
        ],
        _ => Vec::new(),
    }
}

/// Zero-allocation ASCII case-insensitive substring check (`needle` is lowercase ASCII).
fn contains_ascii_icase(haystack: &str, needle_lower: &str) -> bool {
    let h = haystack.as_bytes();
    let n = needle_lower.as_bytes();
    if n.is_empty() {
        return true;
    }
    if n.len() > h.len() {
        return false;
    }
    let first = n[0];
    let limit = h.len() - n.len();
    for i in 0..=limit {
        if h[i].to_ascii_lowercase() == first
            && h[i + 1..i + n.len()]
                .iter()
                .zip(&n[1..])
                .all(|(&hb, &nb)| hb.to_ascii_lowercase() == nb)
        {
            return true;
        }
    }
    false
}

fn recovery_detector(base: &Detector, after_ns: u64) -> Detector {
    let mut keywords = base.keywords.clone();
    for extra in RECOVERY_EXTRA_KEYWORDS {
        if !keywords.iter().any(|k| k.eq_ignore_ascii_case(extra)) {
            keywords.push((*extra).to_owned());
        }
    }
    Detector {
        keywords,
        cooldown_ns: base.cooldown_ns.min(180_000_000),
        after_ns,
    }
}

/// Extract unified causal triggers (breakpoints, priority log milestones,
/// transitions, ARM64 PC bursts, spaced multi-epoch HTTP/1 service links, and
/// dirty-disk epochs) from a trajectory slice.
#[allow(clippy::too_many_arguments)]
fn extract_causal_triggers(
    trace: &Trace,
    from: usize,
    links: &[Link],
    pc_bursts: &[InterestingEvent],
    dirty_epochs: &[(Timestamp, MachineId)],
    names: &[String],
    after_ns: u64,
    horizon_ns: u64,
    detector: &Detector,
) -> Vec<CausalTrigger> {
    let mut triggers = Vec::new();
    let mut last_at: BTreeMap<(Option<MachineId>, String), u64> = BTreeMap::new();
    let log_cooldown_ns = detector.cooldown_ns.min(180_000_000);
    let lowered_detector: Vec<(&str, String)> = detector
        .keywords
        .iter()
        .map(|kw| (kw.as_str(), kw.to_ascii_lowercase()))
        .collect();

    for happening in happenings(trace, from) {
        let at_ns = happening.at.as_nanos();
        if at_ns < after_ns {
            continue;
        }
        let machine = happening.on();
        if machine == Some(MachineId::ORACLE) {
            continue;
        }
        let (source, template, exact_point, cooldown_ns) = match happening.what {
            What::Reached { name, .. } => (
                TriggerSource::Breakpoint {
                    name: name.to_owned(),
                },
                format!("break:{name}"),
                true,
                10_000_000u64,
            ),
            What::Changed(change) => {
                let label = format!("{change:?}");
                (
                    TriggerSource::Transition {
                        label: label.clone(),
                    },
                    format!("transition:{label}"),
                    false,
                    180_000_000u64,
                )
            }
            What::Said(text) => {
                let matched = PRIORITY_STRUCTURAL_KEYWORDS
                    .iter()
                    .copied()
                    .find(|kw| contains_ascii_icase(text, kw))
                    .or_else(|| {
                        lowered_detector
                            .iter()
                            .find(|(_, kw_lower)| contains_ascii_icase(text, kw_lower.as_str()))
                            .map(|(orig, _)| *orig)
                    });
                let Some(kw) = matched else {
                    continue;
                };
                (
                    TriggerSource::LogMilestone {
                        keyword: kw.to_owned(),
                    },
                    format!("log:{kw}"),
                    false,
                    log_cooldown_ns,
                )
            }
            What::Exited(code) => {
                let label = format!("exit:{code}");
                (
                    TriggerSource::Transition {
                        label: label.clone(),
                    },
                    label,
                    false,
                    180_000_000u64,
                )
            }
            What::Ready => continue,
        };
        let key = (machine, template.clone());
        if last_at
            .get(&key)
            .copied()
            .is_some_and(|prev| at_ns.saturating_sub(prev) < cooldown_ns)
        {
            continue;
        }
        last_at.insert(key, at_ns);
        triggers.push(CausalTrigger {
            at: happening.at,
            machine,
            template,
            source,
            exact_point,
            dirty_disk: false,
            rarity_weight: 1.0,
        });
    }

    // Fold in ARM64 PC bursts.
    for burst in pc_bursts {
        if burst.at.as_nanos() < after_ns || burst.machine == Some(MachineId::ORACLE) {
            continue;
        }
        triggers.push(CausalTrigger {
            at: burst.at,
            machine: burst.machine,
            template: burst.reason.clone(),
            source: TriggerSource::PcBurst { blocks: 1 },
            exact_point: false,
            dirty_disk: false,
            rarity_weight: 1.0,
        });
    }

    // Spaced multi-epoch service links (up to MAX_LINK_EPOCHS per service-link kind).
    let link_spacing_ns = if horizon_ns >= 4_800_000_000 {
        horizon_ns / 8
    } else {
        (horizon_ns / 4).min(600_000_000)
    };
    let mut link_epochs: BTreeMap<String, Vec<u64>> = BTreeMap::new();
    for link in links.iter().filter(|l| l.sent.as_nanos() >= after_ns) {
        let kind = link.by_kind(names);
        let sent_ns = link.sent.as_nanos();
        let kept = link_epochs.entry(kind.clone()).or_default();
        if kept.len() >= MAX_LINK_EPOCHS
            || kept
                .last()
                .is_some_and(|&prev| sent_ns.saturating_sub(prev) < link_spacing_ns)
        {
            continue;
        }
        kept.push(sent_ns);
        let sent_at =
            sub_duration(link.sent, Duration::from_nanos(1)).max(Timestamp::from_nanos(after_ns));
        triggers.push(CausalTrigger {
            at: sent_at,
            machine: Some(link.to),
            template: format!("link_sent:{kind}"),
            source: TriggerSource::ServiceLink {
                kind: kind.clone(),
                phase: LinkPhase::Sent,
            },
            exact_point: true,
            dirty_disk: false,
            rarity_weight: 1.0,
        });
        if let Some((_, acted_at)) = link.then {
            triggers.push(CausalTrigger {
                at: acted_at.max(Timestamp::from_nanos(after_ns)),
                machine: Some(link.from),
                template: format!("link_acted:{kind}"),
                source: TriggerSource::ServiceLink {
                    kind,
                    phase: LinkPhase::Acted,
                },
                exact_point: true,
                dirty_disk: false,
                rarity_weight: 1.0,
            });
        }
    }

    // Dirty-disk persistence anchors.
    for &(at, machine) in dirty_epochs {
        if at.as_nanos() < after_ns || machine == MachineId::ORACLE {
            continue;
        }
        let svc_kind = names
            .get(machine.index())
            .map(|n| service_kind(n.as_str()))
            .unwrap_or("svc");
        triggers.push(CausalTrigger {
            at,
            machine: Some(machine),
            template: format!("dirty_flush:{svc_kind}"),
            source: TriggerSource::DirtyDiskEpoch {
                op: DiskOp::Flush,
                nth: None,
            },
            exact_point: true,
            dirty_disk: true,
            rarity_weight: 0.95,
        });
    }

    // Compute inverse-sqrt frequency rarity weight per template within this trajectory.
    let mut freq: BTreeMap<String, usize> = BTreeMap::new();
    for trig in &triggers {
        *freq.entry(trig.template.clone()).or_insert(0) += 1;
    }
    for trig in &mut triggers {
        let count = freq.get(&trig.template).copied().unwrap_or(1).max(1) as f64;
        if trig.dirty_disk {
            trig.rarity_weight = 0.95 / count.sqrt();
        } else {
            trig.rarity_weight = 1.0 / count.sqrt();
        }
    }

    triggers.sort_by(|a, b| {
        a.at.cmp(&b.at)
            .then_with(|| a.template.cmp(&b.template))
            .then_with(|| {
                a.machine
                    .map(MachineId::index)
                    .cmp(&b.machine.map(MachineId::index))
            })
    });
    triggers
}

/// Select one representative mid-workload dirty-disk epoch per stateful
/// service kind (preferring write-active log milestones like `commit`/`wal`
/// where unflushed sectors are in flight, falling back to write HTTP links,
/// checkpoint-diff timestamps, or `mid`), keeping `dirty_flush` undiluted by
/// cluster replica count.
fn select_representative_dirty_epochs(
    write_candidates: &[CausalTrigger],
    raw_dirty: &[(Timestamp, MachineId)],
    stateful_with_disk: &BTreeSet<MachineId>,
    saw_any_evidence: bool,
    service_ids: &[MachineId],
    names: &[String],
    window: (Timestamp, Timestamp),
) -> Vec<(Timestamp, MachineId)> {
    let (ready_at, spine_end) = window;
    if spine_end <= ready_at {
        return Vec::new();
    }
    // Prefer direct write-log milestones over HTTP links so we land inside the
    // replica's actual WAL/flush window.
    let mut log_writes: BTreeMap<MachineId, Vec<Timestamp>> = BTreeMap::new();
    let mut link_writes: BTreeMap<MachineId, Vec<Timestamp>> = BTreeMap::new();
    for trig in write_candidates {
        let Some(m) = trig.machine else {
            continue;
        };
        if m == MachineId::ORACLE || (saw_any_evidence && !stateful_with_disk.contains(&m)) {
            continue;
        }
        let at = add_duration(trig.at, Duration::from_millis(1));
        if at < ready_at || at >= spine_end {
            continue;
        }
        match &trig.source {
            TriggerSource::LogMilestone { keyword }
                if matches!(
                    keyword.as_str(),
                    "commit" | "wal" | "compact" | "snapshot" | "sync" | "apply" | "flush"
                ) =>
            {
                log_writes.entry(m).or_default().push(at);
            }
            TriggerSource::ServiceLink { kind, .. } => {
                let lower = kind.to_ascii_lowercase();
                if lower.contains("`put ") || lower.contains("`post ") {
                    link_writes.entry(m).or_default().push(at);
                }
            }
            _ => {}
        }
    }

    let mut by_machine: BTreeMap<MachineId, (u8, Vec<Timestamp>)> = BTreeMap::new();
    for (m, mut times) in log_writes {
        times.sort();
        times.dedup();
        if !times.is_empty() {
            by_machine.insert(m, (2, times));
        }
    }
    for (m, mut times) in link_writes {
        if by_machine.contains_key(&m) {
            continue;
        }
        times.sort();
        times.dedup();
        if !times.is_empty() {
            by_machine.insert(m, (1, times));
        }
    }
    for &(at, m) in raw_dirty {
        if m != MachineId::ORACLE
            && at >= ready_at
            && at < spine_end
            && !by_machine.contains_key(&m)
        {
            by_machine
                .entry(m)
                .or_insert_with(|| (0, Vec::new()))
                .1
                .push(at);
        }
    }

    // Keep one representative dirty anchor per stateful service kind (preferring
    // the highest-priority write source, e.g. leader WAL commit over raw diff)
    // so `dirty_flush:{kind}` keeps `rarity_weight = 0.95` regardless of replica count.
    let mut best_by_kind: BTreeMap<&str, (u8, Timestamp, MachineId)> = BTreeMap::new();
    for (m, (prio, times)) in &by_machine {
        if times.is_empty() {
            continue;
        }
        let kind = names
            .get(m.index())
            .map(|n| service_kind(n.as_str()))
            .unwrap_or("svc");
        let pick = times[times.len() / 2];
        match best_by_kind.get(kind) {
            Some(&(prev_prio, _, _)) if prev_prio >= *prio => {}
            _ => {
                best_by_kind.insert(kind, (*prio, pick, *m));
            }
        }
    }

    let mut out: Vec<(Timestamp, MachineId)> =
        best_by_kind.values().map(|&(_, at, m)| (at, m)).collect();

    let mid = Timestamp::from_nanos(
        ready_at
            .as_nanos()
            .saturating_add(spine_end.as_nanos().saturating_sub(ready_at.as_nanos()) / 2),
    );
    if saw_any_evidence {
        for &m in stateful_with_disk {
            if m == MachineId::ORACLE {
                continue;
            }
            let kind = names
                .get(m.index())
                .map(|n| service_kind(n.as_str()))
                .unwrap_or("svc");
            if !best_by_kind.contains_key(kind) {
                best_by_kind.insert(kind, (0, mid, m));
                out.push((mid, m));
            }
        }
    } else if out.is_empty() {
        if let Some(&first_svc) = service_ids.iter().find(|&&m| m != MachineId::ORACLE) {
            out.push((mid, first_svc));
        }
    }
    out
}

/// Drop intermediate clean-spine CoW checkpoints that no trigger's rewind window
/// can ever use, always keeping `checkpoints[0]` pinned at `ready_at`.
fn prune_checkpoints_for_triggers<S>(
    checkpoints: &mut Vec<Branch<S>>,
    triggers: &[CausalTrigger],
    max_before: Duration,
    max_after: Duration,
    end: Timestamp,
) {
    if checkpoints.len() <= 2 || triggers.is_empty() {
        return;
    }
    let root_at = checkpoints[0].at();
    let mut keep = vec![false; checkpoints.len()];
    keep[0] = true;
    for trig in triggers {
        let held = matches!(trig.source, TriggerSource::Breakpoint { .. });
        let earliest = if trig.exact_point && !held {
            trig.at
        } else {
            sub_duration(trig.at, max_before)
        }
        .max(root_at);
        let latest = add_duration(trig.at, max_after).min(end).max(root_at);
        keep[checkpoint_before_index(checkpoints, earliest)] = true;
        keep[checkpoint_before_index(checkpoints, latest)] = true;
    }
    let mut idx = 0usize;
    checkpoints.retain(|_| {
        let k = keep[idx];
        idx += 1;
        k
    });
}

/// Append `dirty_epochs` triggers to an already-extracted trigger list and
/// recompute rarity weights + canonical chronological sort without rescanning the trace.
fn append_dirty_epoch_triggers(
    triggers: &mut Vec<CausalTrigger>,
    dirty_epochs: &[(Timestamp, MachineId)],
    names: &[String],
    after_ns: u64,
) {
    let mut added = false;
    for &(at, machine) in dirty_epochs {
        if at.as_nanos() < after_ns || machine == MachineId::ORACLE {
            continue;
        }
        let svc_kind = names
            .get(machine.index())
            .map(|n| service_kind(n.as_str()))
            .unwrap_or("svc");
        triggers.push(CausalTrigger {
            at,
            machine: Some(machine),
            template: format!("dirty_flush:{svc_kind}"),
            source: TriggerSource::DirtyDiskEpoch {
                op: DiskOp::Flush,
                nth: None,
            },
            exact_point: true,
            dirty_disk: true,
            rarity_weight: 0.95,
        });
        added = true;
    }
    if !added {
        return;
    }
    let mut freq: BTreeMap<String, usize> = BTreeMap::new();
    for trig in triggers.iter().filter(|t| t.dirty_disk) {
        *freq.entry(trig.template.clone()).or_insert(0) += 1;
    }
    for trig in triggers.iter_mut().filter(|t| t.dirty_disk) {
        let count = freq.get(&trig.template).copied().unwrap_or(1).max(1) as f64;
        trig.rarity_weight = 0.95 / count.sqrt();
    }
    triggers.sort_by(|a, b| {
        a.at.cmp(&b.at)
            .then_with(|| a.template.cmp(&b.template))
            .then_with(|| {
                a.machine
                    .map(MachineId::index)
                    .cmp(&b.machine.map(MachineId::index))
            })
    });
}

/// Retain priority for non-root trajectories (`id > 0`).
fn trajectory_retain_value<S>(traj: &TrajectoryNode<S>, posterior: &PosteriorView<'_>) -> f64 {
    let n_abs = posterior.abstract_visits(traj.abs_state) as f64;
    (traj.net_novelty.max(0.0) + 0.5) / ((1.0 + f64::from(traj.visits)) * (1.0 + 0.5 * n_abs))
}

/// Find the coldest non-root trajectory (`index >= 1`) to evict, breaking ties
/// deterministically by `(depth DESC, parent_step ASC, id ASC)`.
fn coldest_non_root_index<S>(
    trajectories: &[TrajectoryNode<S>],
    posterior: &PosteriorView<'_>,
) -> Option<usize> {
    if trajectories.len() <= 1 {
        return None;
    }
    let mut worst_idx = 1usize;
    let mut worst_val = trajectory_retain_value(&trajectories[1], posterior);
    for (idx, traj) in trajectories.iter().enumerate().skip(2) {
        let val = trajectory_retain_value(traj, posterior);
        let cur = &trajectories[worst_idx];
        let colder = val < worst_val
            || (val == worst_val
                && (Reverse(traj.depth), traj.parent_step, traj.id)
                    < (Reverse(cur.depth), cur.parent_step, cur.id));
        if colder {
            worst_val = val;
            worst_idx = idx;
        }
    }
    Some(worst_idx)
}

/// Evict the coldest non-root trajectory, never touching index `0` (clean spine).
fn evict_coldest_trajectory<S>(
    trajectories: &mut Vec<TrajectoryNode<S>>,
    posterior: &PosteriorView<'_>,
) -> bool {
    let Some(idx) = coldest_non_root_index(trajectories, posterior) else {
        return false;
    };
    trajectories.remove(idx);
    true
}

/// Save a speculative [`Branch`] under the deterministic `is_store_full`
/// reclamation cascade, permanently preserving `trajectories[0].checkpoints[0]`
/// and never pre-evicting healthy trajectories unless the CoW store actually fills.
fn save_with_quota_cascade<M: World>(
    run: &mut Run<M>,
    trajectories: &mut Vec<TrajectoryNode<M::Snapshot>>,
    posterior: &PosteriorView<'_>,
    trajectories_evicted: &mut usize,
) -> Result<Option<Branch<M::Snapshot>>, BranchError<M::Error>> {
    match run.save() {
        Ok(branch) => return Ok(Some(branch)),
        Err(err) if is_transient_invalid_checkpoint(&err) => return Ok(None),
        Err(err) if is_store_full(&err) => {}
        Err(err) => return Err(err),
    }

    // Step 1: Thin intermediate checkpoints on the coldest non-root trajectory
    // that has more than 2 checkpoints (preserving its index 0).
    let mut non_root_thinnable: Vec<(usize, f64)> = trajectories
        .iter()
        .enumerate()
        .skip(1)
        .filter(|(_, t)| t.checkpoints.len() > 2)
        .map(|(idx, t)| (idx, trajectory_retain_value(t, posterior)))
        .collect();
    non_root_thinnable.sort_by(|a, b| a.1.total_cmp(&b.1).then_with(|| a.0.cmp(&b.0)));
    for (idx, _) in non_root_thinnable {
        if thin_checkpoints(&mut trajectories[idx].checkpoints) {
            match run.save() {
                Ok(branch) => return Ok(Some(branch)),
                Err(err) if is_transient_invalid_checkpoint(&err) => return Ok(None),
                Err(err) if is_store_full(&err) => {}
                Err(err) => return Err(err),
            }
        }
    }

    // Step 2: Evict up to 3 coldest non-root trajectories, retrying after each drop.
    for _ in 0..3 {
        if !evict_coldest_trajectory(trajectories, posterior) {
            break;
        }
        *trajectories_evicted += 1;
        match run.save() {
            Ok(branch) => return Ok(Some(branch)),
            Err(err) if is_transient_invalid_checkpoint(&err) => return Ok(None),
            Err(err) if is_store_full(&err) => {}
            Err(err) => return Err(err),
        }
    }

    // Step 3: Thin intermediate checkpoints on the clean spine (`trajectories[0]`),
    // NEVER dropping `trajectories[0].checkpoints[0]` (the pinned `ready_at` root).
    while !trajectories.is_empty() && thin_checkpoints(&mut trajectories[0].checkpoints) {
        match run.save() {
            Ok(branch) => return Ok(Some(branch)),
            Err(err) if is_transient_invalid_checkpoint(&err) => return Ok(None),
            Err(err) if is_store_full(&err) => {}
            Err(err) => return Err(err),
        }
    }

    Ok(None)
}

/// Run unified single-lane `Atlas` or cooperative multi-lane `Atlas-Shared`
/// starting from a freshly constructed `run` (at time 0).
pub fn run_atlas<M: World>(
    mut run: Run<M>,
    world: &mut impl Restore<M>,
    config: &AtlasConfig,
) -> Result<AtlasReport, BranchError<M::Error>> {
    if config.checkpoint_interval.is_zero() {
        return Err(BranchError::Held(
            "checkpoint_interval must be positive".into(),
        ));
    }
    let mut slot_guard = SlotGuard::new(config.shared.clone(), config.lane_slot);

    let shrink_mode = Shrink::once_per_signature(config.auto_shrink);
    let (mut search, _) = Search::boot(
        &mut run,
        config.judging.clone(),
        &config.coverage,
        config.stop_on_first_failure,
        shrink_mode,
    )?;

    let ready_at = search.ready_at;
    let searched = search_atlas(run, world, config, &mut search, &mut slot_guard);
    let (stats, error) = match searched {
        Ok(stats) => (stats, None),
        // Sibling lanes may already be steering away from what this one found.
        Err(error) if !search.failures.is_empty() => {
            (AtlasStats::default(), Some(error.to_string()))
        }
        Err(error) => return Err(error),
    };
    Ok(AtlasReport {
        outcome: search.finish(),
        error,
        spine_end: stats.spine_end.unwrap_or(ready_at),
        checkpoints_taken: stats.checkpoints_taken,
        triggers_extracted: stats.triggers_extracted,
        trajectories_promoted: stats.trajectories_promoted,
        trajectories_evicted: stats.trajectories_evicted,
        abstract_states_seen: stats.abstract_states_seen,
        crash_modes_deduped: stats.crash_modes_deduped,
        scout_wall: stats.scout_wall,
        search_wall: stats.search_wall,
    })
}

/// What [`AtlasReport`] says beside what was found.
#[derive(Default)]
struct AtlasStats {
    spine_end: Option<Timestamp>,
    checkpoints_taken: usize,
    triggers_extracted: usize,
    trajectories_promoted: usize,
    trajectories_evicted: usize,
    abstract_states_seen: usize,
    crash_modes_deduped: usize,
    scout_wall: Duration,
    search_wall: Duration,
}

fn search_atlas<M: World>(
    mut run: Run<M>,
    world: &mut impl Restore<M>,
    config: &AtlasConfig,
    search: &mut Search,
    slot_guard: &mut SlotGuard,
) -> Result<AtlasStats, BranchError<M::Error>> {
    let mut lane_local = LaneLocalState::default();
    // Record per-service clean boot latency from `Entry::Ready`.
    for rec in run.trace().records() {
        if matches!(rec.entry, Entry::Ready) {
            if let Some(m) = rec.machine.filter(|&id| id != MachineId::ORACLE) {
                lane_local
                    .service_boot_ns
                    .entry(m)
                    .or_insert(rec.at.as_nanos());
            }
        }
    }

    if search.boot_failed(&mut run)? {
        let scout_wall = search.started.elapsed();
        let spine_end = run.now();
        drop(run);
        if let Some(shared) = &config.shared {
            let _ = shared.sync_epoch(config.lane_slot, 0, EpochDelta::default(), true);
            slot_guard.mark_departed();
        }
        return Ok(AtlasStats {
            spine_end: Some(spine_end),
            scout_wall,
            ..AtlasStats::default()
        });
    }

    // Phase 0: Clean spine walk (`ready_at -> ready_at + horizon`) with sparse
    // CoW checkpoints and persistent-disk tracking (only when structured crash
    // modes are enabled).
    let horizon_at = add_duration(search.ready_at, config.horizon);
    let root_cp = run.save()?;
    let mut spine_cps: Vec<Branch<M::Snapshot>> = vec![root_cp];

    let service_ids = run.barrier(|b| Ok(all_service_targets(&b.view()?)))?;
    let names = search.names().to_vec();

    let track_dirty_disks = !config.crash_modes.is_empty()
        && config
            .faults
            .iter()
            .any(|&f| is_structured_crash_disk(f) || f == FaultKind::CrashRecovery);
    let mut prev_disks: BTreeMap<MachineId, Option<String>> = BTreeMap::new();
    let mut stateless_probed: BTreeSet<MachineId> = BTreeSet::new();
    let mut saw_any_evidence = false;
    if track_dirty_disks {
        for &m in &service_ids {
            if let Some(ev) = run.execution_evidence(m)? {
                saw_any_evidence = true;
                if ev.disk.is_some() {
                    lane_local.stateful_machines.insert(m);
                } else {
                    stateless_probed.insert(m);
                }
                prev_disks.insert(m, ev.disk);
            }
        }
    }

    let mut spine_bursts = Vec::new();
    let mut baseline_sigs = BTreeSet::new();
    let mut raw_dirty_epochs: Vec<(Timestamp, MachineId)> = Vec::new();

    while run.finished().is_none() && run.now() < horizon_at {
        let next = add_duration(run.now(), config.checkpoint_interval).min(horizon_at);
        let stop = run.advance(next)?;
        spine_bursts.extend(search.coverage.observe_bursts(run.take_coverage()?));
        if let Some(failure) = search.judging.detect(&mut run)?.0 {
            if baseline_sigs.insert(triage_failure(&failure).signature) {
                search.baseline_failure(failure);
            }
            if config.stop_on_first_failure {
                break;
            }
        }
        if track_dirty_disks {
            for &m in &service_ids {
                if stateless_probed.contains(&m) {
                    continue;
                }
                if let Some(ev) = run.execution_evidence(m)? {
                    saw_any_evidence = true;
                    if let Some(ref cur_disk) = ev.disk {
                        lane_local.stateful_machines.insert(m);
                        if let Some(Some(prev_disk)) = prev_disks.get(&m) {
                            if prev_disk != cur_disk {
                                raw_dirty_epochs.push((run.now(), m));
                            }
                        }
                    } else {
                        stateless_probed.insert(m);
                    }
                    prev_disks.insert(m, ev.disk);
                }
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
                    if thin_checkpoints(&mut spine_cps) {
                        match run.save() {
                            Ok(cp) => Some(cp),
                            Err(err)
                                if is_store_full(&err) || is_transient_invalid_checkpoint(&err) =>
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
                spine_cps.push(cp);
            }
        }
    }

    let decided = !search.failures.is_empty() || finished_cleanly(&run);
    search.baseline(run.now(), decided);

    let seen_pcs: Vec<Pc> = search.coverage.seen().iter().copied().collect();
    let primed = search.prime_clean(&mut run, 0, &seen_pcs)?;
    let spine_view = primed.view;
    let spine_links = primed.links;
    let clean_features = primed.features;
    let clean_links = search.links().known();
    let clean_pcs = search.coverage.seen().clone();
    let spine_end = run.now();
    let spine_max_peers = all_service_targets(&spine_view).len();
    let spine_abs_state = compute_abstract_state_id(
        &spine_view,
        &clean_features,
        &clean_features,
        &BTreeSet::new(),
        &[],
    );
    let checkpoints_taken = spine_cps.len();
    let (spine_program, spine_trace) = run.into_parts();

    let after_ns = config.detector.after_ns.max(search.ready_at.as_nanos());
    let horizon_ns = spine_end
        .as_nanos()
        .saturating_sub(search.ready_at.as_nanos());
    let mut spine_triggers = extract_causal_triggers(
        &spine_trace,
        0,
        &spine_links,
        &spine_bursts,
        &[],
        &names,
        after_ns,
        horizon_ns,
        &config.detector,
    );
    if track_dirty_disks {
        let dirty_epochs = select_representative_dirty_epochs(
            &spine_triggers,
            &raw_dirty_epochs,
            &lane_local.stateful_machines,
            saw_any_evidence,
            &service_ids,
            &names,
            (search.ready_at, spine_end),
        );
        append_dirty_epoch_triggers(&mut spine_triggers, &dirty_epochs, &names, after_ns);
    }
    let cache_lead = config.lead_time.max(Duration::from_millis(20));
    prune_checkpoints_for_triggers(
        &mut spine_cps,
        &spine_triggers,
        cache_lead,
        Duration::from_millis(65).max(config.lead_time.saturating_mul(2)),
        spine_end,
    );
    if spine_triggers.is_empty() && spine_end > search.ready_at && !service_ids.is_empty() {
        let mid = Timestamp::from_nanos(search.ready_at.as_nanos().saturating_add(horizon_ns / 2));
        spine_triggers.push(CausalTrigger {
            at: mid,
            machine: Some(service_ids[0]),
            template: "spine:midpoint".to_owned(),
            source: TriggerSource::Transition {
                label: "spine_midpoint".to_owned(),
            },
            exact_point: false,
            dirty_disk: false,
            rarity_weight: 1.0,
        });
    }

    let mut triggers_extracted = spine_triggers.len();
    let scout_wall = search.started.elapsed();

    let mut trajectories: Vec<TrajectoryNode<M::Snapshot>> = vec![TrajectoryNode {
        id: 0,
        checkpoints: spine_cps,
        program: spine_program,
        trace: spine_trace,
        triggers: spine_triggers,
        depth: 0,
        parent_step: 0,
        abs_state: spine_abs_state,
        fault_prefix_label: String::new(),
        pending_tail: Vec::new(),
        max_peers: spine_max_peers,
        cache_visits: BTreeMap::new(),
        net_novelty: 1.0,
        visits: 0,
        end: spine_end,
    }];
    let mut next_traj_id = 1usize;

    let mut rng = Rng::new(config.seed);
    let mut standalone_posterior = FactorizedPosterior::default();
    let mut shared_snapshot = config.shared.as_ref().map(|s| s.epoch_snapshot(0));
    if let Some(snap) = &shared_snapshot {
        search.seed_shrunk_signatures(&snap.shrunk_signatures);
    }
    let mut local_delta = EpochDelta::default();
    let mut epoch = 0usize;
    let mut epoch_probes = 0usize;
    let sync_width = config.sync_epoch_probes.max(1);

    let mut probes_done = 0usize;
    let mut seq = 0usize;
    let mut trajectories_promoted = 0usize;
    let mut trajectories_evicted = 0usize;
    let mut crash_modes_deduped = 0usize;

    let max_depth = config.max_depth.max(1);
    let max_trajectories = config.max_trajectories.max(1);
    let spine_cp_cap = config.max_checkpoints_per_trajectory.max(2);
    let child_cp_cap = config.max_checkpoints_per_trajectory.clamp(2, 4);

    let shared_slot = config.shared.as_ref().map(|_| config.lane_slot);

    while probes_done < config.max_probes && !search.done() && !config.faults.is_empty() {
        let base_posterior: &FactorizedPosterior = match &shared_snapshot {
            Some(snap) => snap.as_ref(),
            None => &standalone_posterior,
        };
        let posterior_view = PosteriorView {
            base: base_posterior,
            local: &local_delta,
        };

        // Select the highest-scoring unblocked `(traj_idx, trig_idx, fault_kind, role)`
        // with per-probe, per-trajectory, and per-trigger invariants hoisted out.
        let slot_spec = shared_slot.map(|slot| (slot, if epoch == 0 { 0.38 } else { 0.16 }));
        let scorer = ProbeScorer::new(&posterior_view, &config.faults, slot_spec);
        let Some((traj_idx, trig_idx, kind, role)) = scorer.select(
            &trajectories,
            max_depth,
            &posterior_view,
            &lane_local,
            &mut rng,
        ) else {
            break;
        };

        let traj_id = trajectories[traj_idx].id;
        let traj_depth = trajectories[traj_idx].depth;
        let traj_parent_step = trajectories[traj_idx].parent_step;
        let traj_prefix_label = trajectories[traj_idx].fault_prefix_label.clone();
        let trig = trajectories[traj_idx].triggers[trig_idx].clone();

        let best_off = posterior_view.best_offset_ns(&trig.template, kind);
        let offset_ns = draw_physics_offset_ns(&trig, kind, best_off, config.lead_time, &mut rng);

        let root_at = trajectories[traj_idx].checkpoints[0].at();
        let traj_end = trajectories[traj_idx].end;
        let traj_span_ns = traj_end.as_nanos().saturating_sub(root_at.as_nanos());
        let tail_guard_ns = if traj_span_ns > 200_000_000 {
            40_000_000
        } else {
            1
        };
        let upper = sub_duration(traj_end, Duration::from_nanos(tail_guard_ns))
            .max(trig.at.min(sub_duration(traj_end, Duration::from_nanos(1))))
            .max(root_at);
        let mut inject_at = apply_signed_offset(trig.at, offset_ns).clamp(root_at, upper);
        let trig_cache_at = if trig.exact_point {
            trig.at
        } else {
            sub_duration(trig.at, cache_lead)
        }
        .max(root_at)
        .min(inject_at);

        let started = Instant::now();
        let cp_cap = if traj_idx == 0 {
            spine_cp_cap
        } else {
            child_cp_cap
        };
        let mut branch_run = rewind_trajectory(
            &mut trajectories[traj_idx],
            trig_cache_at,
            inject_at,
            cp_cap,
            world,
        )?;
        if branch_run.finished().is_some() {
            drop(branch_run);
            lane_local.blocked.insert((traj_id, trig_idx, kind, role));
            continue;
        }
        let mut scene = Scene::of(&mut branch_run)?;

        // On promoted child trajectories, if `inject_at < trig.at` and the event's
        // machine was still offline until `trig.at` (e.g. awaiting Fault #1 reboot),
        // retry right at `trig.at` so the recovered machine can be targeted.
        if traj_depth > 0
            && role == TargetRole::EventSelf
            && inject_at < trig.at
            && trig.machine.is_some_and(|m| !scene.running.contains(&m))
        {
            let retry_at = trig.at.clamp(root_at, upper);
            if retry_at > inject_at {
                drop(branch_run);
                inject_at = retry_at;
                branch_run = rewind_trajectory(
                    &mut trajectories[traj_idx],
                    inject_at,
                    inject_at,
                    cp_cap,
                    world,
                )?;
                if branch_run.finished().is_some() {
                    drop(branch_run);
                    lane_local.blocked.insert((traj_id, trig_idx, kind, role));
                    continue;
                }
                scene = Scene::of(&mut branch_run)?;
            }
        }

        let Some(target) = pick_target_for_role(&scene, trig.machine, role, &names, &mut rng)
        else {
            drop(branch_run);
            lane_local.blocked.insert((traj_id, trig_idx, kind, role));
            continue;
        };

        seq += 1;
        let id = format!("a{seq}");
        let mut structured_crash_split = false;
        let span = if is_structured_crash_disk(kind) {
            let modes = crash_modes_for_kind(kind, &config.crash_modes);
            let cursor = lane_local
                .crash_mode_cursor
                .entry((traj_id, trig_idx, kind, role))
                .or_insert(0);
            if *cursor >= modes.len() {
                drop(branch_run);
                lane_local.blocked.insert((traj_id, trig_idx, kind, role));
                continue;
            }
            let mode = modes[*cursor];
            *cursor += 1;
            if *cursor >= modes.len() {
                // Once every mode for this `(traj, trig, kind, role)` has been
                // scheduled, block further repeats of identical modes at this anchor.
                lane_local.blocked.insert((traj_id, trig_idx, kind, role));
            }
            structured_crash_split = true;
            build_crash_disk_span(target, mode, inject_at, config.fault_duration, &id)
        } else if kind == FaultKind::CrashRecovery {
            let boot_ns = lane_local
                .service_boot_ns
                .get(&target)
                .copied()
                .unwrap_or_else(|| search.ready_at.as_nanos());
            if let Some(boot_window) = adaptive_wal_boot_window(boot_ns, &mut rng) {
                build_crash_recovery_span(
                    target,
                    inject_at,
                    config.fault_duration,
                    boot_window,
                    &id,
                )
            } else {
                scene.fault(
                    kind,
                    target,
                    inject_at,
                    config.fault_duration,
                    &id,
                    &mut rng,
                )
            }
        } else {
            scene.fault(
                kind,
                target,
                inject_at,
                config.fault_duration,
                &id,
                &mut rng,
            )
        };

        let Some(span) = span else {
            drop(branch_run);
            lane_local.blocked.insert((traj_id, trig_idx, kind, role));
            continue;
        };

        // Propagate undelivered ancestor fault tails so rewinding into an active
        // fault anchor never leaves ancestor faults unhealed.
        let ancestor_tail: Vec<Input> = if trajectories[traj_idx].pending_tail.is_empty() {
            Vec::new()
        } else {
            let delivered = branch_run.program().delivered();
            trajectories[traj_idx]
                .pending_tail
                .iter()
                .filter(|inp| inp.at >= inject_at && !delivered.iter().any(|d| d.key == inp.key))
                .cloned()
                .collect()
        };

        let trace_base = branch_run.trace().len();
        let parent_fp = scene.footprint.clone();
        let healed_at = span.ends_at();
        let fault_label = if traj_prefix_label.is_empty() {
            span.label.clone()
        } else {
            format!("{traj_prefix_label} -> {}", span.label)
        };

        let can_promote = traj_depth + 1 < max_depth;
        // Build child `pending_tail` only when this probe can promote a child.
        let mut child_pending_tail: Vec<Input> = Vec::new();
        if can_promote {
            let mut seen_tail_keys: BTreeSet<&str> = BTreeSet::new();
            for inp in span
                .middle
                .iter()
                .chain(span.end.iter())
                .chain(ancestor_tail.iter())
            {
                if inp.at > inject_at && seen_tail_keys.insert(inp.key.as_str()) {
                    child_pending_tail.push(inp.clone());
                }
            }
        }

        // For structured `CrashDiskMode` probes, advance 1ns past `Crash` BEFORE
        // scheduling `Reboot` and check `Run::execution_evidence(target)` to
        // deduplicate identical post-crash `surviving_disk` digests at 0 budget cost.
        if structured_crash_split {
            let mut inputs = span.into_inputs();
            // `build_crash_disk_span` produces [CrashDisk@at, Crash@at+1ns, Reboot@t_r, Heal@t_r+1ns].
            let rest_inputs = if inputs.len() > 2 {
                inputs.split_off(2)
            } else {
                Vec::new()
            };
            let after_crash = inputs
                .get(1)
                .map(|c| add_duration(c.at, Duration::from_nanos(1)))
                .unwrap_or_else(|| add_duration(inject_at, Duration::from_nanos(2)));
            let (early_tail, late_tail): (Vec<Input>, Vec<Input>) = ancestor_tail
                .into_iter()
                .partition(|inp| inp.at <= after_crash);
            inputs.extend(early_tail);
            branch_run.extend_pending(inputs)?;
            let _ = branch_run.advance(after_crash)?;

            if branch_run.finished().is_none() {
                if let Some(ev) = branch_run.execution_evidence(target)? {
                    if ev.disposition != EvidenceDisposition::Live {
                        let key = ev.disk.unwrap_or_else(|| "<stateless>".to_owned());
                        let is_new = lane_local
                            .seen_crash_digests
                            .entry((traj_id, inject_at.as_nanos(), target))
                            .or_default()
                            .insert(key);
                        if !is_new {
                            drop(branch_run);
                            crash_modes_deduped += 1;
                            continue;
                        }
                    }
                }
            }
            let mut rem = rest_inputs;
            rem.extend(late_tail);
            if !rem.is_empty() && branch_run.finished().is_none() {
                branch_run.extend_pending(rem)?;
            }
        } else {
            let mut next_inputs = span.into_inputs();
            next_inputs.extend(ancestor_tail);
            branch_run.extend_pending(next_inputs)?;
        }

        trajectories[traj_idx].visits = trajectories[traj_idx].visits.saturating_add(1);
        probes_done += 1;

        let probe_end = add_duration(inject_at, config.probe_window);
        let mut child_cps: Vec<Branch<M::Snapshot>> = Vec::new();
        let mut recovery_pcs: BTreeSet<Pc> = BTreeSet::new();
        let mut recovery_bursts: Vec<InterestingEvent> = Vec::new();

        let fault_span_dur =
            Duration::from_nanos(healed_at.as_nanos().saturating_sub(inject_at.as_nanos()));
        let settle = if fault_span_dur.is_zero() {
            Duration::from_millis(15).min((config.probe_window / 4).max(Duration::from_nanos(1)))
        } else {
            Duration::from_millis(15).min((fault_span_dur / 4).max(Duration::from_nanos(1)))
        };
        let t_deg = add_duration(inject_at, settle);

        if can_promote && branch_run.finished().is_none() {
            let t_heal = healed_at;
            let t_mid = add_duration(
                healed_at,
                Duration::from_millis(300).min(config.probe_window / 3),
            );
            let mut raw_anchors: Vec<Timestamp> = [t_deg, t_heal, t_mid]
                .into_iter()
                .filter(|&t| t > branch_run.now() && t < probe_end)
                .collect();
            raw_anchors.sort();
            raw_anchors.dedup();
            // Skip near-duplicate anchors within 25ms to conserve CoW RAM.
            const MIN_ANCHOR_SPACING_NS: u64 = 25_000_000;
            let mut anchors: Vec<Timestamp> = Vec::with_capacity(raw_anchors.len());
            for t in raw_anchors {
                if anchors.last().is_none_or(|prev| {
                    t.as_nanos().saturating_sub(prev.as_nanos()) >= MIN_ANCHOR_SPACING_NS
                }) {
                    anchors.push(t);
                }
            }

            for anchor_at in anchors {
                if branch_run.finished().is_some() || branch_run.now() >= anchor_at {
                    continue;
                }
                let stop = branch_run.advance(anchor_at)?;
                recovery_bursts.extend(search.coverage.observe_recovery(
                    branch_run.take_coverage()?,
                    healed_at,
                    &clean_pcs,
                    &mut recovery_pcs,
                ));
                if search.judging.detect(&mut branch_run)?.0.is_some()
                    || matches!(stop, Stop::Finished(_))
                {
                    break;
                }
                if child_cps.len() < child_cp_cap {
                    let base_p: &FactorizedPosterior = match &shared_snapshot {
                        Some(snap) => snap.as_ref(),
                        None => &standalone_posterior,
                    };
                    let pv = PosteriorView {
                        base: base_p,
                        local: &local_delta,
                    };
                    if let Some(saved) = save_with_quota_cascade(
                        &mut branch_run,
                        &mut trajectories,
                        &pv,
                        &mut trajectories_evicted,
                    )? {
                        child_cps.push(saved);
                    }
                }
            }
        }

        if branch_run.finished().is_none() && branch_run.now() < probe_end {
            let _ = branch_run.advance(probe_end)?;
            recovery_bursts.extend(search.coverage.observe_recovery(
                branch_run.take_coverage()?,
                healed_at,
                &clean_pcs,
                &mut recovery_pcs,
            ));
        }

        // Capture frames, pre-judge history (`Program`, `Trace`), end timestamp,
        // and observational snapshot STRICTLY BEFORE `judge_unfinished` mutates
        // the program/trace with `judge-*` recovery and finish-breakpoint inputs!
        let prefix_frames = branch_run.take_frames();
        let will_extract_child = can_promote && !child_cps.is_empty();
        let child_links = if will_extract_child {
            extract_links(branch_run.trace(), trace_base, &prefix_frames)
        } else {
            Vec::new()
        };
        let (pre_view, pre_fp) = branch_run.barrier(|b| Ok((b.view()?, b.world_footprint()?)))?;
        let slice_features = extract_features(branch_run.trace(), trace_base, Some(&pre_view));
        let delta_wire = compute_delta_wire(&pre_fp, &parent_fp);
        let child_max_peers = all_service_targets(&pre_view).len();
        let child_end = branch_run.now();
        let (child_program, child_trace) = if will_extract_child {
            let (p, t) = branch_run.fork_history();
            (Some(p), Some(t))
        } else {
            (None, None)
        };

        // Always-judge in-place before dropping `branch_run`, reusing pre-judge
        // footprint, features, and links with zero cloning whenever judging does
        // not advance the run or emit additional frames.
        let mut judged = search.judge_with_pre_obs(
            &mut branch_run,
            trace_base,
            recovery_pcs,
            PreJudgeObs {
                footprint: &pre_fp,
                features: &slice_features,
                prefix_frames,
                prefix_links: will_extract_child.then_some(child_links.as_slice()),
            },
            Some(&parent_fp),
        )?;

        let abs_state = compute_abstract_state_id(
            &pre_view,
            &slice_features,
            &clean_features,
            &search
                .links()
                .texts_from(clean_links, &judged.scored.linked.all),
            &delta_wire,
        );

        let mut child_triggers = if can_promote && judged.failure.is_none() && !child_cps.is_empty()
        {
            if let Some(ref trace) = child_trace {
                let rec_det = recovery_detector(&config.detector, t_deg.as_nanos());
                let child_span = child_end.as_nanos().saturating_sub(t_deg.as_nanos());
                extract_causal_triggers(
                    trace,
                    trace_base,
                    &child_links,
                    &recovery_bursts,
                    &[],
                    &names,
                    t_deg.as_nanos(),
                    child_span,
                    &rec_det,
                )
            } else {
                Vec::new()
            }
        } else {
            Vec::new()
        };
        child_triggers.retain(|t| t.at < child_end);

        // Drop `branch_run` before shrinking or restoring so PV workers park cleanly.
        drop(branch_run);

        // Compute branch-delta net novelty and reward.
        let guided_score = judged.scored.guided.score;
        let delta_log_pc = (guided_score.score - guided_score.repeated).max(0.0);
        let delta_link = 2.5 * (judged.scored.linked.new as f64)
            + 0.5 * (judged.scored.linked.new_members as f64);
        let delta_net = delta_log_pc + delta_link;

        let base_posterior: &FactorizedPosterior = match &shared_snapshot {
            Some(snap) => snap.as_ref(),
            None => &standalone_posterior,
        };
        let posterior_view = PosteriorView {
            base: base_posterior,
            local: &local_delta,
        };
        let prev_abs_visits = posterior_view.abstract_visits(abs_state);
        let (reward, bug_sig, is_expected_eio) = compute_probe_reward(
            delta_net,
            prev_abs_visits,
            judged.failure.as_ref(),
            &posterior_view,
            1,
        );

        let promote = can_promote
            && judged.failure.is_none()
            && !child_cps.is_empty()
            && !child_triggers.is_empty()
            && (prev_abs_visits == 0 || guided_score.brand_new >= 2);
        judged.kept = promote;

        // Record probe and auto-shrink once per distinct signature from pinned root.
        let aim = Aim {
            parent: traj_parent_step,
            depth: traj_depth + 1,
            event: InterestingEvent {
                at: trig.at,
                machine: trig.machine,
                reason: trig.template.clone(),
                exact: trig.exact_point,
            },
            rewind_to: inject_at,
            faults: vec![(target, kind)],
            fault_label: fault_label.clone(),
            started,
        };
        let prev_shrunk_len = search.shrunk_signatures().len();
        let step = search.record(aim, judged, &trajectories[0].checkpoints[0], world);

        if search.shrunk_signatures().len() > prev_shrunk_len {
            if config.shared.is_some() {
                local_delta
                    .shrunk_signatures
                    .extend(search.shrunk_signatures().iter().cloned());
            } else {
                standalone_posterior
                    .shrunk_signatures
                    .extend(search.shrunk_signatures().iter().cloned());
            }
        }

        // Credit factorized posterior (local epoch delta in `Atlas-Shared`, or
        // direct in-place update in standalone `Atlas` to avoid transient maps).
        if config.shared.is_some() {
            record_probe_credit(
                &mut local_delta,
                &mut lane_local,
                traj_id,
                trig_idx,
                &trig.template,
                kind,
                role,
                offset_ns,
                abs_state,
                reward,
                bug_sig,
                is_expected_eio,
            );
        } else {
            standalone_posterior.record_probe(
                &trig.template,
                kind,
                role,
                offset_ns,
                abs_state,
                reward,
                bug_sig,
                is_expected_eio,
            );
            *lane_local
                .trig_pulls
                .entry((traj_id, trig_idx))
                .or_insert(0) += 1;
            *lane_local
                .exact_pulls
                .entry((traj_id, trig_idx, kind, role))
                .or_insert(0) += 1;
        }

        // Promote novel healthy child trajectory back into the pool.
        if promote {
            let base_p: &FactorizedPosterior = match &shared_snapshot {
                Some(snap) => snap.as_ref(),
                None => &standalone_posterior,
            };
            let pv = PosteriorView {
                base: base_p,
                local: &local_delta,
            };
            while trajectories.len() >= max_trajectories && trajectories.len() > 1 {
                if evict_coldest_trajectory(&mut trajectories, &pv) {
                    trajectories_evicted += 1;
                } else {
                    break;
                }
            }
            if let (Some(child_program), Some(child_trace)) = (child_program, child_trace) {
                if trajectories.len() < max_trajectories {
                    triggers_extracted += child_triggers.len();
                    trajectories_promoted += 1;
                    trajectories.push(TrajectoryNode {
                        id: next_traj_id,
                        checkpoints: child_cps,
                        program: child_program,
                        trace: child_trace,
                        triggers: child_triggers,
                        depth: traj_depth + 1,
                        parent_step: step,
                        abs_state,
                        fault_prefix_label: fault_label,
                        pending_tail: child_pending_tail,
                        max_peers: child_max_peers,
                        cache_visits: BTreeMap::new(),
                        net_novelty: delta_net,
                        visits: 0,
                        end: child_end,
                    });
                    next_traj_id += 1;
                }
            }
        }

        // Deterministic epoch synchronization in `Atlas-Shared`.
        if let Some(shared) = &config.shared {
            epoch_probes += 1;
            let will_exit = search.done() || probes_done >= config.max_probes;
            if will_exit || epoch_probes >= sync_width {
                let delta = std::mem::take(&mut local_delta);
                let next_snap = shared.sync_epoch(config.lane_slot, epoch, delta, will_exit);
                if next_snap.shrunk_signatures.len() > search.shrunk_signatures().len() {
                    search.seed_shrunk_signatures(&next_snap.shrunk_signatures);
                }
                shared_snapshot = Some(next_snap);
                epoch += 1;
                epoch_probes = 0;
                if will_exit {
                    slot_guard.mark_departed();
                    break;
                }
            }
        }
    }

    // Flush any remaining partial epoch deterministically when exiting due to
    // candidate exhaustion or zero budget.
    if let Some(shared) = &config.shared {
        if !slot_guard.departed {
            let delta = std::mem::take(&mut local_delta);
            let next_snap = shared.sync_epoch(config.lane_slot, epoch, delta, true);
            shared_snapshot = Some(next_snap);
            slot_guard.mark_departed();
        }
    }

    let abstract_states_seen = match &shared_snapshot {
        Some(snap) => PosteriorView {
            base: snap.as_ref(),
            local: &local_delta,
        }
        .distinct_abstract_states(),
        None => standalone_posterior.abstract_state_visits.len(),
    };
    let search_wall = search.started.elapsed().saturating_sub(scout_wall);
    Ok(AtlasStats {
        spine_end: Some(spine_end),
        checkpoints_taken,
        triggers_extracted,
        trajectories_promoted,
        trajectories_evicted,
        abstract_states_seen,
        crash_modes_deduped,
        scout_wall,
        search_wall,
    })
}

/// Rewind `traj` to `target_at`, opportunistically caching one intermediate
/// CoW anchor at `cache_at` (`cp_at < cache_at <= target_at`) when the replay
/// gap is large and quota permits.
fn rewind_trajectory<M: World>(
    traj: &mut TrajectoryNode<M::Snapshot>,
    cache_at: Timestamp,
    target_at: Timestamp,
    cp_cap: usize,
    world: &mut impl Restore<M>,
) -> Result<Run<M>, BranchError<M::Error>> {
    let history = History {
        program: &traj.program,
        trace: &traj.trace,
    };
    let cp_idx = checkpoint_before_index(&traj.checkpoints, target_at);
    let cp_at = traj.checkpoints[cp_idx].at();
    let cache_at = cache_at.min(target_at);
    let gap_ns = cache_at.as_nanos().saturating_sub(cp_at.as_nanos());
    let visits = traj.cache_visits.entry(cache_at.as_nanos()).or_insert(0);
    *visits += 1;
    let should_cache = traj.checkpoints.len() < cp_cap
        && cache_at > cp_at
        && (gap_ns >= REWIND_CACHE_IMMEDIATE_GAP_NS
            || (*visits >= 2 && gap_ns >= REWIND_CACHE_REPEAT_GAP_NS));
    if should_cache {
        let (run, cached) =
            traj.checkpoints[cp_idx].rewind_caching(history, cache_at, target_at, world)?;
        if let Some(branch) = cached {
            if traj.checkpoints[cp_idx].at() < branch.at() {
                let pos = traj
                    .checkpoints
                    .partition_point(|existing| existing.at() < branch.at());
                if traj
                    .checkpoints
                    .get(pos)
                    .is_none_or(|existing| existing.at() != branch.at())
                {
                    traj.checkpoints.insert(pos, branch);
                }
            }
        }
        return Ok(run);
    }
    traj.checkpoints[cp_idx].rewind(history, target_at, world)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{FailureKind, Observation};
    use seedbox_driver::{
        driver::{Action, FaultHandle, InputKey, MachineView, Target},
        pv::DeviceFault,
    };
    use seedbox_engine_protocol::control::{DiskEffect, DiskScope};

    fn world_view(states: &[(usize, MachineState)], handles: usize) -> WorldView {
        WorldView {
            machines: states
                .iter()
                .map(|&(idx, state)| MachineView {
                    id: MachineId::at(idx),
                    name: Some(if idx == 0 {
                        "oracle".to_owned()
                    } else {
                        format!("n{idx}")
                    }),
                    state,
                })
                .collect(),
            handles: (0..handles)
                .map(|i| FaultHandle::named(format!("h{i}")).unwrap())
                .collect(),
        }
    }

    fn make_trigger(at_ns: u64, template: &str, exact_point: bool, rarity: f64) -> CausalTrigger {
        CausalTrigger {
            at: Timestamp::from_nanos(at_ns),
            machine: Some(MachineId::at(1)),
            template: template.to_owned(),
            source: TriggerSource::LogMilestone {
                keyword: template.to_owned(),
            },
            exact_point,
            dirty_disk: false,
            rarity_weight: rarity,
        }
    }

    fn expected_eio_failure() -> Failure {
        let program = Program::new(vec![Input::action(
            Timestamp::from_nanos(10),
            InputKey::new("eio-start").unwrap(),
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
        Failure {
            at: Timestamp::from_nanos(20),
            kind: FailureKind::ServiceUnhealthy {
                machine: "n1".into(),
                reason: "fatal log: Input/output error".into(),
            },
            program,
            detail: "eio".into(),
            oracle_tail: Vec::new(),
            service_alerts: vec!["[0.020s m1] fatal: Input/output error".into()],
            oracle_class: None,
            observed: Observation::at(Timestamp::from_nanos(20)),
        }
    }

    fn real_bug_failure(tag: &str) -> Failure {
        Failure {
            at: Timestamp::from_nanos(50),
            kind: FailureKind::OracleFailed { code: 1 },
            program: Program::default(),
            detail: tag.to_owned(),
            oracle_tail: vec![format!("RESULT fail {tag}")],
            service_alerts: Vec::new(),
            oracle_class: Some(tag.to_owned()),
            observed: Observation::at(Timestamp::from_nanos(50)),
        }
    }

    #[test]
    fn factorized_puct_marginal_decay_prevents_early_timestamp_clustering() {
        let mut posterior = FactorizedPosterior::default();
        let mut local = LaneLocalState::default();
        let triggers = [
            make_trigger(100, "log:compact", false, 1.0),
            make_trigger(200, "break:fence", true, 1.0),
            make_trigger(300, "log:snapshot", false, 1.0),
            make_trigger(400, "link_sent:put", true, 1.0),
        ];
        let faults = [
            FaultKind::Crash,
            FaultKind::Pause,
            FaultKind::Partition,
            FaultKind::DiskLatency,
            FaultKind::ClockSkew,
            FaultKind::TcpReset,
        ];
        let spine = [TrajectoryNode::<()> {
            id: 0,
            checkpoints: Vec::new(),
            program: Program::default(),
            trace: Trace::default(),
            triggers: triggers.to_vec(),
            depth: 0,
            parent_step: 0,
            abs_state: AbstractStateId(1),
            fault_prefix_label: String::new(),
            pending_tail: Vec::new(),
            max_peers: 2,
            cache_visits: BTreeMap::new(),
            net_novelty: 1.0,
            visits: 0,
            end: Timestamp::from_nanos(500),
        }];
        let mut rng = Rng::new(42);
        let mut visited_triggers = BTreeSet::new();
        let mut visited_faults = BTreeSet::new();
        let empty = EpochDelta::default();

        for step in 0..8 {
            let pv = PosteriorView {
                base: &posterior,
                local: &empty,
            };
            let scorer = ProbeScorer::new(&pv, &faults, None);
            let (_, ti, kind, _) = scorer
                .select(&spine, 1, &pv, &local, &mut rng)
                .expect("untried probes are left");
            visited_triggers.insert(ti);
            visited_faults.insert(kind);
            let mut delta = EpochDelta::default();
            record_probe_credit(
                &mut delta,
                &mut local,
                0,
                ti,
                &triggers[ti].template,
                kind,
                TargetRole::EventSelf,
                0,
                AbstractStateId(100 + step),
                0.5,
                None,
                false,
            );
            posterior.merge_delta(&delta);
        }

        // Marginal decay on `n_tmpl`, `n_trig`, and `n_fault` must sweep ALL 4
        // distinct triggers and at least 5 fault kinds within 8 probes instead
        // of clustering onto 8 faults at the single earliest trigger.
        assert_eq!(
            visited_triggers.len(),
            triggers.len(),
            "expected all 4 triggers swept, got {visited_triggers:?}"
        );
        assert!(
            visited_faults.len() >= 5,
            "expected >=5 fault families swept, got {visited_faults:?}"
        );
    }

    #[test]
    fn eio_fail_stop_earns_zero_bonus_and_signature_deflation_caps_repeats() {
        let mut posterior = FactorizedPosterior::default();
        let empty = EpochDelta::default();
        let eio = expected_eio_failure();

        // Expected fail-stop on EIO earns zero failure bonus (and actively reduces
        // reward compared to a clean probe with identical novelty).
        let pv = PosteriorView {
            base: &posterior,
            local: &empty,
        };
        let (clean_r, _, _) = compute_probe_reward(0.0, 1, None, &pv, 1);
        let (eio_r, eio_sig, is_eio) = compute_probe_reward(0.0, 1, Some(&eio), &pv, 1);
        assert!(is_eio);
        assert!(eio_sig.is_none());
        assert_eq!(clean_r, 0.0);
        assert_eq!(eio_r, 0.0);
        let (clean_nov, _, _) = compute_probe_reward(4.0, 1, None, &pv, 1);
        let (eio_nov, _, _) = compute_probe_reward(4.0, 1, Some(&eio), &pv, 1);
        assert!(
            eio_nov < clean_nov,
            "EIO fail-stop must suppress reward ({eio_nov} vs {clean_nov})"
        );

        // Signature deflation: 1st hit -> +4.5, 2nd hit -> +0.4, 3rd+ hit -> 0.0.
        let bug = real_bug_failure("LOST_WRITE");
        let mut rewards = Vec::new();
        for _ in 0..3 {
            let pv = PosteriorView {
                base: &posterior,
                local: &empty,
            };
            let (r, sig, is_eio) = compute_probe_reward(0.0, 1, Some(&bug), &pv, 1);
            assert!(!is_eio);
            rewards.push(r);
            let mut delta = EpochDelta::default();
            if let Some(s) = sig {
                *delta.bug_hits.entry(s).or_insert(0) += 1;
            }
            posterior.merge_delta(&delta);
        }
        assert!((rewards[0] - 4.5).abs() < 1e-9, "{rewards:?}");
        assert!((rewards[1] - 0.4).abs() < 1e-9, "{rewards:?}");
        assert!((rewards[2] - 0.0).abs() < 1e-9, "{rewards:?}");
    }

    #[test]
    fn abstract_state_id_collapses_quiescent_slices_and_separates_divergent_states() {
        let clean_view = world_view(
            &[
                (0, MachineState::Running),
                (1, MachineState::Running),
                (2, MachineState::Running),
            ],
            0,
        );
        let clean_features: BTreeSet<u64> = [10, 20, 30, 40].into_iter().collect();
        let slice_early: BTreeSet<u64> = [10, 20].into_iter().collect();
        let slice_late: BTreeSet<u64> = [30, 40].into_iter().collect();
        let empty_links = BTreeSet::new();

        // Time-shifted quiescent post-heal slices with only baseline features collapse!
        let id_early = compute_abstract_state_id(
            &clean_view,
            &slice_early,
            &clean_features,
            &empty_links,
            &[],
        );
        let id_late =
            compute_abstract_state_id(&clean_view, &slice_late, &clean_features, &empty_links, &[]);
        assert_eq!(
            id_early, id_late,
            "quiescent post-heal slices must collapse to the same AbstractStateId"
        );

        // Divergent log feature produces a distinct AbstractStateId.
        let slice_div: BTreeSet<u64> = [10, 999].into_iter().collect();
        let id_div =
            compute_abstract_state_id(&clean_view, &slice_div, &clean_features, &empty_links, &[]);
        assert_ne!(id_early, id_div);

        // Degraded machine state (Down) or active fault handle diverges.
        let degraded_view = world_view(
            &[
                (0, MachineState::Running),
                (1, MachineState::Down),
                (2, MachineState::Running),
            ],
            1,
        );
        let id_deg = compute_abstract_state_id(
            &degraded_view,
            &slice_early,
            &clean_features,
            &empty_links,
            &[],
        );
        assert_ne!(id_early, id_deg);

        // New service link or branch-delta wire edge diverges.
        let new_links = BTreeSet::from(["n -> s3: put /b"]);
        let id_link =
            compute_abstract_state_id(&clean_view, &slice_early, &clean_features, &new_links, &[]);
        let id_wire = compute_abstract_state_id(
            &clean_view,
            &slice_early,
            &clean_features,
            &empty_links,
            &[(77, 1)],
        );
        assert_ne!(id_early, id_link);
        assert_ne!(id_early, id_wire);
        assert_ne!(id_link, id_wire);
    }

    #[test]
    fn shared_campaign_memory_reduces_deterministically_regardless_of_arrival_order_and_departure()
    {
        let make_delta = |slot: usize, reward: f64, offset: i64, bug: &str| {
            let mut d = EpochDelta::default();
            d.by_template.insert(
                "log:compact".to_owned(),
                ArmStats {
                    pulls: 1,
                    reward_sum: reward,
                },
            );
            d.by_fault.insert(
                FaultKind::Crash,
                ArmStats {
                    pulls: 1,
                    reward_sum: reward,
                },
            );
            d.by_role.insert(
                TargetRole::EventSelf,
                ArmStats {
                    pulls: 1,
                    reward_sum: reward,
                },
            );
            // Tie on equal reward (3.0) across slots 0 and 2 must deterministically
            // keep slot 0's offset (-100) regardless of thread arrival order!
            d.best_offset_ns.insert(
                ("log:compact".to_owned(), FaultKind::Crash),
                (reward, offset),
            );
            d.bug_hits.insert(bug.to_owned(), 1);
            d.shrunk_signatures.insert(format!("sig-{slot}"));
            d.abstract_state_visits
                .insert(AbstractStateId(slot as u64), 1);
            d.pulls = 1;
            d
        };

        let run_order = |order: [usize; 3]| {
            let mem = Arc::new(SharedCampaignMemory::new(3));
            let deltas = [
                make_delta(0, 3.0, -100, "BUG_A"),
                make_delta(1, 1.25, 250, "BUG_B"),
                make_delta(2, 3.0, 999, "BUG_A"),
            ];
            let barriers: [Arc<std::sync::Barrier>; 2] = [
                Arc::new(std::sync::Barrier::new(2)),
                Arc::new(std::sync::Barrier::new(2)),
            ];
            std::thread::scope(|scope| {
                // Force deterministic staggered arrival order without any host sleep:
                // rank 0 enters first, waits for nothing, rank 1 & 2 follow.
                for (rank, &slot) in order.iter().enumerate() {
                    let mem = Arc::clone(&mem);
                    let delta = deltas[slot].clone();
                    let b0 = Arc::clone(&barriers[0]);
                    let b1 = Arc::clone(&barriers[1]);
                    scope.spawn(move || {
                        if rank == 1 {
                            b0.wait();
                        } else if rank == 2 {
                            b1.wait();
                        }
                        // Slot 1 departs early after epoch 0; slots 0 and 2 continue to epoch 1.
                        let departing_e0 = slot == 1;
                        if rank == 0 {
                            b0.wait();
                            b1.wait();
                        }
                        let snap1 = mem.sync_epoch(slot, 0, delta, departing_e0);
                        if !departing_e0 {
                            let mut d2 = EpochDelta {
                                pulls: 2,
                                ..EpochDelta::default()
                            };
                            d2.by_fault.insert(
                                FaultKind::Pause,
                                ArmStats {
                                    pulls: 2,
                                    reward_sum: (slot as f64) + 0.5,
                                },
                            );
                            let snap2 = mem.sync_epoch(slot, 1, d2, true);
                            assert_eq!(snap2.total_pulls, 7);
                        } else {
                            assert_eq!(snap1.total_pulls, 3);
                        }
                    });
                }
            });
            (*mem.snapshot()).clone()
        };

        let forward = run_order([0, 1, 2]);
        let reversed = run_order([2, 1, 0]);
        let mixed = run_order([1, 2, 0]);
        assert_eq!(forward, reversed);
        assert_eq!(forward, mixed);
        assert_eq!(
            forward
                .best_offset_ns
                .get(&("log:compact".to_owned(), FaultKind::Crash)),
            Some(&(3.0, -100)),
            "lowest lane_slot must deterministically win reward ties"
        );
        assert_eq!(forward.seen_bug_counts.get("BUG_A"), Some(&2));
        assert_eq!(forward.shrunk_signatures.len(), 3);
    }

    #[test]
    fn slot_guard_departure_unblocks_sibling_lanes_on_early_error() {
        let mem = Arc::new(SharedCampaignMemory::new(2));
        std::thread::scope(|scope| {
            let m0 = Arc::clone(&mem);
            let t0 = scope.spawn(move || {
                let mut guard = SlotGuard::new(Some(Arc::clone(&m0)), 0);
                let d = EpochDelta {
                    pulls: 1,
                    ..EpochDelta::default()
                };
                let snap = m0.sync_epoch(0, 0, d, true);
                guard.mark_departed();
                snap
            });
            let m1 = Arc::clone(&mem);
            let t1 = scope.spawn(move || {
                // Lane 1 errors before submitting epoch 0; dropping `SlotGuard`
                // must depart slot 1 and wake lane 0 cleanly.
                let _guard = SlotGuard::new(Some(m1), 1);
            });
            t1.join().unwrap();
            let snap = t0.join().unwrap();
            assert_eq!(snap.total_pulls, 1);
        });
    }

    #[test]
    fn single_lane_atlas_is_bit_for_bit_deterministic_for_same_seed() {
        use seedbox_driver::{
            driver::{Checkpoint, Driver},
            pv::{Output, Response, Stream},
            test_support::{definition, floor},
        };
        use seedbox_machine::machine::{ExitReason, Machine, RunContext, StopReason};

        #[derive(Clone)]
        struct DetNode {
            idx: usize,
            emitted_ready: bool,
            emitted_log: bool,
        }
        impl Machine for DetNode {
            type Context = ();
            type Error = String;
            type Snapshot = Self;
            fn run(
                &mut self,
                context: &mut RunContext<'_, ()>,
                upto: Timestamp,
            ) -> Result<StopReason, Self::Error> {
                let now = context.clock.now();
                let mut emit = |t: u64, payload| {
                    context
                        .outbox
                        .emit(Output {
                            at: Timestamp::from_nanos(t),
                            payload,
                        })
                        .unwrap();
                };
                if !self.emitted_ready && upto.as_nanos() >= 10_000_000 {
                    self.emitted_ready = true;
                    emit(10_000_000u64.max(now), Response::Ready);
                }
                if self.idx == 1 && !self.emitted_log && upto.as_nanos() >= 80_000_000 {
                    self.emitted_log = true;
                    emit(
                        80_000_000u64.max(now),
                        Response::ApplicationOutput {
                            stream: Stream::Stdout,
                            bytes: b"starting compact segment=1\n".to_vec(),
                        },
                    );
                }
                if self.idx == 0 && upto.as_nanos() >= 600_000_000 {
                    emit(
                        600_000_000u64.max(now),
                        Response::ApplicationOutcome { code: 0 },
                    );
                    return Ok(StopReason::Exited {
                        reached: Timestamp::from_nanos(600_000_000u64.max(now)),
                        reason: ExitReason::ProgramExit { code: 0 },
                    });
                }
                Ok(StopReason::BoundaryReached)
            }
            fn snapshot(&mut self) -> Result<Self::Snapshot, Self::Error> {
                Ok(self.clone())
            }
        }

        let make_driver = || {
            let step = Duration::from_millis(5);
            let mut nodes = (0..3)
                .map(|idx| DetNode {
                    idx,
                    emitted_ready: false,
                    emitted_log: false,
                })
                .collect::<Vec<_>>()
                .into_iter();
            Driver::new_seeded(
                Timestamp::from_nanos(0),
                step,
                7,
                || Ok(()),
                definition("oracle"),
                vec![definition("n1"), definition("n2")],
                vec![],
                floor(step),
                move |_| Ok(nodes.next().unwrap()),
            )
            .unwrap()
        };
        let mut restore = |cp: &Checkpoint<DetNode>| {
            Driver::from_checkpoint(
                cp,
                || Ok(()),
                |s: &DetNode| Ok(s.clone()),
                |_| unreachable!(),
            )
        };
        let cfg = AtlasConfig {
            seed: 99,
            horizon: Duration::from_millis(200),
            checkpoint_interval: Duration::from_millis(100),
            lead_time: Duration::from_millis(20),
            fault_duration: Duration::from_millis(40),
            probe_window: Duration::from_millis(150),
            max_probes: 6,
            max_depth: 2,
            faults: vec![FaultKind::Crash, FaultKind::Pause, FaultKind::Partition],
            stop_on_first_failure: false,
            auto_shrink: false,
            judging: Judging {
                ready_timeout: Duration::from_millis(100),
                ..Judging::default()
            },
            ..AtlasConfig::default()
        };

        let r1 = run_atlas(
            Run::new(make_driver(), Program::default()).unwrap(),
            &mut restore,
            &cfg,
        )
        .unwrap();
        let r2 = run_atlas(
            Run::new(make_driver(), Program::default()).unwrap(),
            &mut restore,
            &cfg,
        )
        .unwrap();

        #[derive(Debug, PartialEq, Eq)]
        struct ProbeSummary {
            step: usize,
            parent: usize,
            depth: usize,
            event: InterestingEvent,
            rewind_to: Timestamp,
            faults: Vec<(MachineId, FaultKind)>,
            fault_label: String,
            until: Timestamp,
            decided: bool,
            failure: Option<String>,
            score_bits: u64,
            brand_new: usize,
            kept: bool,
        }
        let summarize = |r: &AtlasReport| {
            r.outcome
                .probes
                .iter()
                .map(|p| ProbeSummary {
                    step: p.step,
                    parent: p.parent,
                    depth: p.depth,
                    event: p.event.clone(),
                    rewind_to: p.rewind_to,
                    faults: p.faults.clone(),
                    fault_label: p.fault_label.clone(),
                    until: p.verdict.until,
                    decided: p.verdict.decided,
                    failure: p.verdict.failure.clone(),
                    score_bits: p.verdict.score.to_bits(),
                    brand_new: p.verdict.brand_new,
                    kept: p.verdict.kept,
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(summarize(&r1), summarize(&r2));
        assert!(r1.outcome.probes.len() > 1);
    }

    fn link(said: &str) -> Link {
        Link {
            from: MachineId::at(1),
            said: said.into(),
            sent: Timestamp::from_nanos(10),
            to: MachineId::at(2),
            then: None,
        }
    }

    /// A lane that made `clean` links without a fault and then `branch`.
    fn state_after(clean: &[&str], branch: &[&str]) -> AbstractStateId {
        let names = ["oracle", "n1", "s3"].map(str::to_owned);
        let view = world_view(&[(0, MachineState::Running), (1, MachineState::Running)], 0);
        let none = BTreeSet::new();
        let mut book = crate::links::LinkBook::default();
        for said in clean {
            book.observe(&[link(said)], &names);
        }
        let known = book.known();
        let branch: Vec<Link> = branch.iter().map(|said| link(said)).collect();
        let all = book.observe(&branch, &names).all;
        compute_abstract_state_id(&view, &none, &none, &book.texts_from(known, &all), &[])
    }

    #[test]
    fn state_ids_mean_the_same_in_every_lane() {
        let a = state_after(&["get /a"], &["put /b"]);
        assert_eq!(a, state_after(&["get /c", "get /a"], &["put /b"]));
        assert_ne!(a, state_after(&["get /a"], &["put /d"]));
    }

    #[test]
    fn a_new_link_is_a_new_state_however_many_clean_ones_repeat() {
        let clean = ["get /a", "get /b", "get /c", "get /d", "get /e", "get /f"];
        let mut faulted = clean.to_vec();
        faulted.push("put /never-seen");
        assert_ne!(state_after(&clean, &clean), state_after(&clean, &faulted));
    }

    #[test]
    fn a_fault_a_held_machine_refuses_starts_before_the_breakpoint() {
        let mut trig = make_trigger(1_000_000_000, "break:fence", true, 1.0);
        trig.source = TriggerSource::Breakpoint {
            name: "fence".into(),
        };
        let mut rng = Rng::new(3);
        for best in [None, Some((5.0, 0)), Some((5.0, 9_000_000))] {
            for _ in 0..16 {
                let mut offset = |kind| {
                    draw_physics_offset_ns(&trig, kind, best, Duration::from_millis(50), &mut rng)
                };
                assert!(offset(FaultKind::Pause) < 0);
                assert!(offset(FaultKind::DiskEio) < 0);
            }
        }
        let crash = draw_physics_offset_ns(
            &trig,
            FaultKind::Crash,
            None,
            Duration::from_millis(50),
            &mut rng,
        );
        assert!(crash >= 0);
    }
}
