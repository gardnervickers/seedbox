//! Factorized marginal UCB/PUCT bookkeeping for the look-back bandits in
//! [`scout`](crate::scout) and [`chain`](crate::chain), and for the fault
//! bandit in [`explore`](crate::explore).
//!
//! Instead of giving every untried `(event, fault)` cell an infinite priority
//! (`UNTRIED_SCORE = 1e6`) that prevents exploitation whenever the probe budget
//! is smaller than `events * faults`, [`Cells`] pools empirical reward across
//! marginal statistics (event template, event instance, fault kind, and target
//! role) with Empirical-Bayes shrinkage and a finite marginal exploration bonus
//! weighted by template rarity. Every draw comes from the caller's seeded
//! [`Rng`], so arm choice stays a pure function of `(seed, outcomes)`.
use crate::{faults::FaultKind, signals::NoveltyScore, triage_failure, Failure, FailureClass, Rng};
use seedbox_driver::driver::MachineId;
use std::collections::{BTreeMap, BTreeSet};

/// Exploration constant of the UCB confidence term.
const EXPLORATION: f64 = 1.4;
/// Empirical-Bayes prior mean for an unobserved marginal or cell.
const PRIOR_MEAN: f64 = 1.0;
/// Reward for a probe that produced a failure signature nobody has seen.
const NEW_SIGNATURE_REWARD: f64 = 5.0;
/// Reward for a probe that repeated a signature this cell already found.
const REPEAT_SIGNATURE_REWARD: f64 = 1.5;
/// Hits per cell beyond which repeats stop earning reward.
const MAX_REWARDED_HITS: usize = 2;

/// Whether a fault targets the machine that emitted the triggering event or a
/// distinct running peer replica (e.g. a quiet follower).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum TargetRole {
    EventSelf,
    PeerReplica,
}

impl TargetRole {
    fn index(self) -> usize {
        match self {
            Self::EventSelf => 0,
            Self::PeerReplica => 1,
        }
    }
}

/// Fault physics: point/fail-stop/freeze faults act at a single instant and
/// should strike at or into an active transition window rather than 30-50ms
/// before the operation begins.
pub(crate) fn is_point_or_freeze_fault(kind: FaultKind) -> bool {
    matches!(
        kind,
        FaultKind::Crash
            | FaultKind::CrashRecovery
            | FaultKind::CrashPrefix
            | FaultKind::CrashSuffix
            | FaultKind::CrashDropWindow
            | FaultKind::CrashTear4k
            | FaultKind::Stop
            | FaultKind::Pause
            | FaultKind::FreezeProcess
            | FaultKind::DropConn
    )
}

/// Structural metadata attached to each look-back cell for marginal pooling,
/// rarity weighting, fault-physics timing, and target-role selection.
#[derive(Clone, Debug)]
pub(crate) struct CellMeta {
    pub event_id: usize,
    pub template: String,
    pub fault: Option<FaultKind>,
    pub exact: bool,
    pub has_machine: bool,
}

/// Empirical-Bayes shrunk mean with pseudo-count `1.0`.
fn shrunk_mean(stat: Option<&(usize, f64)>, prior: f64) -> f64 {
    let (n, sum) = stat.copied().unwrap_or((0, 0.0));
    (sum + prior) / (n as f64 + 1.0)
}

/// One bandit arm: a cell or marginal factor's accumulated outcomes.
#[derive(Clone, Debug)]
pub(crate) struct Arm {
    /// Rewarded failures found through this cell.
    pub hits: usize,
    pub reward_sum: f64,
    pub attempts: usize,
    /// Look-back offset that last paid off, used to centre the next draw.
    pub best_lead_ns: u64,
    /// Signed timing offset relative to `event.at` that last paid off.
    pub best_offset_ns: Option<i64>,
    /// Highest net novelty observed so far on this arm (used to avoid locking
    /// onto an unremarkable first pull's timing offset when `hits == 0`).
    pub best_novelty: f64,
}

impl Arm {
    pub(crate) fn new(base_lead_ns: u64) -> Self {
        Self {
            hits: 0,
            reward_sum: 0.0,
            attempts: 0,
            best_lead_ns: base_lead_ns,
            best_offset_ns: None,
            best_novelty: 0.0,
        }
    }
}

/// What a probe's failure is worth, whichever arms chose the probe.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Finding {
    /// No failure, or an expected fail-stop on injected EIO.
    Nothing,
    New,
    Repeat,
}

impl Finding {
    /// Classify `failure` and remember its signature.
    fn of(failure: Option<&Failure>, seen_signatures: &mut BTreeSet<String>) -> Self {
        let Some(failure) = failure else {
            return Self::Nothing;
        };
        let triage = triage_failure(failure);
        let is_new = seen_signatures.insert(triage.signature);
        match triage.class {
            FailureClass::ExpectedFailStopOnEio => Self::Nothing,
            _ if is_new => Self::New,
            _ => Self::Repeat,
        }
    }
}

