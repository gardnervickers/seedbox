//! What every search arm does the same way: boot a world, walk it once without
//! a fault, look at a branch, judge it, and keep what it found.
//!
//! An arm decides which checkpoint to go back to, which fault to inject there
//! and when. Everything else belongs here, so that two arms can only differ in
//! those decisions.
use crate::{
    add_duration,
    coverage::{add_bursts, CoverageConfig, CoverageTracker, Pc, PcDelta},
    faults::{
        all_service_targets, build_fault_with_connections, running_targets, FaultKind, FaultSpan,
    },
    first_hit::{FirstHit, FirstHitClock},
    repro::Judging,
    shrink::{shrink, ShrinkConfig, ShrinkReport},
    signals::{
        extract_features, extract_metrics, Detector, InterestingEvent, Novelty, NoveltyScore,
    },
    sub_duration, triage_failure, Failure, FailureClass, Observation, Rng, World,
};
use seedbox_branch::{Branch, Error as BranchError, History, Program, Restore, Run, Stop, Trace};
use seedbox_driver::driver::{Connection, MachineId};
use seedbox_machine::machine::{ExitReason, Timestamp};
use std::{
    collections::BTreeSet,
    time::{Duration, Instant},
};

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
}

/// One attempt: where it went back to, what it injected and how it came out.
#[derive(Clone, Debug)]
pub struct ProbeRecord {
    /// How many faults it stacks: zero for the run without one.
    pub depth: u8,
    pub event: InterestingEvent,
    pub rewind_to: Timestamp,
    pub fault_label: String,
    pub decided: bool,
    pub failed: bool,
    pub brand_new_features: usize,
    /// Host time to its verdict, without any shrinking after it.
    pub elapsed: Duration,
}

/// What any arm's report comes down to.
#[derive(Debug)]
pub struct Outcome {
    pub attempts: usize,
    /// Attempts that reached a verdict.
    pub decided: usize,
    pub failed_attempts: usize,
    pub unique_features: usize,
    pub coverage: CoverageTracker,
    pub failures: Vec<Failure>,
    pub shrunk: Vec<ShrinkReport>,
    pub first_hit: Option<FirstHit>,
}

/// An arm's own report, which says more about how it searched.
pub trait SearchReport: Into<Outcome> {
    fn failures(&self) -> &[Failure];
    fn shrunk(&self) -> &[ShrinkReport];

    /// The failure to save.
    fn best_failure(&self) -> Option<&Failure> {
        select_best_failure(self.failures(), self.shrunk())
    }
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

