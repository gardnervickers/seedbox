//! What every search arm does the same way: boot a world, walk it once without
//! a fault, look at a branch, judge it, and keep what it found.
//!
//! An arm decides which checkpoint to go back to, which fault to inject there
//! and when. Everything else belongs here, so that two arms can only differ in
//! those decisions.
use crate::{
    coverage::{CoverageConfig, CoverageTracker, Pc, PcDelta},
    faults::{
        all_service_targets, build_fault_with_connections, running_targets, FaultKind, FaultSpan,
    },
    first_hit::FirstHitClock,
    links::{extract_links, Link, LinkBook, Linked},
    outcome::{Outcome, ProbeRecord, Verdict},
    repro::Judging,
    shrink::{shrink, ShrinkConfig, ShrinkReport},
    signals::{extract_features, extract_metrics, GuidedScore, InterestingEvent, Novelty},
    triage_failure, Failure, FailureClass, Observation, Rng, World,
};
use seedbox_branch::{Branch, Error as BranchError, Restore, Run};
use seedbox_driver::driver::{Connection, MachineId};
use seedbox_machine::machine::{ExitReason, Timestamp};
use std::{
    collections::BTreeSet,
    time::{Duration, Instant},
};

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
}

impl Shrink {
    pub fn first(enabled: bool) -> Self {
        if enabled {
            Self::First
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

/// The latest checkpoint at or before `at`, or the first one.
pub(crate) fn checkpoint_before<S>(checkpoints: &[Branch<S>], at: Timestamp) -> &Branch<S> {
    checkpoints
        .iter()
        .rfind(|branch| branch.at() <= at)
        .unwrap_or(&checkpoints[0])
}

/// What a fault can be aimed at in one world, now.
pub(crate) struct Scene {
    pub running: Vec<MachineId>,
    pub peers: Vec<MachineId>,
    pub connections: Vec<Connection>,
    /// The least latency the Driver lets a network fault have.
    min_latency_ns: u64,
}

impl Scene {
    pub fn of<M: World>(run: &mut Run<M>) -> Result<Self, BranchError<M::Error>> {
        let (view, connections, min_latency_ns) = run.barrier(|barrier| {
            Ok((
                barrier.view()?,
                barrier.all_connections()?,
                barrier.network_latency_ns()?,
            ))
        })?;
        Ok(Self {
            running: running_targets(&view),
            peers: all_service_targets(&view),
            connections,
            min_latency_ns,
        })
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
    hits: FirstHitClock,
    unmeasurable: Option<String>,
    coverage_config: CoverageConfig,
    stop_on_first_failure: bool,
    shrink: Shrink,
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

    /// Score what a branch did since `trace_base`, and count it as seen.
    /// `recovered` is code it ran that was already taken from it.
    pub fn score<M: World>(
        &mut self,
        run: &mut Run<M>,
        trace_base: usize,
        mut recovered: BTreeSet<Pc>,
    ) -> Result<Scored, BranchError<M::Error>> {
        let (view, footprint) = run.barrier(|b| Ok((b.view()?, b.world_footprint()?)))?;
        recovered.extend(self.coverage.observe(run.take_coverage()?).pcs);
        let pcs: Vec<Pc> = recovered.into_iter().collect();
        let mut guided = self.novelty.observe_guided(
            self.coverage_config.guidance,
            &extract_features(run.trace(), trace_base, Some(&view)),
            &extract_metrics(run.trace(), trace_base),
            Some(&footprint),
            &pcs,
        );
        let frames = run.take_frames();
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

    /// Take a branch from where it stands to a verdict, and score it.
    pub fn judge<M: World>(
        &mut self,
        run: &mut Run<M>,
        trace_base: usize,
        recovered: BTreeSet<Pc>,
    ) -> Result<Judged, BranchError<M::Error>> {
        // Where the run actually got to, which is not always where it was asked
        // to go: a run that finished early stopped sooner, and one that
        // overshot a window stopped later. A finding is observed here.
        let until = run.now();
        let judged = self.judging.judge_unfinished(run)?;
        let scored = self.score(run, trace_base, recovered)?;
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
        let minimize = match self.shrink {
            Shrink::Never => false,
            Shrink::First => self.shrunk.is_empty(),
        };
        if minimize && triage_failure(&failure).class != FailureClass::ExpectedFailStopOnEio {
            let config = ShrinkConfig {
                observation: failure.observed,
                judging: self.judging.clone(),
                ..ShrinkConfig::default()
            };
            if let Ok(mut report) = shrink(root, &failure, world, &config) {
                report.source_index = Some(self.failures.len());
                self.shrunk.push(report);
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