impl Arm {
    /// Add one attempt worth `novelty` that ended in `finding`, scaled by
    /// `share` (`1.0 / k` for `k`-fault steps). Returns the total reward added
    /// and whether the finding itself earned a signature reward.
    fn credit_scaled(&mut self, novelty: f64, finding: Finding, share: f64) -> (f64, bool) {
        self.attempts += 1;
        let mut added = novelty * share;
        let bug_reward = match finding {
            Finding::New => Some(NEW_SIGNATURE_REWARD * share),
            Finding::Repeat if self.hits < MAX_REWARDED_HITS => {
                Some(REPEAT_SIGNATURE_REWARD * share)
            }
            _ => None,
        };
        let rewarded = if let Some(reward) = bug_reward {
            added += reward;
            self.hits += 1;
            true
        } else {
            false
        };
        self.reward_sum += added;
        (added, rewarded)
    }

    /// Finite Empirical-Bayes UCB score (no `1e6` untried starvation).
    fn ucb(&self, ln_pulls: f64) -> f64 {
        let mean = (self.reward_sum + PRIOR_MEAN) / (self.attempts as f64 + 1.0);
        let bonus = EXPLORATION * (ln_pulls / (1.0 + self.attempts as f64)).sqrt();
        mean + bonus
    }
}

/// Which faults to try in [`explore`](crate::explore): one bandit over the
/// machine a fault hits and one over its kind, whose scores add up. A bandit
/// over pairs would spend a whole budget trying each pair once.
#[derive(Default)]
pub(crate) struct FaultBandit {
    targets: BTreeMap<MachineId, Arm>,
    kinds: BTreeMap<FaultKind, Arm>,
    pulls: usize,
    seen_signatures: BTreeSet<String>,
}

impl FaultBandit {
    /// Every fault that could be made, the most promising first.
    pub(crate) fn rank(
        &self,
        targets: &[MachineId],
        kinds: &[FaultKind],
        rng: &mut Rng,
    ) -> Vec<(MachineId, FaultKind)> {
        let ln_pulls = ((self.pulls + 2) as f64).ln();
        let untried_score = PRIOR_MEAN + EXPLORATION * ln_pulls.sqrt();
        let score = |arm: Option<&Arm>| arm.map_or(untried_score, |arm| arm.ucb(ln_pulls));
        let mut faults = Vec::with_capacity(targets.len() * kinds.len());
        for target in targets {
            for kind in kinds {
                let jitter = (rng.next_u64() & 0xffff) as f64 / 65536.0 * 0.25;
                let score = score(self.targets.get(target)) + score(self.kinds.get(kind)) + jitter;
                faults.push((score, (*target, *kind)));
            }
        }
        faults.sort_by(|a, b| b.0.total_cmp(&a.0));
        faults.into_iter().map(|(_, fault)| fault).collect()
    }

    /// Credit one step to each fault it injected (PC-block novelty), splitting
    /// credit `1 / k` across `k` co-injected faults.
    pub(crate) fn credit(
        &mut self,
        faults: &[(MachineId, FaultKind)],
        new_blocks: usize,
        failure: Option<&Failure>,
    ) {
        let novelty = (1.0 + new_blocks as f64).ln();
        self.credit_score(faults, novelty, failure);
    }

    /// Credit one step with combined net novelty and PC blocks, splitting
    /// credit `1 / k` across `k` co-injected faults.
    #[allow(dead_code)]
    pub(crate) fn credit_novelty(
        &mut self,
        faults: &[(MachineId, FaultKind)],
        score: &NoveltyScore,
        new_blocks: usize,
        failure: Option<&Failure>,
    ) {
        let net_signal = (score.score - score.repeated).max(0.0);
        let novelty = (1.0 + net_signal + new_blocks as f64).ln();
        self.credit_score(faults, novelty, failure);
    }

    fn credit_score(
        &mut self,
        faults: &[(MachineId, FaultKind)],
        novelty: f64,
        failure: Option<&Failure>,
    ) {
        if faults.is_empty() {
            return;
        }
        let share = 1.0 / faults.len() as f64;
        let finding = Finding::of(failure, &mut self.seen_signatures);
        for &(target, kind) in faults {
            self.pulls += 1;
            let target = self.targets.entry(target).or_insert_with(|| Arm::new(0));
            target.credit_scaled(novelty, finding, share);
            let kind = self.kinds.entry(kind).or_insert_with(|| Arm::new(0));
            kind.credit_scaled(novelty, finding, share);
        }
    }
}

