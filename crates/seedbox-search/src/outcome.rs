//! What a search did and found, in the same terms for every arm.
use crate::{
    coverage::CoverageTracker,
    faults::FaultKind,
    first_hit::FirstHit,
    links::{LinkBook, Linked},
    shrink::ShrinkReport,
    signals::InterestingEvent,
    triage_failure, Failure, FailureClass,
};
use seedbox_driver::driver::MachineId;
use seedbox_machine::machine::Timestamp;
use serde::Serialize;
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::File,
    io::Write,
    path::Path,
    time::Duration,
};

/// One attempt: where it started, what it injected and how it came out.
#[derive(Clone, Debug)]
pub struct ProbeRecord {
    /// Its number, from 1. Zero is the run without a fault.
    pub step: usize,
    /// The attempt whose state it started from.
    pub parent: usize,
    /// How many attempts led to its state, itself included.
    pub depth: usize,
    /// What it was aimed at.
    pub event: InterestingEvent,
    pub rewind_to: Timestamp,
    /// The faults it added to its parent's, without any still to come when it
    /// ended, and what each was aimed at.
    pub faults: Vec<(MachineId, FaultKind)>,
    pub fault_label: String,
    pub verdict: Verdict,
}

/// How an attempt came out.
#[derive(Clone, Debug)]
pub struct Verdict {
    /// Where the run was judged.
    pub until: Timestamp,
    pub decided: bool,
    /// The signature of the failure it ended in.
    pub failure: Option<String>,
    pub score: f64,
    /// Features no earlier attempt had, of the kinds that guide the search.
    pub brand_new: usize,
    /// The same by signal, whether or not it guides the search.
    pub log_new: usize,
    pub wire_new: usize,
    pub linked: Linked,
    pub code_new: usize,
    /// Whether later attempts may start from its state.
    pub kept: bool,
    /// Host time to the verdict, without any shrinking after it.
    pub elapsed: Duration,
}

impl ProbeRecord {
    pub fn failed(&self) -> bool {
        self.verdict.failure.is_some()
    }
}

/// How often a search made one kind of fault, and how often that failed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, serde::Deserialize)]
pub struct FaultTally {
    pub tried: usize,
    pub failed: usize,
}

/// What every arm reports.
#[derive(Debug)]
pub struct Outcome {
    pub ready_at: Timestamp,
    /// Every attempt in the order it ran. The run without a fault is the first
    /// of them, except in `explore`, which counts it only if it failed.
    pub probes: Vec<ProbeRecord>,
    pub unique_features: usize,
    /// Every distinct link between services.
    pub links: LinkBook,
    pub coverage: CoverageTracker,
    pub failures: Vec<Failure>,
    pub shrunk: Vec<ShrinkReport>,
    pub first_hit: Option<FirstHit>,
}

impl Outcome {
    /// Attempts that reached a verdict.
    pub fn decided(&self) -> usize {
        self.count(|probe| probe.verdict.decided)
    }

    pub fn failed(&self) -> usize {
        self.count(ProbeRecord::failed)
    }

    /// Attempts with a fault that showed anything no earlier one had.
    pub fn found_new(&self) -> usize {
        self.count(|probe| probe.step > 0 && probe.verdict.brand_new > 0)
    }

    fn count(&self, counts: impl Fn(&ProbeRecord) -> bool) -> usize {
        self.probes.iter().filter(|probe| counts(probe)).count()
    }

    /// The failure to save.
    pub fn best_failure(&self) -> Option<&Failure> {
        select_best_failure(&self.failures, &self.shrunk)
    }

    /// An attempt counts once for each kind of fault it added.
    pub fn faults(&self) -> BTreeMap<FaultKind, FaultTally> {
        let mut tallies = BTreeMap::<_, FaultTally>::new();
        for probe in &self.probes {
            let mut kinds: Vec<_> = probe.faults.iter().map(|&(_, kind)| kind).collect();
            kinds.sort();
            kinds.dedup();
            for kind in kinds {
                let tally = tallies.entry(kind).or_default();
                tally.tried += 1;
                tally.failed += usize::from(probe.failed());
            }
        }
        tallies
    }

    /// Write one JSON line per attempt. `services` are the world's machines
    /// after the oracle, in order.
    pub fn write_probes(&self, path: &Path, services: &[String]) -> Result<(), String> {
        let name = |machine: MachineId| match machine.index().checked_sub(1) {
            None => "oracle",
            Some(index) => services.get(index).map_or("?", String::as_str),
        };
        let mut lines = Vec::new();
        for probe in &self.probes {
            let verdict = &probe.verdict;
            let line = ProbeLine {
                step: probe.step,
                parent: probe.parent,
                depth: probe.depth,
                aim: &probe.event.reason,
                aim_at_ns: probe.event.at.as_nanos(),
                from_ns: probe.rewind_to.as_nanos(),
                until_ns: verdict.until.as_nanos(),
                faults: (probe.faults.iter())
                    .map(|&(machine, kind)| FaultLine {
                        service: kind.hits_target().then(|| name(machine)),
                        kind,
                    })
                    .collect(),
                detail: &probe.fault_label,
                decided: verdict.decided,
                failure: verdict.failure.as_deref(),
                score: verdict.score,
                brand_new: verdict.brand_new,
                log_new: verdict.log_new,
                wire_new: verdict.wire_new,
                link_new: verdict.linked.new,
                link_new_members: verdict.linked.new_members,
                links: &verdict.linked.all,
                code_new: verdict.code_new,
                kept: verdict.kept,
                wall_ms: verdict.elapsed.as_secs_f64() * 1e3,
            };
            serde_json::to_writer(&mut lines, &line).map_err(|e| format!("probe log: {e}"))?;
            lines.push(b'\n');
        }
        write(path, &lines)
    }

