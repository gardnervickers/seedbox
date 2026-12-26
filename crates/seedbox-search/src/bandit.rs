//! UCB1 bookkeeping for the look-back bandits in [`scout`](crate::scout) and
//! [`chain`](crate::chain), and for the fault bandit in [`explore`](crate::explore).
//!
//! The look-back bandits score `(event, fault kind)` cells the same way, so the selection
//! rule, the look-back spread and the reward shaping live here once. Every
//! draw comes from the caller's seeded [`Rng`], so arm choice stays a pure
//! function of `(seed, outcomes)`.
use crate::{faults::FaultKind, signals::NoveltyScore, triage_failure, Failure, FailureClass, Rng};
use seedbox_driver::driver::MachineId;
use std::collections::{BTreeMap, BTreeSet};

/// Exploration constant of the UCB1 confidence term.
const EXPLORATION: f64 = 1.4;
/// Score given to an untried arm so every cell is sampled once first.
const UNTRIED_SCORE: f64 = 1e6;
/// Reward for a probe that produced a failure signature nobody has seen.
const NEW_SIGNATURE_REWARD: f64 = 5.0;
/// Reward for a probe that repeated a signature this cell already found.
const REPEAT_SIGNATURE_REWARD: f64 = 1.5;
/// Hits per cell beyond which repeats stop earning reward.
const MAX_REWARDED_HITS: usize = 2;

/// One bandit arm: a `(event, fault kind)` cell's accumulated outcomes.
#[derive(Clone, Debug)]
pub(crate) struct Arm {
    /// Rewarded failures found through this cell.
    pub hits: usize,
    pub reward_sum: f64,
    pub attempts: usize,
    /// Look-back offset that last paid off, used to centre the next draw.
    pub best_lead_ns: u64,
}

impl Arm {
    pub(crate) fn new(base_lead_ns: u64) -> Self {
        Self {
            hits: 0,
            reward_sum: 0.0,
            attempts: 0,
            best_lead_ns: base_lead_ns,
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
    /// Add one attempt worth `novelty` that ended in `finding`. Returns whether
    /// the finding earned a reward.
    fn credit(&mut self, novelty: f64, finding: Finding) -> bool {
        self.attempts += 1;
        self.reward_sum += novelty;
        let reward = match finding {
            Finding::New => NEW_SIGNATURE_REWARD,
            Finding::Repeat if self.hits < MAX_REWARDED_HITS => REPEAT_SIGNATURE_REWARD,
            _ => return false,
        };
        self.reward_sum += reward;
        self.hits += 1;
        true
    }

    fn ucb1(&self, ln_pulls: f64) -> f64 {
        if self.attempts == 0 {
            return UNTRIED_SCORE;
        }
        let attempts = self.attempts as f64;
        self.reward_sum / attempts + EXPLORATION * (ln_pulls / attempts).sqrt()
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
        let ln_pulls = (self.pulls.max(1) as f64 + 1.0).ln();
        let score = |arm: Option<&Arm>| arm.map_or(UNTRIED_SCORE, |arm| arm.ucb1(ln_pulls));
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

    /// Credit one step to each fault it injected.
    pub(crate) fn credit(
        &mut self,
        faults: &[(MachineId, FaultKind)],
        new_blocks: usize,
        failure: Option<&Failure>,
    ) {
        let novelty = (1.0 + new_blocks as f64).ln();
        let finding = Finding::of(failure, &mut self.seen_signatures);
        for &(target, kind) in faults {
            self.pulls += 1;
            let target = self.targets.entry(target).or_insert_with(|| Arm::new(0));
            target.credit(novelty, finding);
            let kind = self.kinds.entry(kind).or_insert_with(|| Arm::new(0));
            kind.credit(novelty, finding);
        }
    }
}

/// Pick the next arm by UCB1, breaking ties with a small seeded jitter.
fn pick_ucb1(arms: &[&Arm], total_pulls: usize, rng: &mut Rng) -> usize {
    let ln_n = ((total_pulls.max(1) as f64) + 1.0).ln();
    let mut best_idx = 0usize;
    let mut best_score = f64::NEG_INFINITY;
    for (idx, arm) in arms.iter().enumerate() {
        let jitter = (rng.next_u64() & 0xffff) as f64 / 65536.0 * 0.05;
        let score = arm.ucb1(ln_n) + jitter;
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

/// Credit one probe's outcome to `arm` and remember the failure signature.
///
/// Novelty is log-scaled so high-volume signals cannot saturate the bandit.
/// Expected fail-stop on injected EIO earns nothing, so budget stays on new
/// bugs rather than on a node that correctly dies when its disk does.
fn record_outcome(
    arm: &mut Arm,
    score: &NoveltyScore,
    failure: Option<&Failure>,
    seen_signatures: &mut BTreeSet<String>,
    lead_ns: u64,
) {
    let novelty = (1.0 + score.score).ln() * 0.4;
    let rewarded = arm.credit(novelty, Finding::of(failure, seen_signatures));
    if rewarded || failure.is_none() && score.brand_new > 0 && arm.hits == 0 {
        arm.best_lead_ns = lead_ns;
    }
}

/// What a look-back arm can aim at, each with its own bandit arm: an event and
/// the fault to inject before it.
pub(crate) struct Cells<T> {
    cells: Vec<(T, Arm)>,
    base_lead_ns: u64,
    /// How many probes take the cells in turn before the bandit chooses.
    warmup: usize,
}

impl<T: Copy> Cells<T> {
    /// Shuffled, because in table order a budget smaller than the table would
    /// never reach the last faults or the second event, whatever the seed.
    pub fn new(mut items: Vec<T>, base_lead_ns: u64, probes: usize, rng: &mut Rng) -> Self {
        rng.shuffle(&mut items);
        Self {
            warmup: (probes / 3).max(1).min(items.len()),
            cells: items
                .into_iter()
                .map(|item| (item, Arm::new(base_lead_ns)))
                .collect(),
            base_lead_ns,
        }
    }

    pub fn get(&self, index: usize) -> Option<T> {
        self.cells.get(index).map(|&(item, _)| item)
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
        let arms: Vec<&Arm> = self.cells.iter().map(|(_, arm)| arm).collect();
        let index = pick_ucb1(&arms, probe, rng);
        let lead_ns = focused_lead_ns(&self.cells[index].1, self.base_lead_ns, rng);
        Some((index, lead_ns))
    }

    /// Drop a cell whose fault cannot be made where it aims. Left in, it would
    /// stay untried for ever, and the bandit takes untried cells first: it would
    /// pick nothing else.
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
        record_outcome(
            &mut self.cells[index].1,
            score,
            failure,
            seen_signatures,
            lead_ns,
        );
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
    fn untried_arms_are_sampled_before_any_tried_arm() {
        let tried = Arm {
            hits: 3,
            reward_sum: 90.0,
            attempts: 3,
            best_lead_ns: 10,
        };
        let fresh = Arm::new(10);
        let mut rng = Rng::new(4);
        assert_eq!(pick_ucb1(&[&tried, &fresh], 3, &mut rng), 1);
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
}