/// Pick the next arm by finite Empirical-Bayes UCB, breaking ties with a small
/// seeded jitter.
fn pick_ucb(arms: &[&Arm], total_pulls: usize, rng: &mut Rng) -> usize {
    let ln_n = ((total_pulls + 2) as f64).ln();
    let mut best_idx = 0usize;
    let mut best_score = f64::NEG_INFINITY;
    for (idx, arm) in arms.iter().enumerate() {
        let jitter = (rng.next_u64() & 0xffff) as f64 / 65536.0 * 0.05;
        let score = arm.ucb(ln_n) + jitter;
        if score > best_score {
            best_score = score;
            best_idx = idx;
        }
    }
    best_idx
}

/// Draw a look-back offset for the warmup phase: a wide band around `base_lead_ns`.
fn warmup_lead_ns(base_lead_ns: u64, rng: &mut Rng) -> u64 {
    let lo = base_lead_ns / 4;
    let hi = base_lead_ns.saturating_add(base_lead_ns / 2).max(lo);
    rng.range_u64(lo, hi)
}

/// Draw a look-back offset around an arm's best known offset, narrowing once
/// the cell has produced a hit.
fn focused_lead_ns(arm: &Arm, base_lead_ns: u64, rng: &mut Rng) -> u64 {
    let spread = if arm.hits > 0 {
        (base_lead_ns / 4).max(1)
    } else {
        (base_lead_ns / 2).max(1)
    };
    rng.range_u64(
        arm.best_lead_ns.saturating_sub(spread),
        arm.best_lead_ns.saturating_add(spread),
    )
}

/// Draw a signed timing offset relative to `event.at` (negative = before
/// `event.at`, positive = into the active transition window after `event.at`).
fn draw_offset_ns(
    meta: &CellMeta,
    kind: Option<FaultKind>,
    best_offset_ns: Option<i64>,
    hits: usize,
    base_lead_ns: u64,
    rng: &mut Rng,
) -> i64 {
    // Message links (`sent:*`, `acted:*`) have exact routing semantics at `event.at`.
    if meta.exact && !meta.template.starts_with("break:") {
        return 0;
    }
    // Once a cell has a genuine hit, focus tightly around `best_offset_ns`.
    // Before any hit, only center on the best-novelty offset half the time so
    // an unremarkable first pull cannot lock out the rest of the timing window.
    if let Some(best) = best_offset_ns {
        if hits > 0 || rng.chance(1, 2) {
            let spread = if hits > 0 {
                (base_lead_ns / 4).max(1)
            } else {
                (base_lead_ns / 2).max(1)
            };
            let spread_i = spread.min(i64::MAX as u64) as i64;
            let span = spread.saturating_mul(2);
            let delta = rng.range_u64(0, span) as i64 - spread_i;
            let candidate = best.saturating_add(delta);
            return if meta.exact {
                candidate.max(0)
            } else {
                candidate
            };
        }
    }
    if meta.exact {
        // Guest breakpoint (`break:*`): strike right at or shortly into the handler.
        let hi = base_lead_ns / 3;
        return rng.range_u64(0, hi).min(i64::MAX as u64) as i64;
    }
    if kind.is_some_and(is_point_or_freeze_fault) {
        // Point/kill/freeze faults strike at or into the active transition
        // window `[-(base_lead / 2), +(base_lead * 4 / 3)]`, scaling cleanly
        // from nanosecond unit tests to 50ms real workloads.
        let before = base_lead_ns / 2;
        let after = base_lead_ns.saturating_mul(4) / 3;
        let span = before.saturating_add(after);
        let draw = rng.range_u64(0, span);
        return (draw as i64).saturating_sub(before as i64);
    }
    // Sustained environmental faults start before `event.at` so the fault wraps
    // the entire transition.
    let lead = warmup_lead_ns(base_lead_ns, rng).min(i64::MAX as u64) as i64;
    -lead
}

/// Credit one probe's outcome to `arm` and remember the failure signature.
///
/// Net novelty (excluding repeated baseline features) is log-scaled so
/// high-volume signals cannot saturate the bandit. Expected fail-stop on
/// injected EIO earns nothing, so budget stays on new bugs rather than on a
/// node that correctly dies when its disk does.
fn record_outcome(
    arm: &mut Arm,
    score: &NoveltyScore,
    failure: Option<&Failure>,
    seen_signatures: &mut BTreeSet<String>,
    lead_ns: u64,
) -> (f64, bool) {
    let net_score = (score.score - score.repeated).max(0.0);
    let novelty = (1.0 + net_score).ln() * 0.55;
    let (added, rewarded) = arm.credit_scaled(novelty, Finding::of(failure, seen_signatures), 1.0);
    if rewarded || (failure.is_none() && score.brand_new > 0 && arm.hits == 0) {
        arm.best_lead_ns = lead_ns;
    }
    (added, rewarded)
}

