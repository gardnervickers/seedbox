//! Which application code a world ran, and what a search makes of it: a
//! novelty signal, moments to aim at, and a report for a person to read.
use crate::signals::InterestingEvent;
use seedbox_driver::driver::{MachineCoverage, MachineId};
use seedbox_driver_execution::driver_world::branch::Session;
use seedbox_machine::machine::{CoverageModule, Timestamp};
use serde::Serialize;
use std::{
    collections::{BTreeMap, BTreeSet},
    io::Write,
    path::Path,
};

/// Which signals make a branch count as new.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Guidance {
    /// Log lines, metrics, wire edges and the world's footprint.
    #[default]
    LogAndWire,
    /// Application code alone.
    PcOnly,
    /// Log lines, metrics and application code.
    LogAndPc,
    All,
}

impl Guidance {
    pub fn parse(s: &str) -> Result<Self, String> {
        match s {
            "log+wire" => Ok(Self::LogAndWire),
            "pc" => Ok(Self::PcOnly),
            "log+pc" => Ok(Self::LogAndPc),
            "all" => Ok(Self::All),
            other => Err(format!(
                "unknown guidance `{other}` (expected log+wire, pc, log+pc, or all)"
            )),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::LogAndWire => "log+wire",
            Self::PcOnly => "pc",
            Self::LogAndPc => "log+pc",
            Self::All => "all",
        }
    }

    pub fn uses_logs(self) -> bool {
        self != Self::PcOnly
    }

    pub fn uses_wire(self) -> bool {
        matches!(self, Self::LogAndWire | Self::All)
    }

    pub fn uses_pc(self) -> bool {
        self != Self::LogAndWire
    }
}

/// What a search does with the application code its machines run. By default
/// nothing, and then nothing is recorded either.
#[derive(Clone, Debug, Default)]
pub struct CoverageConfig {
    pub guidance: Guidance,
    /// The services whose code guides the search; empty for all of them. A
    /// dump covers every machine regardless.
    pub machines: Vec<String>,
    /// How many new blocks one machine compiles in one checkpoint interval for
    /// that to be a moment worth aiming at; zero for never.
    pub burst_threshold: usize,
    /// Whether `explore` chooses faults by the new code they led to.
    pub bandit: bool,
    /// Whether to keep what [`CoverageTracker::write_json`] writes.
    pub dump: bool,
}

impl CoverageConfig {
    /// Whether anything here needs the machines to record coverage.
    pub fn records(&self) -> bool {
        self.guidance.uses_pc() || self.burst_threshold > 0 || self.bandit || self.dump
    }

    /// Refuse, before anything is prepared, a request that would silently do
    /// nothing.
    pub fn check(&self) -> Result<(), String> {
        if !self.machines.is_empty() && !self.records() {
            return Err(
                "--cov-machines chooses whose code coverage counts, and nothing here \
                        uses coverage"
                    .to_owned(),
            );
        }
        if self.records() && !cfg!(target_arch = "aarch64") {
            return Err(
                "code coverage needs an ARM64 host: the AMD64 translator does not \
                        report it"
                    .to_owned(),
            );
        }
        Ok(())
    }

    /// Have `session`'s machines record what this needs.
    pub(crate) fn enable(&self, session: &mut Session) -> Result<(), String> {
        self.check_machines(&session.service_names())?;
        if self.records() {
            session
                .record_coverage()
                .map_err(|e| format!("record coverage: {e}"))?;
        }
        Ok(())
    }

    fn check_machines(&self, services: &[String]) -> Result<(), String> {
        match self.machines.iter().find(|name| !services.contains(name)) {
            Some(name) => Err(format!(
                "--cov-machines names `{name}`, which is not a service of this project; its \
                 services are {}",
                services.join(", ")
            )),
            None => Ok(()),
        }
    }
}

/// A block of application code: its module's hash and its offset in the file.
pub type Pc = (u64, u64);

/// What one batch added.
#[derive(Clone, Debug, Default)]
pub struct PcDelta {
    /// Guided blocks no earlier batch had.
    pub new: usize,
    /// Blocks of any machine and module no earlier batch had.
    pub all_new: usize,
    /// Every guided block in this batch.
    pub pcs: Vec<Pc>,
}