    /// Write one JSON line per distinct link, for the numbers the attempts name.
    pub fn write_links(&self, path: &Path) -> Result<(), String> {
        let mut lines = Vec::new();
        for (id, (link, first)) in self.links.listed().into_iter().enumerate() {
            serde_json::to_writer(&mut lines, &LinkLine { id, link, first })
                .map_err(|e| format!("link log: {e}"))?;
            lines.push(b'\n');
        }
        write(path, &lines)
    }
}

fn write(path: &Path, bytes: &[u8]) -> Result<(), String> {
    File::create(path)
        .and_then(|mut file| file.write_all(bytes))
        .map_err(|e| format!("write {}: {e}", path.display()))
}

#[derive(Serialize)]
struct LinkLine<'a> {
    id: usize,
    /// Between kinds of service.
    link: &'a str,
    /// Between the machines it was first seen between.
    first: &'a str,
}

#[derive(Serialize)]
struct FaultLine<'a> {
    /// None for a fault that is not made to one service: see `detail`.
    service: Option<&'a str>,
    kind: FaultKind,
}

#[derive(Serialize)]
struct ProbeLine<'a> {
    step: usize,
    parent: usize,
    depth: usize,
    aim: &'a str,
    aim_at_ns: u64,
    from_ns: u64,
    until_ns: u64,
    faults: Vec<FaultLine<'a>>,
    detail: &'a str,
    decided: bool,
    failure: Option<&'a str>,
    score: f64,
    brand_new: usize,
    log_new: usize,
    wire_new: usize,
    link_new: usize,
    link_new_members: usize,
    links: &'a BTreeSet<usize>,
    code_new: usize,
    kept: bool,
    wall_ms: f64,
}

/// Pick the arm's highest-priority failure for `--reproducer` and
/// `--verify-cold`, preferring minimized non-EIO findings over expected
/// fail-stops on injected disk EIO.
fn select_best_failure<'a>(
    failures: &'a [Failure],
    shrunk: &'a [ShrinkReport],
) -> Option<&'a Failure> {
    shrunk
        .iter()
        .map(|s| &s.failure)
        .filter(|f| triage_failure(f).class != FailureClass::ExpectedFailStopOnEio)
        .min_by_key(|f| triage_failure(f).class)
        .or_else(|| {
            failures
                .iter()
                .filter(|f| triage_failure(f).class != FailureClass::ExpectedFailStopOnEio)
                .min_by_key(|f| triage_failure(f).class)
        })
        .or_else(|| shrunk.first().map(|s| &s.failure))
        .or_else(|| failures.first())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn select_best_failure_prefers_genuine_bugs_over_expected_eio() {
        use crate::{FailureKind, Observation};
        use seedbox_branch::{Input, Program};
        use seedbox_driver::{
            driver::{Action, InputKey, Target},
            pv::DeviceFault,
        };
        use seedbox_engine_protocol::control::{DiskEffect, DiskOp, DiskScope};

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
        let eio = Failure {
            at: Timestamp::from_nanos(20),
            kind: FailureKind::ServiceUnhealthy {
                machine: "n1".into(),
                reason: "fatal log: Input/output error".into(),
            },
            program: eio_program,
            detail: "eio fail-stop".into(),
            oracle_tail: Vec::new(),
            service_alerts: vec!["[0.020s m1] fatal: Input/output error".into()],
            oracle_class: None,
            observed: Observation::at(Timestamp::from_nanos(20)),
        };
        assert_eq!(
            triage_failure(&eio).class,
            FailureClass::ExpectedFailStopOnEio
        );

        let data_loss = Failure {
            at: Timestamp::from_nanos(30),
            kind: FailureKind::OracleFailed { code: 1 },
            program: Program::default(),
            detail: "lost write".into(),
            oracle_tail: vec!["RESULT fail LOST_WRITE key=k1".into()],
            service_alerts: Vec::new(),
            oracle_class: Some("LOST_WRITE".into()),
            observed: Observation::at(Timestamp::from_nanos(30)),
        };
        assert_eq!(
            triage_failure(&data_loss).class,
            FailureClass::ConsistencyOrDataLoss
        );

        // An earlier expected EIO fail-stop must not steal selection from a
        // later ConsistencyOrDataLoss finding.
        let both = [eio.clone(), data_loss.clone()];
        let picked = select_best_failure(&both, &[]).unwrap();
        assert_eq!(picked.detail, "lost write");

        // Minimized genuine failures beat raw failures, and rank by class.
        let shrunk = [ShrinkReport {
            original_inputs: 4,
            minimized_inputs: 2,
            evaluations: 5,
            failure: Failure {
                detail: "shrunk lost write".into(),
                ..data_loss
            },
            elapsed: Duration::ZERO,
            source_index: Some(1),
        }];
        let picked = select_best_failure(&both, &shrunk).unwrap();
        assert_eq!(picked.detail, "shrunk lost write");

        // When only expected EIO fail-stops were seen, still fall back to one.
        let eio_only = [eio];
        let picked = select_best_failure(&eio_only, &[]).unwrap();
        assert_eq!(picked.detail, "eio fail-stop");
        assert!(select_best_failure(&[], &[]).is_none());
    }
}