struct CellEntry<T> {
    item: T,
    meta: CellMeta,
    rarity_weight: f64,
    arm: Arm,
    role_attempts: [usize; 2],
}

/// What a look-back arm can aim at, scored by a factorized marginal UCB/PUCT
/// model that pools reward across event templates, event instances, fault
/// kinds, and target roles.
pub(crate) struct Cells<T> {
    cells: Vec<CellEntry<T>>,
    base_lead_ns: u64,
    /// How many probes take the cells in turn before the bandit chooses (used
    /// by the metadata-free [`Cells::new`] path).
    warmup: usize,
    allow_peer_role: bool,
    total_pulls: usize,
    by_template: BTreeMap<String, (usize, f64)>,
    by_event: BTreeMap<usize, (usize, f64)>,
    by_fault: BTreeMap<FaultKind, (usize, f64)>,
    by_role: BTreeMap<TargetRole, (usize, f64)>,
    best_offset_by_pair: BTreeMap<(String, FaultKind), i64>,
}

impl<T: Copy> Cells<T> {
    /// Shuffled, because in table order a budget smaller than the table would
    /// never reach the last faults or the second event, whatever the seed.
    pub fn new(mut items: Vec<T>, base_lead_ns: u64, probes: usize, rng: &mut Rng) -> Self {
        rng.shuffle(&mut items);
        let warmup = (probes / 3).max(1).min(items.len());
        let cells = items
            .into_iter()
            .enumerate()
            .map(|(idx, item)| CellEntry {
                item,
                meta: CellMeta {
                    event_id: idx,
                    template: "default".to_owned(),
                    fault: None,
                    exact: false,
                    has_machine: false,
                },
                rarity_weight: 1.0,
                arm: Arm::new(base_lead_ns),
                role_attempts: [0, 0],
            })
            .collect();
        Self {
            cells,
            base_lead_ns,
            warmup,
            allow_peer_role: false,
            total_pulls: 0,
            by_template: BTreeMap::new(),
            by_event: BTreeMap::new(),
            by_fault: BTreeMap::new(),
            by_role: BTreeMap::new(),
            best_offset_by_pair: BTreeMap::new(),
        }
    }

    /// Build a factorized cell table with event/fault metadata for marginal
    /// pooling, inverse-sqrt template rarity weighting, fault-physics offsets,
    /// and optional peer-replica role mixing.
    pub fn with_meta(
        mut items: Vec<(T, CellMeta)>,
        base_lead_ns: u64,
        allow_peer_role: bool,
        rng: &mut Rng,
    ) -> Self {
        rng.shuffle(&mut items);
        // Count distinct event instances per template so 50 `log:commit` events
        // cannot drown out 1 `log:snapshot` or `break:*` event.
        let mut events_by_template: BTreeMap<String, BTreeSet<usize>> = BTreeMap::new();
        for (_, meta) in &items {
            events_by_template
                .entry(meta.template.clone())
                .or_default()
                .insert(meta.event_id);
        }
        let cells = items
            .into_iter()
            .map(|(item, meta)| {
                let count = events_by_template
                    .get(&meta.template)
                    .map_or(1, BTreeSet::len)
                    .max(1) as f64;
                CellEntry {
                    item,
                    meta,
                    rarity_weight: 1.0 / count.sqrt(),
                    arm: Arm::new(base_lead_ns),
                    role_attempts: [0, 0],
                }
            })
            .collect();
        Self {
            cells,
            base_lead_ns,
            warmup: 0,
            allow_peer_role,
            total_pulls: 0,
            by_template: BTreeMap::new(),
            by_event: BTreeMap::new(),
            by_fault: BTreeMap::new(),
            by_role: BTreeMap::new(),
            best_offset_by_pair: BTreeMap::new(),
        }
    }

    pub fn get(&self, index: usize) -> Option<T> {
        self.cells.get(index).map(|entry| entry.item)
    }

    /// The cell for probe number `probe` and how far before its event to go
    /// back. `None` once no cell is left.
    pub fn choose(&self, probe: usize, rng: &mut Rng) -> Option<(usize, u64)> {
        if self.cells.is_empty() {
            return None;
        }
        if probe < self.warmup {
            return Some((
                probe % self.cells.len(),
                warmup_lead_ns(self.base_lead_ns, rng),
            ));
        }
        let arms: Vec<&Arm> = self.cells.iter().map(|entry| &entry.arm).collect();
        let index = pick_ucb(&arms, self.total_pulls.max(probe), rng);
        let lead_ns = focused_lead_ns(&self.cells[index].arm, self.base_lead_ns, rng);
        Some((index, lead_ns))
    }