/// One step of `explore`, with what each signal found new in it whether or not
/// it was the one guiding the search.
#[derive(Clone, Debug, Default, Serialize)]
pub struct CoverageStep {
    pub step: usize,
    pub parent_idx: usize,
    pub depth: usize,
    pub sim_ms: u64,
    pub log_new: usize,
    pub wire_new: usize,
    pub pc_service_exec_new: usize,
    pub pc_all_new: usize,
    pub pc_service_exec_batch: usize,
    pub score: f64,
    pub brand_new: usize,
    pub kept: bool,
    pub failed: bool,
}

/// Blocks by module hash, as hex, each `[file_offset, instructions]`.
type Blocks = BTreeMap<String, Vec<[u64; 2]>>;

#[derive(Serialize)]
struct CoverageDump<'a> {
    guidance: &'static str,
    cov_machines: &'a [String],
    boot_service_exec_blocks: usize,
    boot_all_blocks: usize,
    total_service_exec_blocks: usize,
    total_all_blocks: usize,
    modules: Vec<&'a CoverageModule>,
    machines: BTreeMap<&'a str, Blocks>,
    /// Every service's blocks together.
    service_union: Blocks,
    steps: &'a [CoverageStep],
}

type Counts = BTreeMap<Pc, u16>;

/// The application code a search has seen.
#[derive(Clone, Debug, Default)]
pub struct CoverageTracker {
    config: CoverageConfig,
    /// Guided blocks: those of the file a service's process was started from,
    /// on a machine the search is told to follow.
    seen: BTreeSet<Pc>,
    /// Guided blocks that only judges' windows have run.
    judged: BTreeSet<Pc>,
    seen_all: BTreeSet<Pc>,
    /// What only a dump reads.
    modules: BTreeMap<u64, CoverageModule>,
    machines: BTreeMap<String, Counts>,
    services: Counts,
    pub boot_blocks: usize,
    boot_all_blocks: usize,
    pub steps: Vec<CoverageStep>,
}

/// The guided blocks one machine compiled in one batch, and when.
struct Ran {
    machine: MachineId,
    blocks: Vec<(Pc, u64)>,
}

impl CoverageTracker {
    pub fn new(config: &CoverageConfig) -> Self {
        Self {
            config: config.clone(),
            ..Self::default()
        }
    }

    /// How many guided blocks have been seen.
    pub fn blocks(&self) -> usize {
        self.seen.len()
    }

    /// Every guided block seen.
    pub fn seen(&self) -> &BTreeSet<Pc> {
        &self.seen
    }

    pub fn mark_boot_complete(&mut self) {
        self.boot_blocks = self.seen.len();
        self.boot_all_blocks = self.seen_all.len();
    }

    /// Add a batch to the dump. Returns what each machine ran that may guide
    /// the search, and how many blocks of any kind were new.
    fn record(&mut self, batch: Vec<MachineCoverage>) -> (Vec<Ran>, usize) {
        let before = self.seen_all.len();
        let mut ran = Vec::new();
        for (machine, name, coverage) in batch {
            let service = machine != MachineId::ORACLE;
            let name = name.unwrap_or_else(|| format!("machine-{}", machine.index()));
            let guided = service
                && (self.config.machines.is_empty() || self.config.machines.contains(&name));
            self.seen_all.extend(
                coverage
                    .blocks
                    .iter()
                    .map(|b| (b.module_hash, b.file_offset)),
            );
            if self.config.dump {
                for module in coverage.modules {
                    self.modules.entry(module.hash).or_insert(module);
                }
                let counts = self.machines.entry(name).or_default();
                for block in &coverage.blocks {
                    let pc = (block.module_hash, block.file_offset);
                    counts.entry(pc).or_insert(block.count);
                    if service {
                        self.services.entry(pc).or_insert(block.count);
                    }
                }
            }
            if guided {
                let blocks = coverage.blocks.iter().filter(|b| b.in_exec_file());
                ran.push(Ran {
                    machine,
                    blocks: blocks
                        .map(|b| ((b.module_hash, b.file_offset), b.at_ns))
                        .collect(),
                });
            }
        }
        (ran, self.seen_all.len() - before)
    }