    /// The machine an event happened on if it can take a fault, or any that can.
    pub fn target(&self, preferred: Option<MachineId>, rng: &mut Rng) -> Option<MachineId> {
        preferred
            .filter(|machine| self.running.contains(machine))
            .or_else(|| self.any(rng))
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
    pub program: Program,
    pub trace: Trace,
    pub events: Vec<InterestingEvent>,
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

impl<S> Walk<S> {
    /// Go back to `lead_ns` before `event`, or to the first checkpoint if that
    /// is later.
    pub fn rewind<M: World<Snapshot = S>>(
        &self,
        event: &InterestingEvent,
        lead_ns: u64,
        world: &mut impl Restore<M>,
    ) -> Result<Rewound<M>, BranchError<M::Error>> {
        let at =
            sub_duration(event.at, Duration::from_nanos(lead_ns)).max(self.checkpoints[0].at());
        let started = Instant::now();
        let history = History {
            program: &self.program,
            trace: &self.trace,
        };
        let mut run = checkpoint_before(&self.checkpoints, at).rewind(history, at, world)?;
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

/// How one branch came out.
pub(crate) struct Judged {
    pub score: NoveltyScore,
    pub failure: Option<Failure>,
    pub decided: bool,
}

/// One arm's search of one world: how it judges, what it has seen, and what it
/// has found.
pub(crate) struct Search {
    pub judging: Judging,
    pub ready_at: Timestamp,
    pub started: Instant,
    pub novelty: Novelty,
    pub coverage: CoverageTracker,
    pub probes: Vec<ProbeRecord>,
    /// How many attempts reached a verdict.
    pub decided: usize,
    pub failures: Vec<Failure>,
    pub shrunk: Vec<ShrinkReport>,
    pub seen_signatures: BTreeSet<String>,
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
        let (judging, unmeasurable) = judging_at_ready(run, judging)?;
        let mut coverage = CoverageTracker::new(coverage_config);
        let booted = coverage.observe(run.take_coverage()?);
        coverage.mark_boot_complete();
        let search = Self {
            judging,
            ready_at: run.now(),
            started,
            novelty: Novelty::new(),
            coverage,
            probes: Vec::new(),
            decided: 0,
            failures: Vec::new(),
            shrunk: Vec::new(),
            seen_signatures: BTreeSet::new(),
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
            self.baseline(true, true);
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
    pub fn baseline(&mut self, failed: bool, decided: bool) {
        self.decided += usize::from(decided);
        self.probes.push(ProbeRecord {
            depth: 0,
            event: InterestingEvent {
                at: self.ready_at,
                machine: None,
                reason: "baseline".into(),
            },
            rewind_to: self.ready_at,
            fault_label: "none".into(),
            decided,
            failed,
            brand_new_features: 0,
            elapsed: self.started.elapsed(),
        });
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
                checkpoints.push(run.save()?);
            }
        }
        let failed = !self.failures.is_empty();
        self.baseline(failed, failed || finished_cleanly(&run));

        let _ = self
            .novelty
            .observe(&extract_features(run.trace(), 0, None));
        self.novelty.prime_pcs(self.coverage.seen().iter().copied());
        let mut detector = detector.clone();
        detector.after_ns = detector.after_ns.max(self.ready_at.as_nanos());
        let mut events = detector.detect(run.trace(), 0);
        add_bursts(&mut events, bursts);
        let end = run.now();
        // This ends the Driver, so parked workers rewind in place.
        let (program, trace) = run.into_parts();
        Ok(Walk {
            checkpoints,
            program,
            trace,
            events,
            end,
        })
    }

    /// Take a branch from where it stands to a verdict, and score what it did
    /// since `trace_base`. `recovered` is code it ran that was already taken.
    pub fn judge<M: World>(
        &mut self,
        run: &mut Run<M>,
        trace_base: usize,
        mut recovered: BTreeSet<Pc>,
    ) -> Result<Judged, BranchError<M::Error>> {
        // Where the run actually got to, which is not always where it was asked
        // to go: a run that finished early stopped sooner, and one that
        // overshot a window stopped later. A finding is observed here.
        let until = run.now();
        let judged = self.judging.judge_unfinished(run)?;
        let observation = Observation { until, judged };
        let (view, footprint) = run.barrier(|b| Ok((b.view()?, b.world_footprint()?)))?;
        recovered.extend(self.coverage.observe(run.take_coverage()?).pcs);
        let pcs: Vec<Pc> = recovered.into_iter().collect();
        let score = self
            .novelty
            .observe_guided(
                self.coverage_config.guidance,
                &extract_features(run.trace(), trace_base, Some(&view)),
                &extract_metrics(run.trace(), trace_base),
                Some(&footprint),
                &pcs,
            )
            .score;
        let failure = self.judging.detect_at(run, observation)?.0;
        let decided = failure.is_some() || finished_cleanly(run);
        self.decided += usize::from(decided);
        Ok(Judged {
            score,
            failure,
            decided,
        })
    }

    /// Record a probe and keep what it found. The branch it ran has to be gone
    /// by now, or shrinking cannot rewind the workers in place.
    pub fn record<M: World>(
        &mut self,
        probe: ProbeRecord,
        failure: Option<Failure>,
        root: &Branch<M::Snapshot>,
        world: &mut impl Restore<M>,
    ) {
        let step = self.probes.len();
        self.probes.push(probe);
        if let Some(failure) = failure {
            self.found(step, failure, root, world);
        }
    }

    /// Keep a failure attempt `step` found, minimized from `root` if asked. A
    /// service that stopped on an injected disk error did as it should, and is
    /// not worth minimizing.
    pub fn found<M: World>(
        &mut self,
        step: usize,
        failure: Failure,
        root: &Branch<M::Snapshot>,
        world: &mut impl Restore<M>,
    ) {
        self.hits.record(step, &failure);
        let minimize = match self.shrink {
            Shrink::Never => false,
            Shrink::First => self.shrunk.is_empty(),
            Shrink::Every => true,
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

    pub fn first_hit(&self) -> Option<FirstHit> {
        self.hits.first()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn select_best_failure_prefers_genuine_bugs_over_expected_eio() {
        use crate::FailureKind;
        use seedbox_branch::Input;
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