    /// Score a `(cell, target_role)` candidate using the factorized marginal
    /// PUCT objective.
    fn score_factorized(&self, entry: &CellEntry<T>, role: TargetRole, ln_n: f64) -> f64 {
        let tmpl_stat = self.by_template.get(&entry.meta.template);
        let event_stat = self.by_event.get(&entry.meta.event_id);
        let fault_stat = entry.meta.fault.and_then(|kind| self.by_fault.get(&kind));
        let role_stat = self.by_role.get(&role);

        let q_tmpl = shrunk_mean(tmpl_stat, PRIOR_MEAN);
        let q_event = shrunk_mean(event_stat, PRIOR_MEAN);
        let q_fault = shrunk_mean(fault_stat, PRIOR_MEAN);
        let q_role = shrunk_mean(role_stat, PRIOR_MEAN);
        let q_cell = shrunk_mean(
            Some(&(entry.arm.attempts, entry.arm.reward_sum)),
            PRIOR_MEAN,
        );
        let q = 0.30 * q_tmpl + 0.15 * q_event + 0.35 * q_fault + 0.10 * q_role + 0.10 * q_cell;

        let n_tmpl = tmpl_stat.map_or(0, |s| s.0);
        let n_event = event_stat.map_or(0, |s| s.0);
        let n_fault = fault_stat.map_or(0, |s| s.0);
        let n_role = role_stat.map_or(0, |s| s.0);
        let n_cell = entry.role_attempts[role.index()];

        let prior = (0.40 + 0.60 * entry.rarity_weight) * if entry.meta.exact { 1.15 } else { 1.0 };
        let u_tmpl = 1.25 * prior * (ln_n / (1.0 + n_tmpl as f64)).sqrt();
        let u_event = 0.80 * prior * (ln_n / (1.0 + n_event as f64)).sqrt();
        let u_fault = 0.75 * (ln_n / (1.0 + n_fault as f64)).sqrt();
        let u_cell = 0.35 * (ln_n / (1.0 + n_cell as f64)).sqrt();
        let (u_role, role_bias) = if self.allow_peer_role
            && entry.meta.has_machine
            && entry.meta.fault.is_none_or(FaultKind::hits_target)
        {
            // Slight structural preference for `EventSelf` (~65/35 split at
            // equal empirical reward) while ensuring quiet peers are explored.
            let bias = match role {
                TargetRole::EventSelf => 0.12,
                TargetRole::PeerReplica => 0.0,
            };
            (0.45 * (ln_n / (1.0 + n_role as f64)).sqrt(), bias)
        } else {
            (0.0, 0.0)
        };
        q + u_tmpl + u_event + u_fault + u_cell + u_role + role_bias
    }

    /// Select the highest-scoring `(cell_index, signed_offset_ns, target_role)`
    /// via the factorized marginal PUCT bandit.
    pub fn choose_factorized(&self, rng: &mut Rng) -> Option<(usize, i64, TargetRole)> {
        if self.cells.is_empty() {
            return None;
        }
        let ln_n = ((self.total_pulls + 2) as f64).ln();
        let mut best_idx = 0usize;
        let mut best_role = TargetRole::EventSelf;
        let mut best_score = f64::NEG_INFINITY;

        for (idx, entry) in self.cells.iter().enumerate() {
            let can_peer = self.allow_peer_role
                && entry.meta.has_machine
                && entry.meta.fault.is_none_or(FaultKind::hits_target);
            let roles: &[TargetRole] = if can_peer {
                &[TargetRole::EventSelf, TargetRole::PeerReplica]
            } else {
                &[TargetRole::EventSelf]
            };
            for &role in roles {
                let jitter = (rng.next_u64() & 0xffff) as f64 / 65536.0 * 0.06;
                let score = self.score_factorized(entry, role, ln_n) + jitter;
                if score > best_score {
                    best_score = score;
                    best_idx = idx;
                    best_role = role;
                }
            }
        }

        let chosen = &self.cells[best_idx];
        let best_offset = chosen.arm.best_offset_ns.or_else(|| {
            chosen.meta.fault.and_then(|kind| {
                self.best_offset_by_pair
                    .get(&(chosen.meta.template.clone(), kind))
                    .copied()
            })
        });
        let offset_ns = draw_offset_ns(
            &chosen.meta,
            chosen.meta.fault,
            best_offset,
            chosen.arm.hits,
            self.base_lead_ns,
            rng,
        );
        Some((best_idx, offset_ns, best_role))
    }

    /// Drop a cell whose fault cannot be made where it aims.
    pub fn remove(&mut self, index: usize) {
        self.cells.remove(index);
    }