    pub fn observe(&mut self, batch: Vec<MachineCoverage>) -> PcDelta {
        let before = self.seen.len();
        let (ran, all_new) = self.record(batch);
        let pcs: BTreeSet<Pc> = ran
            .iter()
            .flat_map(|ran| ran.blocks.iter().map(|&(pc, _)| pc))
            .collect();
        self.seen.extend(&pcs);
        PcDelta {
            new: self.seen.len() - before,
            all_new,
            pcs: pcs.into_iter().collect(),
        }
    }

    /// Record a judge's window, which no branch continues from, and return how
    /// many of its guided blocks nothing had run. They stay new to steps, so
    /// one that later runs them is still scored for it, but not to judges.
    pub fn observe_judged(&mut self, batch: Vec<MachineCoverage>) -> usize {
        let (ran, _) = self.record(batch);
        ran.iter()
            .flat_map(|ran| ran.blocks.iter().map(|&(pc, _)| pc))
            .filter(|pc| !self.seen.contains(pc) && self.judged.insert(*pc))
            .count()
    }

    /// Record one checkpoint interval of a clean run and return its bursts of
    /// new code.
    pub fn observe_bursts(&mut self, batch: Vec<MachineCoverage>) -> Vec<InterestingEvent> {
        let (ran, _) = self.record(batch);
        let first = first_runs(ran, |pc| self.seen.insert(pc));
        bursts(first, self.config.burst_threshold, "pc-burst")
    }

    /// Record one checkpoint interval of a run whose fault healed at `healed`
    /// and return its bursts, after that, of code that neither `clean`, the
    /// unfaulted run, nor `recovery`, this one so far, had run. Recovering takes
    /// less code than starting, so a quarter of the threshold is a burst.
    pub fn observe_recovery(
        &mut self,
        batch: Vec<MachineCoverage>,
        healed: Timestamp,
        clean: &BTreeSet<Pc>,
        recovery: &mut BTreeSet<Pc>,
    ) -> Vec<InterestingEvent> {
        let (ran, _) = self.record(batch);
        let threshold = match self.config.burst_threshold {
            0 => 0,
            clean => (clean / 4).max(5),
        };
        let mut first = first_runs(ran, |pc| !clean.contains(&pc) && recovery.insert(pc));
        for ran in &mut first {
            self.seen.extend(ran.blocks.iter().map(|&(pc, _)| pc));
            ran.blocks.retain(|&(_, at)| at > healed.as_nanos());
        }
        bursts(first, threshold, "pc-recovery")
    }

    /// Write everything recorded, for a tool that has the binaries' symbols.
    pub fn write_json(&self, path: &Path) -> Result<(), String> {
        let dump = CoverageDump {
            guidance: self.config.guidance.as_str(),
            cov_machines: &self.config.machines,
            boot_service_exec_blocks: self.boot_blocks,
            boot_all_blocks: self.boot_all_blocks,
            total_service_exec_blocks: self.seen.len(),
            total_all_blocks: self.seen_all.len(),
            modules: self.modules.values().collect(),
            machines: self
                .machines
                .iter()
                .map(|(name, counts)| (name.as_str(), by_module(counts)))
                .collect(),
            service_union: by_module(&self.services),
            steps: &self.steps,
        };
        let write = || -> std::io::Result<()> {
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            // Not indented: a real cluster runs hundreds of thousands of blocks.
            let mut file = std::io::BufWriter::new(std::fs::File::create(path)?);
            serde_json::to_writer(&mut file, &dump)?;
            file.flush()
        };
        write().map_err(|e| format!("write coverage {}: {e}", path.display()))
    }
}

/// Leave each block that `is_new` accepts with the machine that ran it first.
/// Replicas run the same program, so the order they are listed in must not
/// decide which of them has a burst.
fn first_runs(mut ran: Vec<Ran>, mut is_new: impl FnMut(Pc) -> bool) -> Vec<Ran> {
    let mut runs: Vec<(u64, usize, Pc)> = Vec::new();
    for (index, ran) in ran.iter_mut().enumerate() {
        runs.extend(ran.blocks.drain(..).map(|(pc, at)| (at, index, pc)));
    }
    runs.sort_unstable();
    for (at, index, pc) in runs {
        if is_new(pc) {
            ran[index].blocks.push((pc, at));
        }
    }
    ran
}

