//! What a search did and found, in the same terms for every arm.
use crate::{
    coverage::CoverageTracker,
    faults::FaultKind,
    first_hit::FirstHit,
    links::{LinkBook, Linked},
    shrink::ShrinkReport,
    signals::InterestingEvent,
    Failure,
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
    /// The faults it added to its parent's.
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

    /// The failure to save: the first one, minimized if any was.
    pub fn best_failure(&self) -> Option<&Failure> {
        (self.shrunk.first().map(|report| &report.failure)).or(self.failures.first())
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
                        service: name(machine),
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
    service: &'a str,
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