    pub fn credit(
        &mut self,
        index: usize,
        score: &NoveltyScore,
        failure: Option<&Failure>,
        seen_signatures: &mut BTreeSet<String>,
        lead_ns: u64,
    ) {
        let entry = &mut self.cells[index];
        let (reward, _) = record_outcome(&mut entry.arm, score, failure, seen_signatures, lead_ns);
        self.total_pulls += 1;
        entry.role_attempts[TargetRole::EventSelf.index()] += 1;
        let upd = |slot: &mut (usize, f64)| {
            slot.0 += 1;
            slot.1 += reward;
        };
        upd(self
            .by_template
            .entry(entry.meta.template.clone())
            .or_default());
        upd(self.by_event.entry(entry.meta.event_id).or_default());
        if let Some(kind) = entry.meta.fault {
            upd(self.by_fault.entry(kind).or_default());
        }
        upd(self.by_role.entry(TargetRole::EventSelf).or_default());
    }

    /// Credit a factorized pull with its signed timing offset and target role,
    /// pooling the observed reward into template, event, fault, and role
    /// marginals.
    pub fn credit_factorized(
        &mut self,
        index: usize,
        role: TargetRole,
        offset_ns: i64,
        score: &NoveltyScore,
        failure: Option<&Failure>,
        seen_signatures: &mut BTreeSet<String>,
    ) {
        let entry = &mut self.cells[index];
        let lead_equiv = if offset_ns < 0 {
            offset_ns.unsigned_abs()
        } else {
            0
        };
        let (reward, rewarded) =
            record_outcome(&mut entry.arm, score, failure, seen_signatures, lead_equiv);
        let net_novelty = (score.score - score.repeated).max(0.0);
        let new_best_novelty = failure.is_none()
            && score.brand_new > 0
            && entry.arm.hits == 0
            && net_novelty > entry.arm.best_novelty;
        if rewarded || new_best_novelty {
            if new_best_novelty {
                entry.arm.best_novelty = net_novelty;
            }
            entry.arm.best_offset_ns = Some(offset_ns);
            if let Some(kind) = entry.meta.fault {
                self.best_offset_by_pair
                    .insert((entry.meta.template.clone(), kind), offset_ns);
            }
        }
        self.total_pulls += 1;
        entry.role_attempts[role.index()] += 1;

        let upd = |slot: &mut (usize, f64)| {
            slot.0 += 1;
            slot.1 += reward;
        };
        upd(self
            .by_template
            .entry(entry.meta.template.clone())
            .or_default());
        upd(self.by_event.entry(entry.meta.event_id).or_default());
        if let Some(kind) = entry.meta.fault {
            upd(self.by_fault.entry(kind).or_default());
        }
        upd(self.by_role.entry(role).or_default());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn score(value: f64, brand_new: usize) -> NoveltyScore {
        NoveltyScore {
            score: value,
            brand_new,
            ..NoveltyScore::default()
        }
    }

    #[test]
    fn untried_arm_beats_cold_tried_arm_but_hot_arm_exploits_without_starvation() {
        let cold = Arm {
            hits: 0,
            reward_sum: 0.0,
            attempts: 2,
            best_lead_ns: 10,
            best_offset_ns: None,
            best_novelty: 0.0,
        };
        let fresh = Arm::new(10);
        let mut rng = Rng::new(4);
        assert_eq!(pick_ucb(&[&cold, &fresh], 2, &mut rng), 1);

        // Unlike `UNTRIED_SCORE = 1e6`, a genuinely hitting arm can be
        // exploited immediately even while untried cells remain.
        let hot = Arm {
            hits: 1,
            reward_sum: NEW_SIGNATURE_REWARD + 2.0,
            attempts: 1,
            best_lead_ns: 10,
            best_offset_ns: Some(-10),
            best_novelty: 0.0,
        };
        assert_eq!(pick_ucb(&[&hot, &fresh], 4, &mut rng), 0);
    }

    #[test]
    fn factorized_cells_exploit_winning_template_and_fault_when_budget_smaller_than_table() {
        let faults = [
            FaultKind::Crash,
            FaultKind::Pause,
            FaultKind::Partition,
            FaultKind::DiskLatency,
            FaultKind::ClockSkew,
        ];
        // 10 noisy `log:commit` events + 2 rare `log:compact` events = 60 cells,
        // far larger than our 20-probe budget.
        let mut items = Vec::new();
        for event_id in 0..12 {
            let template = if event_id < 10 {
                "log:commit"
            } else {
                "log:compact"
            };
            for &kind in &faults {
                items.push((
                    (event_id, kind),
                    CellMeta {
                        event_id,
                        template: template.to_owned(),
                        fault: Some(kind),
                        exact: false,
                        has_machine: true,
                    },
                ));
            }
        }
        let mut rng = Rng::new(7);
        let mut cells = Cells::with_meta(items, 50_000_000, true, &mut rng);
        let mut seen = BTreeSet::new();

        // First pick must prefer the rare `log:compact` template over the 10
        // frequent `log:commit` events.
        let (first_idx, _, _) = cells.choose_factorized(&mut rng).unwrap();
        let (first_ev, _) = cells.get(first_idx).unwrap();
        assert!(
            first_ev >= 10,
            "rarity weighting should visit rare log:compact first, got event {first_ev}"
        );

        let mut compact_or_crash_picks = 0usize;
        let mut peer_picks = 0usize;
        for _ in 0..20 {
            let (idx, offset, role) = cells.choose_factorized(&mut rng).unwrap();
            let (ev, kind) = cells.get(idx).unwrap();
            if role == TargetRole::PeerReplica {
                peer_picks += 1;
            }
            let is_hot = ev >= 10 && kind == FaultKind::Crash;
            if ev >= 10 || kind == FaultKind::Crash {
                compact_or_crash_picks += 1;
            }
            let nov = if is_hot {
                score(30.0, 12)
            } else {
                score(0.0, 0)
            };
            cells.credit_factorized(idx, role, offset, &nov, None, &mut seen);
        }
        assert!(
            compact_or_crash_picks >= 6,
            "factorized bandit should focus on hot template/fault within 20 probes (table=60), got {compact_or_crash_picks}"
        );
        assert!(
            peer_picks >= 2,
            "peer-replica role mixing must explore followers, got {peer_picks}"
        );
    }

    #[test]
    fn a_new_signature_outranks_a_repeat_and_narrows_the_lead_window() {
        let mut seen = BTreeSet::new();
        let mut first = Arm::new(1_000);
        let mut repeat = Arm::new(1_000);
        let failure = Failure {
            at: seedbox_machine::machine::Timestamp::from_nanos(1),
            kind: crate::FailureKind::OracleFailed { code: 1 },
            program: seedbox_branch::Program::default(),
            detail: "boom".into(),
            oracle_tail: vec!["RESULT fail HASHKV_MISMATCH".into()],
            service_alerts: Vec::new(),
            oracle_class: None,
            observed: crate::Observation::at(seedbox_machine::machine::Timestamp::from_nanos(1)),
        };
        record_outcome(&mut first, &score(0.0, 0), Some(&failure), &mut seen, 500);
        record_outcome(&mut repeat, &score(0.0, 0), Some(&failure), &mut seen, 700);
        assert!(first.reward_sum > repeat.reward_sum);
        assert_eq!(first.best_lead_ns, 500);
        assert_eq!(repeat.best_lead_ns, 700);

        let mut rng = Rng::new(9);
        let wide = focused_lead_ns(&Arm::new(1_000), 1_000, &mut rng);
        let narrow = focused_lead_ns(&first, 1_000, &mut rng);
        assert!((500..=1_500).contains(&wide));
        assert!((250..=750).contains(&narrow));
    }

    fn unhealthy(program: seedbox_branch::Program) -> Failure {
        Failure {
            at: seedbox_machine::machine::Timestamp::from_nanos(1),
            kind: crate::FailureKind::ServiceUnhealthy {
                machine: "n1".into(),
                reason: "fatal log: fsync error: input/output error".into(),
            },
            program,
            detail: "eio".into(),
            oracle_tail: Vec::new(),
            service_alerts: vec!["[1.0s n1] fsync error: input/output error".into()],
            oracle_class: None,
            observed: crate::Observation::at(seedbox_machine::machine::Timestamp::from_nanos(1)),
        }
    }

    fn injected_eio() -> seedbox_branch::Program {
        use seedbox_branch::{Input, Program};
        use seedbox_driver::{
            driver::{Action, InputKey, Target},
            pv::DeviceFault,
        };
        use seedbox_engine_protocol::control::{DiskEffect, DiskOp, DiskScope};

        Program::new(vec![Input::action(
            seedbox_machine::machine::Timestamp::from_nanos(1),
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
        .unwrap()
    }

    /// A node that fail-stops on the disk error the search injected is doing
    /// what it should, so the cell that produced it earns no hit: the budget
    /// belongs on cells that find something else.
    #[test]
    fn an_expected_fail_stop_on_injected_eio_earns_no_hit() {
        let failure = unhealthy(injected_eio());
        assert_eq!(
            triage_failure(&failure).class,
            FailureClass::ExpectedFailStopOnEio
        );

        let mut seen = BTreeSet::new();
        let mut arm = Arm::new(10);
        record_outcome(&mut arm, &score(0.0, 0), Some(&failure), &mut seen, 70);
        assert_eq!(arm.hits, 0);
        assert_eq!(arm.attempts, 1);
        assert!(
            arm.reward_sum < NEW_SIGNATURE_REWARD,
            "an expected fail-stop earns no signature reward: {}",
            arm.reward_sum
        );
        // The look-back offset that produced it is not worth remembering.
        assert_eq!(arm.best_lead_ns, 10);
    }

    /// The positive control: the same crash with no disk error injected is a
    /// real finding and does earn a hit.
    #[test]
    fn a_crash_with_no_injected_eio_earns_a_hit() {
        let mut seen = BTreeSet::new();
        let mut arm = Arm::new(10);
        let failure = unhealthy(seedbox_branch::Program::default());
        // A service-health finding with no injected disk error is a runtime
        // anomaly, not an expected fail-stop.
        assert_eq!(
            triage_failure(&failure).class,
            FailureClass::ResourceOrHealthAnomaly
        );
        record_outcome(&mut arm, &score(0.0, 0), Some(&failure), &mut seen, 70);
        assert_eq!(arm.hits, 1);
        assert_eq!(arm.best_lead_ns, 70);
    }

    #[test]
    fn the_fault_bandit_returns_to_new_code_and_not_to_an_expected_fail_stop() {
        let machines = [MachineId::at(1), MachineId::at(2)];
        let kinds = [FaultKind::Crash, FaultKind::Pause, FaultKind::Partition];
        let mut bandit = FaultBandit::default();
        let mut rng = Rng::new(5);
        let stopped = unhealthy(injected_eio());
        let mut picks = BTreeMap::new();
        for _ in 0..60 {
            let fault = bandit.rank(&machines, &kinds, &mut rng)[0];
            *picks.entry(fault).or_insert(0) += 1;
            // Crashing one machine only ever fail-stops it; pausing the other
            // keeps reaching new code.
            let (new, failure) = match fault {
                (machine, FaultKind::Crash) if machine == machines[0] => (0, Some(&stopped)),
                (machine, FaultKind::Pause) if machine == machines[1] => (40, None),
                _ => (0, None),
            };
            bandit.credit(&[fault], new, failure);
        }
        let best = picks[&(machines[1], FaultKind::Pause)];
        assert!(best > 30, "{picks:?}");
        let expected = picks.get(&(machines[0], FaultKind::Crash));
        assert!(expected.is_none_or(|&n| n <= 5), "{picks:?}");
    }

    #[test]
    fn repeating_one_failure_stops_paying() {
        let mut bandit = FaultBandit::default();
        let fault = (MachineId::at(1), FaultKind::Crash);
        let failure = unhealthy(seedbox_branch::Program::default());
        for _ in 0..50 {
            bandit.credit(&[fault], 0, Some(&failure));
        }
        let arm = &bandit.kinds[&FaultKind::Crash];
        assert_eq!(arm.hits, MAX_REWARDED_HITS);
        assert_eq!(
            arm.reward_sum,
            NEW_SIGNATURE_REWARD + REPEAT_SIGNATURE_REWARD
        );
    }

    #[test]
    fn fault_bandit_divides_credit_across_co_injected_faults() {
        let mut single = FaultBandit::default();
        let mut paired = FaultBandit::default();
        let f1 = (MachineId::at(1), FaultKind::Crash);
        let f2 = (MachineId::at(2), FaultKind::Pause);
        let s = score(10.0, 4);
        single.credit_novelty(&[f1], &s, 5, None);
        paired.credit_novelty(&[f1, f2], &s, 5, None);
        let r_single = single.kinds[&FaultKind::Crash].reward_sum;
        let r_paired_sum =
            paired.kinds[&FaultKind::Crash].reward_sum + paired.kinds[&FaultKind::Pause].reward_sum;
        assert!((r_single - r_paired_sum).abs() < 1e-9);
    }

    #[test]
    fn point_fault_offsets_reach_into_active_phase_while_sustained_start_before() {
        let meta = CellMeta {
            event_id: 0,
            template: "log:compact".into(),
            fault: Some(FaultKind::Crash),
            exact: false,
            has_machine: true,
        };
        let mut rng = Rng::new(11);
        let mut saw_positive = false;
        for _ in 0..32 {
            let off = draw_offset_ns(&meta, Some(FaultKind::Crash), None, 0, 50_000_000, &mut rng);
            if off > 0 {
                saw_positive = true;
            }
            assert!(off <= 70_000_000, "unexpectedly far positive offset: {off}");
        }
        assert!(
            saw_positive,
            "point faults must sample positive in-phase offsets"
        );

        for _ in 0..32 {
            let off = draw_offset_ns(
                &meta,
                Some(FaultKind::Partition),
                None,
                0,
                50_000_000,
                &mut rng,
            );
            assert!(
                off < 0,
                "sustained faults must start before event.at, got {off}"
            );
        }

        let bp = CellMeta {
            event_id: 1,
            template: "break:apply_fence".into(),
            fault: Some(FaultKind::Pause),
            exact: true,
            has_machine: true,
        };
        for _ in 0..16 {
            let off = draw_offset_ns(&bp, Some(FaultKind::Pause), None, 0, 50_000_000, &mut rng);
            assert!(
                (0..=17_000_000).contains(&off),
                "breakpoint offset should stay in [0, lead/3], got {off}"
            );
        }
    }
}
