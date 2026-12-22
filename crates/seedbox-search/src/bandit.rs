//! Shared UCB1 bookkeeping for the look-back bandits in [`scout`](crate::scout)
//! and [`chain`](crate::chain).
//!
//! Both arms score `(event, fault kind)` cells the same way, so the selection
//! rule, the look-back spread and the reward shaping live here once. Every
//! draw comes from the caller's seeded [`Rng`], so arm choice stays a pure
//! function of `(seed, outcomes)`.
use crate::{signals::NoveltyScore, triage_failure, Failure, FailureClass, Rng};
use std::collections::BTreeSet;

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

/// Pick the next arm by UCB1, breaking ties with a small seeded jitter.
pub(crate) fn pick_ucb1(arms: &[&Arm], total_pulls: usize, rng: &mut Rng) -> usize {
    let ln_n = ((total_pulls.max(1) as f64) + 1.0).ln();
    let mut best_idx = 0usize;
    let mut best_score = f64::NEG_INFINITY;
    for (idx, arm) in arms.iter().enumerate() {
        let jitter = (rng.next_u64() & 0xffff) as f64 / 65536.0 * 0.05;
        let score = if arm.attempts == 0 {
            UNTRIED_SCORE + jitter
        } else {
            let mean = arm.reward_sum / (arm.attempts as f64);
            mean + EXPLORATION * (ln_n / (arm.attempts as f64)).sqrt() + jitter
        };
        if score > best_score {
            best_score = score;
            best_idx = idx;
        }
    }
    best_idx
}

/// Draw a look-back offset for the warmup phase: a wide band around `base_lead_ns`.
pub(crate) fn warmup_lead_ns(base_lead_ns: u64, rng: &mut Rng) -> u64 {
    let lo = base_lead_ns / 4;
    let hi = base_lead_ns.saturating_add(base_lead_ns / 2).max(lo);
    rng.range_u64(lo, hi)
}

/// Draw a look-back offset around an arm's best known offset, narrowing once
/// the cell has produced a hit.
pub(crate) fn focused_lead_ns(arm: &Arm, base_lead_ns: u64, rng: &mut Rng) -> u64 {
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
pub(crate) fn record_outcome(
    arm: &mut Arm,
    score: &NoveltyScore,
    failure: Option<&Failure>,
    seen_signatures: &mut BTreeSet<String>,
    lead_ns: u64,
) {
    arm.attempts += 1;
    let mut reward = (1.0 + score.score).ln() * 0.4;
    if let Some(f) = failure {
        let triage = triage_failure(f);
        let is_new_signature = seen_signatures.insert(triage.signature);
        if triage.class != FailureClass::ExpectedFailStopOnEio {
            if is_new_signature {
                reward += NEW_SIGNATURE_REWARD;
                arm.hits += 1;
                arm.best_lead_ns = lead_ns;
            } else if arm.hits < MAX_REWARDED_HITS {
                reward += REPEAT_SIGNATURE_REWARD;
                arm.hits += 1;
                arm.best_lead_ns = lead_ns;
            }
        }
    } else if score.brand_new > 0 && arm.hits == 0 {
        arm.best_lead_ns = lead_ns;
    }
    arm.reward_sum += reward;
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

    /// A node that fail-stops on the disk error the search injected is doing
    /// what it should, so the cell that produced it earns no hit: the budget
    /// belongs on cells that find something else.
    #[test]
    fn an_expected_fail_stop_on_injected_eio_earns_no_hit() {
        use seedbox_branch::{Input, Program};
        use seedbox_driver::{
            driver::{Action, InputKey, Target},
            pv::DeviceFault,
        };
        use seedbox_engine_protocol::control::{DiskEffect, DiskOp, DiskScope};

        let injected = Program::new(vec![Input::action(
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
        .unwrap();
        let failure = unhealthy(injected);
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
}