/// Each machine whose new blocks, in order of time, reach `threshold`, at the
/// moment they did. That, not the end of the interval, is when the code ran
/// that a fault should land in.
fn bursts(ran: Vec<Ran>, threshold: usize, reason: &str) -> Vec<InterestingEvent> {
    if threshold == 0 {
        return Vec::new();
    }
    let burst = |ran: Ran| {
        let &(_, at) = ran.blocks.get(threshold - 1)?;
        Some(InterestingEvent {
            at: Timestamp::from_nanos(at),
            machine: Some(ran.machine),
            reason: format!("{reason}:{}", ran.blocks.len()),
        })
    };
    ran.into_iter().filter_map(burst).collect()
}

/// Add bursts to the moments a detector found, by time. The detector's own
/// order is not quite that, and stays as it is when there are none.
pub(crate) fn add_bursts(events: &mut Vec<InterestingEvent>, bursts: Vec<InterestingEvent>) {
    if !bursts.is_empty() {
        events.extend(bursts);
        events.sort_by_key(|event| event.at);
    }
}

fn by_module(counts: &Counts) -> Blocks {
    let mut blocks = Blocks::new();
    for (&(module, offset), &count) in counts {
        blocks
            .entry(format!("{module:016x}"))
            .or_default()
            .push([offset, u64::from(count)]);
    }
    blocks
}

#[cfg(test)]
mod tests {
    use super::*;
    use seedbox_machine::machine::{BlockCoverage, CoverageBlock};

    const APP: u64 = 0x11;
    const LIB: u64 = 0x22;

    /// Machine `index` ran these `(module, offset, at)` blocks.
    fn ran(index: usize, name: &str, blocks: &[(u64, u64, u64)]) -> MachineCoverage {
        let module = |hash| CoverageModule {
            hash,
            name: format!("{hash:x}"),
            exec_file: hash == APP,
            ..Default::default()
        };
        let coverage = BlockCoverage {
            modules: vec![module(APP), module(LIB)],
            blocks: blocks
                .iter()
                .map(|&(module_hash, file_offset, at_ns)| CoverageBlock {
                    module_hash,
                    file_offset,
                    flags: u32::from(module_hash == APP),
                    count: 4,
                    at_ns,
                })
                .collect(),
        };
        (MachineId::at(index), Some(name.into()), coverage)
    }

    fn config(machines: &[&str], burst_threshold: usize) -> CoverageConfig {
        CoverageConfig {
            machines: machines.iter().map(|&name| name.into()).collect(),
            burst_threshold,
            dump: true,
            ..Default::default()
        }
    }

    #[test]
    fn only_the_chosen_services_own_code_guides_and_a_dump_has_all_of_it() {
        let batch = || {
            vec![
                ran(0, "checker", &[(APP, 0x900, 1)]),
                ran(1, "n1", &[(APP, 0x100, 1), (LIB, 0x120, 1)]),
                ran(2, "s3", &[(APP, 0x200, 1), (APP, 0x240, 1)]),
            ]
        };
        // The oracle never guides a search, whatever it is called.
        let mut tracker = CoverageTracker::new(&config(&[], 0));
        assert_eq!(tracker.observe(batch()).new, 3);

        let mut tracker = CoverageTracker::new(&config(&["n1"], 0));
        let delta = tracker.observe(batch());
        assert_eq!((delta.new, delta.all_new), (1, 5));
        assert_eq!(delta.pcs, [(APP, 0x100)]);

        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("new/coverage.json");
        tracker.write_json(&path).unwrap();
        let dump: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(
            dump["machines"]["s3"]["0000000000000011"],
            serde_json::json!([[0x200, 4], [0x240, 4]])
        );
        assert_eq!(
            dump["service_union"]["0000000000000011"],
            serde_json::json!([[0x100, 4], [0x200, 4], [0x240, 4]])
        );
        // Writing over a directory cannot work, and says so.
        let error = tracker.write_json(directory.path()).unwrap_err();
        assert!(error.contains("write coverage"), "{error}");
    }

    #[test]
    fn a_judges_window_leaves_its_code_new() {
        let mut tracker = CoverageTracker::new(&config(&[], 0));
        let batch = || vec![ran(1, "n1", &[(APP, 0x500, 1)])];
        assert_eq!(tracker.observe_judged(batch()), 1);
        // Another judge that runs it found nothing, but a step did.
        assert_eq!(tracker.observe_judged(batch()), 0);
        assert_eq!(tracker.blocks(), 0);
        assert_eq!(tracker.observe(batch()).new, 1);
    }

