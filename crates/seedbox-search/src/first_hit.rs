//! When a search first found something, for comparing how fast arms find it.
use crate::{triage_failure, Failure, FailureClass};
use std::{
    collections::BTreeSet,
    time::{Duration, Instant},
};

/// The first failure that counts as a hit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FirstHit {
    /// Which attempt it was. Zero is the run before any fault.
    pub step: usize,
    /// Host time from the start of the arm to the verdict, before any shrinking.
    pub wall: Duration,
}

/// Watches an arm's failures for its first hit.
///
/// A service that stops on an injected I/O error — or a known signature
/// explicitly listed in `ignored_signatures` — does not count as a hit and
/// does not end a search that stops on the first failure.
pub(crate) struct FirstHitClock {
    started: Instant,
    first: Option<FirstHit>,
    ignored_signatures: BTreeSet<String>,
}

impl FirstHitClock {
    pub fn new(started: Instant) -> Self {
        Self::with_ignored_signatures(started, BTreeSet::new())
    }

    pub fn with_ignored_signatures(started: Instant, ignored_signatures: BTreeSet<String>) -> Self {
        Self {
            started,
            first: None,
            ignored_signatures,
        }
    }

    pub fn record(&mut self, step: usize, failure: &Failure) {
        if self.first.is_some() {
            return;
        }
        let triage = triage_failure(failure);
        if triage.class != FailureClass::ExpectedFailStopOnEio
            && !self.ignored_signatures.contains(&triage.signature)
        {
            self.first = Some(FirstHit {
                step,
                wall: self.started.elapsed(),
            });
        }
    }

    pub fn first(&self) -> Option<FirstHit> {
        self.first
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_hit_ignores_expected_eio_and_keeps_first_genuine_hit() {
        use crate::{FailureKind, Observation};
        use seedbox_branch::{Input, Program};
        use seedbox_driver::{
            driver::{Action, InputKey, Target},
            pv::DeviceFault,
        };
        use seedbox_engine_protocol::control::{DiskEffect, DiskOp, DiskScope};
        use seedbox_machine::machine::Timestamp;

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

        let mut hits = FirstHitClock::new(Instant::now());
        hits.record(1, &eio_failure);
        assert_eq!(hits.first(), None);

        hits.record(2, &genuine);
        let first = hits.first().expect("a violated property is a hit");
        assert_eq!(first.step, 2);

        // Later hits must not replace the first one.
        hits.record(5, &genuine);
        assert_eq!(hits.first(), Some(first));
    }
}