    #[test]
    fn a_burst_is_when_the_code_ran_not_when_the_interval_ended() {
        let mut tracker = CoverageTracker::new(&config(&[], 3));
        let bursts = tracker.observe_bursts(vec![
            ran(
                1,
                "n1",
                &[(APP, 1, 90), (APP, 2, 30), (APP, 3, 40), (APP, 4, 20)],
            ),
            ran(2, "n2", &[(APP, 5, 50), (APP, 6, 60)]),
        ]);
        let [burst] = &bursts[..] else {
            panic!("{bursts:?}")
        };
        assert_eq!(burst.at, Timestamp::from_nanos(40));
        assert_eq!(burst.machine.unwrap().index(), 1);
        assert_eq!(burst.reason, "pc-burst:4");
        // The same code again is not new.
        let again = vec![ran(1, "n1", &[(APP, 1, 95), (APP, 2, 96), (APP, 3, 97)])];
        assert!(tracker.observe_bursts(again).is_empty());
    }

    #[test]
    fn a_burst_belongs_to_the_replica_that_ran_the_code_first() {
        let mut tracker = CoverageTracker::new(&config(&[], 3));
        let bursts = tracker.observe_bursts(vec![
            ran(1, "n1", &[(APP, 1, 80)]),
            ran(2, "n2", &[(APP, 1, 10), (APP, 2, 20), (APP, 3, 30)]),
        ]);
        assert_eq!(bursts.len(), 1);
        assert_eq!(bursts[0].machine.unwrap().index(), 2);
        assert_eq!(bursts[0].at, Timestamp::from_nanos(30));
    }

    #[test]
    fn without_bursts_a_detectors_order_is_left_alone() {
        let event = |at| InterestingEvent {
            at: Timestamp::from_nanos(at),
            machine: None,
            reason: at.to_string(),
        };
        let times = |events: &[InterestingEvent]| -> Vec<u64> {
            events.iter().map(|e| e.at.as_nanos()).collect()
        };
        let mut events = vec![event(20), event(10)];
        add_bursts(&mut events, vec![]);
        assert_eq!(times(&events), [20, 10]);
        add_bursts(&mut events, vec![event(15)]);
        assert_eq!(times(&events), [10, 15, 20]);
    }

    #[test]
    fn a_recovery_burst_leaves_out_what_the_clean_run_did() {
        let mut tracker = CoverageTracker::new(&config(&[], 20));
        tracker.observe(vec![ran(1, "n1", &[(APP, 0, 1)])]);
        let clean = tracker.seen().clone();
        let mut recovery = BTreeSet::new();
        let healed = Timestamp::from_nanos(12);
        // One clean block, two before the heal and two after it.
        let blocks: Vec<_> = (0..5).map(|n| (APP, n, 10 + n)).collect();
        let few = vec![ran(1, "n1", &blocks)];
        let bursts = tracker.observe_recovery(few, healed, &clean, &mut recovery);
        assert!(bursts.is_empty());
        let blocks: Vec<_> = (0..10).map(|n| (APP, n, 20 + n)).collect();
        let five = vec![ran(1, "n1", &blocks)];
        let bursts = tracker.observe_recovery(five, healed, &clean, &mut recovery);
        assert_eq!(bursts[0].at, Timestamp::from_nanos(29));
        assert_eq!(bursts[0].reason, "pc-recovery:5");
        assert_eq!(recovery.len(), 9);
    }

    #[test]
    fn a_request_that_would_do_nothing_is_refused() {
        let machines = CoverageConfig {
            machines: vec!["n1".into()],
            ..Default::default()
        };
        assert!(machines.check().unwrap_err().contains("--cov-machines"));
        assert!(CoverageConfig::default().check().is_ok());
        let guided = CoverageConfig {
            guidance: Guidance::PcOnly,
            ..machines
        };
        assert_eq!(guided.check().is_ok(), cfg!(target_arch = "aarch64"));
        assert!(guided.check_machines(&["n1".into(), "n2".into()]).is_ok());
        let error = guided.check_machines(&["n2".into(), "n3".into()]);
        assert!(error.unwrap_err().ends_with("services are n2, n3"));
    }
}
