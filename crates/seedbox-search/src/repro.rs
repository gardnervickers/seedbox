//! Self-contained, JSON-serializable reproducer format and parameter sweep helpers.
//!
//! Unlike a human-only debug summary, a [`Reproducer`] stores typed
//! [`SavedInput`]s together with the [`Judging`] that found the failure, so any
//! saved hit can be replayed from cold boot, re-shrunk, bisected or
//! parameter-swept (`offset`, `duration`, `latency`) and judged the same way
//! the search judged it.
use crate::{
    general_oracles::{CleanBaseline, Coverage, GeneralOracleConfig, ReadyMark},
    triage_failure, Failure, FailureKind, FailureTriage, Observation, Readiness, World,
};
use seedbox_branch::{Input, Program, What};
use seedbox_driver::{
    driver::{
        Action, Connection, FaultHandle, HealTarget, InputKey, MachineId, NetworkFaults,
        NetworkPolicy, Target,
    },
    pv::{DeviceFault, DiskOp},
};
use seedbox_machine::{clock::ClockRate, execution::ExecutionConfig, machine::Timestamp};
use serde::{Deserialize, Serialize};
use std::{fs, num::NonZeroI64, path::Path, time::Duration};

/// Target machine reference saved in a [`Reproducer`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SavedTarget {
    Name { name: String },
    MachineIndex { index: usize },
}

impl SavedTarget {
    pub fn from_target(target: &Target, service_names: &[String]) -> Self {
        match target {
            Target::Name(name) => Self::Name { name: name.clone() },
            Target::Machine(id) => {
                let idx = id.index();
                if idx > 0 {
                    if let Some(name) = service_names.get(idx - 1) {
                        return Self::Name { name: name.clone() };
                    }
                }
                Self::MachineIndex { index: idx }
            }
        }
    }

    pub fn into_target(&self, service_names: &[String]) -> Result<Target, String> {
        match self {
            Self::Name { name } => Ok(Target::Name(name.clone())),
            // Index 0 is the oracle machine, which has no service name: a
            // client-minority partition names it, so refusing index 0 made
            // every such finding unreplayable.
            Self::MachineIndex { index } if *index == MachineId::ORACLE.index() => {
                Ok(Target::Machine(MachineId::ORACLE))
            }
            Self::MachineIndex { index } => service_names
                .get(*index - 1)
                .map(|name| Target::Name(name.clone()))
                .ok_or_else(|| {
                    format!(
                        "cannot resolve machine index {index} against services {service_names:?}"
                    )
                }),
        }
    }
}

/// Serializable representation of [`NetworkPolicy`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedNetworkPolicy {
    pub latency_ns: u64,
    pub jitter_ns: u64,
    pub loss_ppm: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bandwidth_bps: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queue_bound_ns: Option<u64>,
}

impl From<NetworkPolicy> for SavedNetworkPolicy {
    fn from(p: NetworkPolicy) -> Self {
        Self {
            latency_ns: p.latency_ns,
            jitter_ns: p.jitter_ns,
            loss_ppm: p.loss_ppm,
            bandwidth_bps: p.bandwidth_bps,
            queue_bound_ns: p.queue_bound_ns,
        }
    }
}

impl From<SavedNetworkPolicy> for NetworkPolicy {
    fn from(p: SavedNetworkPolicy) -> Self {
        Self {
            latency_ns: p.latency_ns,
            jitter_ns: p.jitter_ns,
            loss_ppm: p.loss_ppm,
            bandwidth_bps: p.bandwidth_bps,
            queue_bound_ns: p.queue_bound_ns,
        }
    }
}

/// Typed, lossless serde representation of every [`What`] scheduled by `seedbox-search`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum SavedWhat {
    Crash {
        target: SavedTarget,
    },
    Reboot {
        target: SavedTarget,
    },
    Pause {
        target: SavedTarget,
    },
    Resume {
        target: SavedTarget,
    },
    Shutdown {
        target: SavedTarget,
    },
    Stop {
        target: SavedTarget,
        deadline_ns: u64,
    },
    Restart {
        target: SavedTarget,
        deadline_ns: u64,
    },
    PauseProcess {
        target: SavedTarget,
        deadline_ns: u64,
    },
    ResumeProcess {
        target: SavedTarget,
        deadline_ns: u64,
    },
    Partition {
        left: Vec<SavedTarget>,
        right: Vec<SavedTarget>,
        handle: Option<String>,
    },
    Shape {
        from: Vec<SavedTarget>,
        to: Vec<SavedTarget>,
        policy: SavedNetworkPolicy,
        network_faults: NetworkFaults,
        handle: Option<String>,
    },
    DropConnection {
        connection: Connection,
        handle: Option<String>,
    },
    Throttle {
        target: SavedTarget,
        factor: u32,
        handle: Option<String>,
    },
    Drift {
        target: SavedTarget,
        rate_ppb: i64,
        handle: Option<String>,
    },
    StepRealtime {
        target: SavedTarget,
        nanoseconds: i64,
        handle: Option<String>,
    },
    DeviceFault {
        target: SavedTarget,
        fault: DeviceFault,
        handle: Option<String>,
    },
    HealHandle {
        handle: String,
    },
    HealInput {
        key: String,
    },
    Break {
        name: String,
    },
    BlockRequest {
        target: SavedTarget,
        disk_op: DiskOp,
        nth: u64,
    },
    ResumeBreak {
        break_id: u32,
    },
}

impl SavedWhat {
    /// Whether this ends an earlier fault rather than starting one.
    pub fn is_recovery(&self) -> bool {
        matches!(
            self,
            Self::Reboot { .. }
                | Self::Resume { .. }
                | Self::Restart { .. }
                | Self::ResumeProcess { .. }
                | Self::HealHandle { .. }
                | Self::HealInput { .. }
        )
    }
}

/// One timed input inside a [`Reproducer`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SavedInput {
    pub at_ns: u64,
    pub key: String,
    pub what: SavedWhat,
}

impl SavedInput {
    pub fn from_input(input: &Input, service_names: &[String]) -> Result<Self, String> {
        let tgt = |t: &Target| SavedTarget::from_target(t, service_names);
        let what = match &input.what {
            What::Break(name) => SavedWhat::Break { name: name.clone() },
            What::BlockRequest { target, op, nth } => SavedWhat::BlockRequest {
                target: tgt(target),
                disk_op: *op,
                nth: *nth,
            },
            What::ResumeBreak { break_id } => SavedWhat::ResumeBreak {
                break_id: *break_id,
            },
            What::Action { action, handle } => {
                let h = handle.as_ref().map(ToString::to_string);
                match action {
                    Action::Crash(t) => SavedWhat::Crash { target: tgt(t) },
                    Action::Reboot(t) => SavedWhat::Reboot { target: tgt(t) },
                    Action::Pause(t) => SavedWhat::Pause { target: tgt(t) },
                    Action::Resume(t) => SavedWhat::Resume { target: tgt(t) },
                    Action::Shutdown(t) => SavedWhat::Shutdown { target: tgt(t) },
                    Action::Stop { target, deadline } => SavedWhat::Stop {
                        target: tgt(target),
                        deadline_ns: u64::try_from(deadline.as_nanos()).unwrap_or(u64::MAX),
                    },
                    Action::Restart { target, deadline } => SavedWhat::Restart {
                        target: tgt(target),
                        deadline_ns: u64::try_from(deadline.as_nanos()).unwrap_or(u64::MAX),
                    },
                    Action::PauseProcess { target, deadline } => SavedWhat::PauseProcess {
                        target: tgt(target),
                        deadline_ns: u64::try_from(deadline.as_nanos()).unwrap_or(u64::MAX),
                    },
                    Action::ResumeProcess { target, deadline } => SavedWhat::ResumeProcess {
                        target: tgt(target),
                        deadline_ns: u64::try_from(deadline.as_nanos()).unwrap_or(u64::MAX),
                    },
                    Action::Partition { left, right } => SavedWhat::Partition {
                        left: left.iter().map(tgt).collect(),
                        right: right.iter().map(tgt).collect(),
                        handle: h,
                    },
                    Action::Shape {
                        from,
                        to,
                        policy,
                        network_faults,
                    } => SavedWhat::Shape {
                        from: from.iter().map(tgt).collect(),
                        to: to.iter().map(tgt).collect(),
                        policy: (*policy).into(),
                        network_faults: *network_faults,
                        handle: h,
                    },
                    Action::DropConnection { connection } => SavedWhat::DropConnection {
                        connection: connection.clone(),
                        handle: h,
                    },
                    Action::Throttle { target, config } => SavedWhat::Throttle {
                        target: tgt(target),
                        factor: config.factor_permille(),
                        handle: h,
                    },
                    Action::Drift { target, rate } => SavedWhat::Drift {
                        target: tgt(target),
                        rate_ppb: i64::from(rate.ppb()),
                        handle: h,
                    },
                    Action::StepRealtime {
                        target,
                        nanoseconds,
                    } => SavedWhat::StepRealtime {
                        target: tgt(target),
                        nanoseconds: nanoseconds.get(),
                        handle: h,
                    },
                    Action::DeviceFault { target, fault } => SavedWhat::DeviceFault {
                        target: tgt(target),
                        fault: *fault,
                        handle: h,
                    },
                    Action::Heal(HealTarget::Handle(fh)) => SavedWhat::HealHandle {
                        handle: fh.to_string(),
                    },
                    Action::Heal(HealTarget::Input(k)) => SavedWhat::HealInput {
                        key: k.as_str().to_owned(),
                    },
                    other => {
                        return Err(format!(
                            "unsupported action in reproducer export: {other:?}"
                        ))
                    }
                }
            }
        };
        Ok(Self {
            at_ns: input.at.as_nanos(),
            key: input.key.as_str().to_owned(),
            what,
        })
    }

    pub fn into_input(&self, service_names: &[String]) -> Result<Input, String> {
        let key = InputKey::new(self.key.clone()).map_err(|e| e.to_string())?;
        let at = Timestamp::from_nanos(self.at_ns);
        let res_tgt = |t: &SavedTarget| t.into_target(service_names);
        let res_handle = |h: &Option<String>| -> Result<Option<FaultHandle>, String> {
            h.as_deref().map(FaultHandle::named).transpose()
        };

        let what = match &self.what {
            SavedWhat::Break { name } => What::Break(name.clone()),
            SavedWhat::BlockRequest {
                target,
                disk_op,
                nth,
            } => What::BlockRequest {
                target: res_tgt(target)?,
                op: *disk_op,
                nth: *nth,
            },
            SavedWhat::ResumeBreak { break_id } => What::ResumeBreak {
                break_id: *break_id,
            },
            SavedWhat::Crash { target } => What::Action {
                action: Action::Crash(res_tgt(target)?),
                handle: None,
            },
            SavedWhat::Reboot { target } => What::Action {
                action: Action::Reboot(res_tgt(target)?),
                handle: None,
            },
            SavedWhat::Pause { target } => What::Action {
                action: Action::Pause(res_tgt(target)?),
                handle: None,
            },
            SavedWhat::Resume { target } => What::Action {
                action: Action::Resume(res_tgt(target)?),
                handle: None,
            },
            SavedWhat::Shutdown { target } => What::Action {
                action: Action::Shutdown(res_tgt(target)?),
                handle: None,
            },
            SavedWhat::Stop {
                target,
                deadline_ns,
            } => What::Action {
                action: Action::Stop {
                    target: res_tgt(target)?,
                    deadline: Duration::from_nanos(*deadline_ns),
                },
                handle: None,
            },
            SavedWhat::Restart {
                target,
                deadline_ns,
            } => What::Action {
                action: Action::Restart {
                    target: res_tgt(target)?,
                    deadline: Duration::from_nanos(*deadline_ns),
                },
                handle: None,
            },
            SavedWhat::PauseProcess {
                target,
                deadline_ns,
            } => What::Action {
                action: Action::PauseProcess {
                    target: res_tgt(target)?,
                    deadline: Duration::from_nanos(*deadline_ns),
                },
                handle: None,
            },
            SavedWhat::ResumeProcess {
                target,
                deadline_ns,
            } => What::Action {
                action: Action::ResumeProcess {
                    target: res_tgt(target)?,
                    deadline: Duration::from_nanos(*deadline_ns),
                },
                handle: None,
            },
            SavedWhat::Partition {
                left,
                right,
                handle,
            } => What::Action {
                action: Action::Partition {
                    left: left.iter().map(res_tgt).collect::<Result<Vec<_>, _>>()?,
                    right: right.iter().map(res_tgt).collect::<Result<Vec<_>, _>>()?,
                },
                handle: res_handle(handle)?,
            },
            SavedWhat::Shape {
                from,
                to,
                policy,
                network_faults,
                handle,
            } => What::Action {
                action: Action::Shape {
                    from: from.iter().map(res_tgt).collect::<Result<Vec<_>, _>>()?,
                    to: to.iter().map(res_tgt).collect::<Result<Vec<_>, _>>()?,
                    policy: (*policy).into(),
                    network_faults: *network_faults,
                },
                handle: res_handle(handle)?,
            },
            SavedWhat::DropConnection { connection, handle } => What::Action {
                action: Action::DropConnection {
                    connection: connection.clone(),
                },
                handle: res_handle(handle)?,
            },
            SavedWhat::Throttle {
                target,
                factor,
                handle,
            } => What::Action {
                action: Action::Throttle {
                    target: res_tgt(target)?,
                    config: ExecutionConfig::new(*factor).map_err(|e| e.to_string())?,
                },
                handle: res_handle(handle)?,
            },
            SavedWhat::Drift {
                target,
                rate_ppb,
                handle,
            } => What::Action {
                action: Action::Drift {
                    target: res_tgt(target)?,
                    rate: ClockRate::new(*rate_ppb).map_err(|e| e.to_string())?,
                },
                handle: res_handle(handle)?,
            },
            SavedWhat::StepRealtime {
                target,
                nanoseconds,
                handle,
            } => What::Action {
                action: Action::StepRealtime {
                    target: res_tgt(target)?,
                    nanoseconds: NonZeroI64::new(*nanoseconds)
                        .ok_or_else(|| "StepRealtime nanoseconds must be non-zero".to_owned())?,
                },
                handle: res_handle(handle)?,
            },
            SavedWhat::DeviceFault {
                target,
                fault,
                handle,
            } => What::Action {
                action: Action::DeviceFault {
                    target: res_tgt(target)?,
                    fault: *fault,
                },
                handle: res_handle(handle)?,
            },
            SavedWhat::HealHandle { handle } => What::Action {
                action: Action::Heal(HealTarget::Handle(FaultHandle::named(handle)?)),
                handle: None,
            },
            SavedWhat::HealInput { key: target_key } => What::Action {
                action: Action::Heal(HealTarget::Input(
                    InputKey::new(target_key.clone()).map_err(|e| e.to_string())?,
                )),
                handle: None,
            },
        };
        Ok(Input { at, key, what })
    }
}

/// How a run is taken to a verdict: where it stops, and what judges it there.
///
/// Every search arm and every reproducer tool carries one of these, so a saved
/// finding is re-judged exactly the way it was found.
#[derive(Clone, Debug, PartialEq)]
pub struct Judging {
    /// Host breakpoint to [`seedbox_branch::Run::judge`] on when the oracle has
    /// not finished by the horizon.
    pub finish_break: Option<String>,
    pub settle: Duration,
    pub patience: Duration,
    /// Opt-in runtime oracles applied on top of oracle exit and properties.
    pub oracles: GeneralOracleConfig,
    /// Clean control the runtime oracles compare against, where they need one.
    /// It contributes the rates to compare against, never a measurement
    /// boundary for the run being judged.
    pub baseline: Option<CleanBaseline>,
    /// The judged run's own `ready` mark, which every post-`ready` measurement
    /// is taken from. An arm fills this in from its own boot; a tool evaluating
    /// a saved finding measures it on the fresh boot it replays into, because a
    /// candidate project can start up quite differently.
    pub ready: Option<ReadyMark>,
    /// How long a run is given to report every service ready before the wait
    /// gives up. It is carried with the finding because where the measurement
    /// boundary falls depends on it: a replay that waited longer, or less long,
    /// than the search would measure a different window.
    pub ready_timeout: Duration,
}

impl Default for Judging {
    fn default() -> Self {
        Self {
            finish_break: None,
            settle: Duration::from_millis(200),
            patience: Duration::from_secs(5),
            oracles: GeneralOracleConfig::default(),
            baseline: None,
            ready: None,
            ready_timeout: Duration::from_secs(15),
        }
    }
}

impl Judging {
    /// Whether an enabled check needs the judged run's own `ready` mark.
    pub fn needs_ready_mark(&self) -> bool {
        self.baseline.is_some() && self.oracles.needs_baseline()
    }

    /// Detect a failure with the same oracles the search used, recording the
    /// point it was observed at.
    pub fn detect_at<M: World>(
        &self,
        run: &mut seedbox_branch::Run<M>,
        observation: Observation,
    ) -> Result<(Option<Failure>, Coverage), seedbox_branch::Error<M::Error>> {
        self.detect_with_ready(run, observation, self.ready.as_ref())
    }

    /// Detect **all** distinct failures on `run` (properties, oracle tags, and
    /// enabled runtime oracles), deduplicated by triage signature.
    pub fn detect_all_at<M: World>(
        &self,
        run: &mut seedbox_branch::Run<M>,
        observation: Observation,
    ) -> Result<(Vec<Failure>, Coverage), seedbox_branch::Error<M::Error>> {
        self.detect_all_with_ready(run, observation, self.ready.as_ref())
    }

    fn detect_with_ready<M: World>(
        &self,
        run: &mut seedbox_branch::Run<M>,
        observation: Observation,
        ready: Option<&ReadyMark>,
    ) -> Result<(Option<Failure>, Coverage), seedbox_branch::Error<M::Error>> {
        let (mut found, coverage) = crate::general_oracles::detect_failure_with_oracles(
            run,
            &self.oracles,
            self.baseline.as_ref(),
            ready,
        )?;
        if let Some(failure) = found.as_mut() {
            failure.observed = observation;
        }
        Ok((found, coverage))
    }

    fn detect_all_with_ready<M: World>(
        &self,
        run: &mut seedbox_branch::Run<M>,
        observation: Observation,
        ready: Option<&ReadyMark>,
    ) -> Result<(Vec<Failure>, Coverage), seedbox_branch::Error<M::Error>> {
        let (mut found, coverage) = crate::general_oracles::detect_all_failures_with_oracles(
            run,
            &self.oracles,
            self.baseline.as_ref(),
            ready,
        )?;
        for failure in &mut found {
            failure.observed = observation;
        }
        Ok((found, coverage))
    }

    /// Detect at the run's current position, with no judge recorded.
    pub fn detect<M: World>(
        &self,
        run: &mut seedbox_branch::Run<M>,
    ) -> Result<(Option<Failure>, Coverage), seedbox_branch::Error<M::Error>> {
        let observation = Observation::at(run.now());
        self.detect_at(run, observation)
    }

    /// Detect all distinct failures at the run's current position, with no judge recorded.
    pub fn detect_all<M: World>(
        &self,
        run: &mut seedbox_branch::Run<M>,
    ) -> Result<(Vec<Failure>, Coverage), seedbox_branch::Error<M::Error>> {
        let observation = Observation::at(run.now());
        self.detect_all_at(run, observation)
    }

    /// Judge `run` at the finish break if it has not finished, reporting
    /// whether the judge actually ran.
    pub fn judge_unfinished<M: World>(
        &self,
        run: &mut seedbox_branch::Run<M>,
    ) -> Result<bool, seedbox_branch::Error<M::Error>> {
        if run.finished().is_some() {
            return Ok(false);
        }
        let Some(finish) = &self.finish_break else {
            return Ok(false);
        };
        let _ = run.judge(finish, self.settle, self.patience)?;
        Ok(true)
    }

    /// Wait for this run's services and take its own `ready` mark where a
    /// baseline-backed oracle will use one.
    ///
    /// **This is the only way a mark is ever taken, and it is only ever called
    /// on a world at boot.** Every post-`ready` measurement is then taken from
    /// a boundary produced the same way, whether the world was booted by an
    /// arm, by a cold replay or by a tool about to take an anchor — so two
    /// evaluations of the same world measure the same window. A mark is never
    /// acquired or completed after a restore: a restored branch cannot see the
    /// readiness behind it, and a wait resumed there lands somewhere else.
    ///
    /// The mark is only taken on genuine readiness. A run that timed out or
    /// finished first has no measurement boundary, and an evaluation that needed
    /// one is undecided rather than clean.
    /// What this run's trace says about readiness right now, without waiting.
    pub fn readiness_so_far<M: World>(&self, run: &mut seedbox_branch::Run<M>) -> Readiness {
        let expected = match run.barrier(|barrier| Ok(barrier.view()?.machines.len())) {
            Ok(n) => n.saturating_sub(1),
            Err(_) => return Readiness::TimedOut,
        };
        if crate::ready_services(run.trace()).len() >= expected {
            Readiness::Ready
        } else if run.finished().is_some() {
            Readiness::Finished
        } else {
            Readiness::TimedOut
        }
    }

    pub fn acquire_ready<M: World>(
        &self,
        run: &mut seedbox_branch::Run<M>,
    ) -> Result<(Readiness, Option<ReadyMark>), seedbox_branch::Error<M::Error>> {
        self.acquire_ready_within(run, self.ready_timeout)
    }

    /// Wait for this run's services and take its `ready` mark without advancing
    /// past `horizon`.
    ///
    /// A saved finding has to be judged at `horizon`: waiting past it for a
    /// slower or stuck world would leave [`Self::observe`] unable to judge the
    /// run at all. Whenever readiness arrives before `horizon`, the wait uses
    /// the same [`crate::READY_STRIDE`] schedule as [`Self::acquire_ready`].
    pub fn acquire_ready_before<M: World>(
        &self,
        run: &mut seedbox_branch::Run<M>,
        horizon: Timestamp,
    ) -> Result<(Readiness, Option<ReadyMark>), seedbox_branch::Error<M::Error>> {
        let remaining =
            Duration::from_nanos(horizon.as_nanos().saturating_sub(run.now().as_nanos()));
        self.acquire_ready_within(run, self.ready_timeout.min(remaining))
    }

    fn acquire_ready_within<M: World>(
        &self,
        run: &mut seedbox_branch::Run<M>,
        timeout: Duration,
    ) -> Result<(Readiness, Option<ReadyMark>), seedbox_branch::Error<M::Error>> {
        let readiness = crate::wait_ready(run, timeout)?;
        let mark = if self.needs_ready_mark() && readiness == Readiness::Ready {
            Some(ReadyMark::capture(run)?)
        } else {
            None
        };
        Ok((readiness, mark))
    }

    /// Take this world's `ready` mark from boot and then advance to `anchor_at`.
    ///
    /// `Some` mark means the world was ready at or before the anchor, so every
    /// branch restored from a checkpoint taken here shares that mark and
    /// measures the same window a cold replay would. `None` means the anchor
    /// falls inside the world's startup: there is nothing to share, and the
    /// caller has to evaluate from boot instead of restoring. The wait itself
    /// always runs with the full timeout and the full polling schedule, because
    /// clipping it to the anchor is another way to land on a different
    /// measurement point.
    pub fn anchor_ready_mark<M: World>(
        &self,
        run: &mut seedbox_branch::Run<M>,
        anchor_at: Timestamp,
    ) -> Result<(Readiness, Option<ReadyMark>), seedbox_branch::Error<M::Error>> {
        self.anchor_ready_mark_within(run, anchor_at, self.ready_timeout)
    }

    /// Like [`Self::anchor_ready_mark`], capping the readiness wait at
    /// `horizon` without clipping it to `anchor_at` when `anchor_at < horizon`.
    pub fn anchor_ready_mark_before<M: World>(
        &self,
        run: &mut seedbox_branch::Run<M>,
        anchor_at: Timestamp,
        horizon: Timestamp,
    ) -> Result<(Readiness, Option<ReadyMark>), seedbox_branch::Error<M::Error>> {
        let remaining =
            Duration::from_nanos(horizon.as_nanos().saturating_sub(run.now().as_nanos()));
        self.anchor_ready_mark_within(
            run,
            anchor_at.min(horizon),
            self.ready_timeout.min(remaining),
        )
    }

    fn anchor_ready_mark_within<M: World>(
        &self,
        run: &mut seedbox_branch::Run<M>,
        anchor_at: Timestamp,
        timeout: Duration,
    ) -> Result<(Readiness, Option<ReadyMark>), seedbox_branch::Error<M::Error>> {
        if !self.needs_ready_mark() {
            // Nothing here is measured against readiness, so nothing waits for
            // it: the run goes straight to the anchor, and the readiness
            // reported is simply how far this prefix got.
            if run.finished().is_none() && run.now() < anchor_at {
                let _ = run.advance(anchor_at)?;
            }
            return Ok((self.readiness_so_far(run), None));
        }
        let (readiness, mark) = self.acquire_ready_within(run, timeout)?;
        if run.finished().is_none() && run.now() < anchor_at {
            let _ = run.advance(anchor_at)?;
        }
        Ok((readiness, mark))
    }

    /// Take `run` to the point a finding was observed at — advance to its
    /// horizon, then invoke the finish-break judge only where the search
    /// invoked one — and evaluate it there.
    ///
    /// Every tool that evaluates a saved finding goes through here, so none of
    /// them can quietly ask the question somewhere else. It never acquires a
    /// `ready` mark: the measurement boundary belongs to the world this run
    /// came from, and whatever the caller did or did not establish at boot is
    /// what the evaluation is judged with — missing, it is undecided.
    pub fn observe<M: World>(
        &self,
        run: &mut seedbox_branch::Run<M>,
        observation: Observation,
    ) -> Result<Evaluation, seedbox_branch::Error<M::Error>> {
        let (evaluation, _) = self.observe_all(run, observation)?;
        Ok(evaluation)
    }

    /// Like [`Self::observe`], also returning **all** distinct failures
    /// detected at `observation` so signature-targeted shrinking and replay can
    /// match a specific finding even when another bug also fired on the trace.
    pub fn observe_all<M: World>(
        &self,
        run: &mut seedbox_branch::Run<M>,
        observation: Observation,
    ) -> Result<(Evaluation, Vec<Failure>), seedbox_branch::Error<M::Error>> {
        // A run that already stands past the horizon it has to be judged at
        // cannot be judged there. Extending the horizon instead answers a
        // different question: the saved finding was observed at that point, and
        // so are the runtime oracles' measurements.
        if run.now() > observation.until {
            return Err(seedbox_branch::Error::Held(format!(
                "evaluation starts at {}ns, past the {}ns horizon it has to be judged at",
                run.now().as_nanos(),
                observation.until.as_nanos()
            )));
        }
        if run.finished().is_none() && run.now() < observation.until {
            let _ = run.advance(observation.until)?;
        }
        if observation.judged {
            let _ = self.judge_unfinished(run)?;
        }
        let (failures, coverage) =
            self.detect_all_with_ready(run, observation, self.ready.as_ref())?;
        let failure = failures.first().cloned();
        Ok((
            Evaluation {
                completed: crate::search::finished_cleanly(run),
                failure,
                coverage,
                ran_to: run.now(),
                allowance_used: Duration::ZERO,
            },
            failures,
        ))
    }

    /// Evaluate at the saved horizon and then, only if that left the run still
    /// going with nothing decided, let it run on for `allowance` of simulated
    /// time to see whether it concludes.
    ///
    /// The saved horizon is what decides whether the saved finding recurred:
    /// the runtime oracles measure the window they were saved with, and the
    /// allowance never re-measures them — a busy fraction is not diluted by a
    /// longer denominator. The allowance delivers no further inputs either, so
    /// it adds no experiment; it only answers "did this world finish cleanly,
    /// just later than the finding did".
    pub fn observe_to_completion<M: World>(
        &self,
        run: &mut seedbox_branch::Run<M>,
        observation: Observation,
        allowance: Duration,
    ) -> Result<Evaluation, seedbox_branch::Error<M::Error>> {
        let mut evaluation = self.observe(run, observation)?;
        if allowance.is_zero() || evaluation.failure.is_some() || evaluation.completed {
            return Ok(evaluation);
        }
        if run.finished().is_some() {
            // Finished, but not cleanly: that is its own verdict.
            return Ok(evaluation);
        }
        // No further injections: whatever the experiment scheduled beyond the
        // horizon is not part of this question.
        run.replace_pending(Vec::new())?;
        let until = crate::add_duration(observation.until, allowance);
        let _ = run.advance(until)?;
        // The judge has already been invoked at the horizon; asking again
        // reuses its input keys, which the branch API rejects. The allowance is
        // the time the run gets to conclude on its own.
        //
        // The horizon evaluation stands: this detection can only add a finding.
        // It is the same path every other verdict goes through, so the panic,
        // the nonzero exit and the broken property a candidate shows inside the
        // execution that certifies it are all seen, and a rate comparison that
        // crosses its threshold here is reported too — over this run's own
        // window, never replacing what the horizon measured.
        let late = Observation {
            until: run.now(),
            judged: observation.judged,
        };
        //
        // The coverage that counts is the horizon's, which the saved finding was
        // compared under; what this longer window could or could not compare
        // does not change that.
        let (failure, _late_coverage) = self.detect_with_ready(run, late, self.ready.as_ref())?;
        // A failure first seen here is recorded where it was observed, so a
        // reproducer built from it cannot carry a horizon before its failure.
        evaluation.failure = failure;
        evaluation.completed = crate::search::finished_cleanly(run);
        evaluation.allowance_used = Duration::from_nanos(
            run.now()
                .as_nanos()
                .saturating_sub(observation.until.as_nanos()),
        );
        evaluation.ran_to = run.now();
        Ok(evaluation)
    }
}

/// One evaluation of one world: what failed, what could be measured, and
/// whether the run reached a verdict of its own.
#[derive(Clone, Debug)]
pub struct Evaluation {
    pub failure: Option<Failure>,
    /// What the enabled checks could and could not measure here.
    pub coverage: Coverage,
    /// The run reached a clean program exit.
    pub completed: bool,
    /// Where the evaluation actually stopped.
    pub ran_to: Timestamp,
    /// How much of a completion allowance it used past the saved horizon.
    pub allowance_used: Duration,
}

impl Evaluation {
    /// Whether this evaluation reached a verdict: either something failed, or
    /// the run completed cleanly with every required measurement made.
    pub fn decided(&self) -> bool {
        self.failure.is_some() || (self.completed && self.coverage.complete())
    }

    /// What stopped this evaluation from reaching a verdict, if anything.
    pub fn undecided_because(&self) -> Option<String> {
        if self.decided() {
            return None;
        }
        if let Some(gap) = self.coverage.gap() {
            return Some(gap);
        }
        Some(format!(
            "the run had not concluded at {:.3}s",
            self.ran_to.as_nanos() as f64 / 1e9
        ))
    }
}

/// Complete, deterministically replayable reproducer file.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Reproducer {
    pub version: u32,
    pub seed: u64,
    pub torn_writes: bool,
    /// Simulated time the run had been advanced to when the finding was
    /// observed, before any judge. Every tool runs this reproducer to exactly
    /// here.
    pub until_ns: u64,
    /// Whether the finish-break judge was invoked at that horizon. A finding
    /// seen before the judge ran must not be replayed with one: judging runs
    /// the world on, which moves every runtime oracle's measurement window.
    pub judge_invoked: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finish_break: Option<String>,
    /// Settle and patience the finish-break judge was given when the finding
    /// was made, so a replay waits exactly as long for the same verdict.
    pub judge_settle_ns: u64,
    pub judge_patience_ns: u64,
    /// How long a replay waits for this world's services before it gives up,
    /// which is where its measurement boundary falls.
    pub ready_timeout_ns: u64,
    /// Runtime oracles that judged the finding, and the clean control they
    /// measured against. Without these a finding made by a runtime oracle
    /// cannot be re-judged, and `replay` would contradict the search.
    pub oracles: GeneralOracleConfig,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub baseline: Option<CleanBaseline>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure_at_ns: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure_kind: Option<FailureKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub triage: Option<FailureTriage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    pub inputs: Vec<SavedInput>,
    #[serde(default)]
    pub oracle_tail: Vec<String>,
    #[serde(default)]
    pub service_alerts: Vec<String>,
}

impl Reproducer {
    pub const CURRENT_VERSION: u32 = 5;

    pub fn from_failure(
        seed: u64,
        torn_writes: bool,
        judging: &Judging,
        service_names: &[String],
        failure: &Failure,
    ) -> Result<Self, String> {
        let raw_inputs: Vec<_> = failure
            .program
            .delivered()
            .iter()
            .chain(failure.program.pending())
            .filter(|input| !crate::is_judge_input(input))
            .collect();
        let mut inputs = Vec::with_capacity(raw_inputs.len());
        for inp in raw_inputs {
            inputs.push(SavedInput::from_input(inp, service_names)?);
        }
        // The horizon is where this finding was actually observed, not a window
        // derived from its timestamp: an input still pending at that horizon
        // stays in the program without the horizon being stretched to deliver
        // it, exactly as in the run that found the failure.
        Ok(Self {
            version: Self::CURRENT_VERSION,
            seed,
            torn_writes,
            until_ns: failure.observed.until.as_nanos(),
            judge_invoked: failure.observed.judged,
            finish_break: judging.finish_break.clone(),
            judge_settle_ns: nanos(judging.settle),
            judge_patience_ns: nanos(judging.patience),
            ready_timeout_ns: nanos(judging.ready_timeout),
            oracles: judging.oracles.clone(),
            baseline: judging.baseline.clone(),
            failure_at_ns: Some(failure.at.as_nanos()),
            failure_kind: Some(failure.kind.clone()),
            triage: Some(triage_failure(failure)),
            detail: Some(failure.detail.clone()),
            inputs,
            oracle_tail: failure.oracle_tail.clone(),
            service_alerts: failure.service_alerts.clone(),
        })
    }

    /// How this finding was judged, for the tool that replays it.
    pub fn judging(&self) -> Judging {
        Judging {
            finish_break: self.finish_break.clone(),
            settle: Duration::from_nanos(self.judge_settle_ns),
            patience: Duration::from_nanos(self.judge_patience_ns),
            oracles: self.oracles.clone(),
            baseline: self.baseline.clone(),
            // Measured on the boot this reproducer is replayed into, never
            // carried over from the run that found the failure.
            ready: None,
            ready_timeout: Duration::from_nanos(self.ready_timeout_ns),
        }
    }

    /// Whether `candidate` is the finding this reproducer was saved for.
    pub fn matches(&self, candidate: &Failure) -> bool {
        match &self.failure_kind {
            Some(kind) => crate::matches_saved_failure(
                candidate,
                kind,
                self.triage.as_ref().and_then(|t| t.oracle_tag.as_deref()),
            ),
            None => true,
        }
    }

    /// Where this finding was observed, which is where every tool evaluates it.
    pub fn observation(&self) -> Observation {
        Observation {
            until: self.until(),
            judged: self.judge_invoked,
        }
    }

    /// The horizon every tool runs this reproducer to.
    pub fn until(&self) -> Timestamp {
        Timestamp::from_nanos(self.until_ns)
    }

    pub fn to_program(&self, service_names: &[String]) -> Result<Program, String> {
        let mut list = Vec::with_capacity(self.inputs.len());
        for saved in &self.inputs {
            list.push(saved.into_input(service_names)?);
        }
        list.sort_by_key(|i| i.at);
        Program::new(list).map_err(|e| format!("build replay program: {e}"))
    }

    /// Encode exactly as a saved file is encoded.
    pub fn to_json(&self) -> Result<String, String> {
        serde_json::to_string_pretty(self).map_err(|e| format!("serialize reproducer: {e}"))
    }

    /// Decode exactly as a saved file is decoded, `origin` naming the source in
    /// any error.
    pub fn from_json(text: &str, origin: &str) -> Result<Self, String> {
        let header: VersionHeader = serde_json::from_str(text)
            .map_err(|e| format!("{origin}: not a reproducer document: {e}"))?;
        if header.version != Self::CURRENT_VERSION {
            return Err(format!(
                "{origin}: reproducer version {} is not version {}; re-run the search to produce one",
                header.version,
                Self::CURRENT_VERSION
            ));
        }
        let repro: Self = serde_json::from_str(text).map_err(|e| format!("parse {origin}: {e}"))?;
        if repro.judge_invoked && repro.finish_break.is_none() {
            return Err(format!(
                "{origin}: the finding was judged at a finish breakpoint, but `finish_break` does \
                 not name one"
            ));
        }
        Ok(repro)
    }

    /// Encode and decode this reproducer the way a saved file is, so a
    /// verification can only pass on a document every reproducer tool can read
    /// back and resolve.
    pub fn round_trip(&self) -> Result<Self, String> {
        Self::from_json(&self.to_json()?, "reproducer")
    }

    pub fn write_json(&self, path: &Path) -> Result<(), String> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent).map_err(|e| format!("create repro dir: {e}"))?;
            }
        }
        fs::write(path, self.to_json()?).map_err(|e| format!("write {}: {e}", path.display()))
    }

    pub fn read_json(path: &Path) -> Result<Self, String> {
        let raw = fs::read_to_string(path).map_err(|e| format!("read {}: {e}", path.display()))?;
        Self::from_json(&raw, &path.display().to_string())
    }
}

/// Just the version of a reproducer document, read before the rest of it so a
/// file from another version is refused by version rather than by whichever
/// field happened to be missing.
#[derive(Deserialize)]
struct VersionHeader {
    version: u32,
}

/// Durations are stored in nanoseconds so a sub-millisecond settle survives the
/// file instead of becoming zero.
fn nanos(duration: Duration) -> u64 {
    u64::try_from(duration.as_nanos()).unwrap_or(u64::MAX)
}

/// Parameter axis for [`mutate_for_sweep`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SweepParam {
    /// Shift every input of the fault `fault_index` belongs to by signed milliseconds (`delta_ms`).
    OffsetMs,
    /// Set duration (`end - start`) of `fault_index` to `value_ms` (milliseconds).
    DurationMs,
    /// Set `DeviceFault::DiskLatency.latency_ns` (and `jitter_ns = latency/2`) on `fault_index` to `value_ms`.
    LatencyMs,
}

impl SweepParam {
    pub fn parse(text: &str) -> Result<Self, String> {
        match text.trim().to_ascii_lowercase().as_str() {
            "offset" | "offset-ms" | "offset_ms" => Ok(Self::OffsetMs),
            "duration" | "duration-ms" | "duration_ms" | "hold" => Ok(Self::DurationMs),
            "latency" | "latency-ms" | "latency_ms" => Ok(Self::LatencyMs),
            other => Err(format!(
                "unknown sweep parameter `{other}` (expected offset, duration, or latency)"
            )),
        }
    }
}

/// The input that ends the one at `start_idx`, paired as the shrinker pairs
/// them: the heal of its handle, the lifecycle action that undoes it on the
/// same target, or its `-start`/`-end` key.
fn find_saved_partner(inputs: &[SavedInput], start_idx: usize) -> Option<usize> {
    let first = &inputs[start_idx];
    let handle = match &first.what {
        SavedWhat::Partition { handle, .. }
        | SavedWhat::Shape { handle, .. }
        | SavedWhat::DropConnection { handle, .. }
        | SavedWhat::Throttle { handle, .. }
        | SavedWhat::Drift { handle, .. }
        | SavedWhat::StepRealtime { handle, .. }
        | SavedWhat::DeviceFault { handle, .. } => handle.as_deref(),
        _ => None,
    };
    let undoes = |next: &SavedWhat| match (&first.what, next) {
        (_, SavedWhat::HealHandle { handle: healed }) => handle == Some(healed.as_str()),
        (SavedWhat::Crash { target: a }, SavedWhat::Reboot { target: b })
        | (SavedWhat::Pause { target: a }, SavedWhat::Resume { target: b })
        | (SavedWhat::Stop { target: a, .. }, SavedWhat::Restart { target: b, .. })
        | (SavedWhat::PauseProcess { target: a, .. }, SavedWhat::ResumeProcess { target: b, .. }) => {
            a == b
        }
        _ => false,
    };
    let after = start_idx + 1;
    if let Some(found) = inputs[after..].iter().position(|next| undoes(&next.what)) {
        return Some(after + found);
    }
    let expected = format!("{}-end", first.key.strip_suffix("-start")?);
    let found = inputs[after..]
        .iter()
        .position(|next| next.key == expected)?;
    Some(after + found)
}

/// The fault an input belongs to, from the keys [`crate::faults`] gives a
/// fault's inputs: `<id>-start`, `<id>-end`, and `<id>-m1`, `<id>-m1s` or
/// `<id>-m1e` for the steps between them.
fn fault_id(key: &str) -> Option<&str> {
    let (id, step) = key.rsplit_once('-')?;
    let middle = step.strip_prefix('m').is_some_and(|step| {
        let digits = step.strip_suffix(['s', 'e']).unwrap_or(step);
        !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit())
    });
    (step == "start" || step == "end" || middle).then_some(id)
}

/// Every input of the fault the one at `idx` belongs to, itself included. A
/// crash during recovery or a structured crash is more than a start and an end,
/// and moving only those two leaves its other crashes where they were.
fn whole_fault(inputs: &[SavedInput], idx: usize) -> Vec<usize> {
    let id = fault_id(&inputs[idx].key);
    let partner = find_saved_partner(inputs, idx);
    (0..inputs.len())
        .filter(|&i| {
            i == idx || Some(i) == partner || (id.is_some() && fault_id(&inputs[i].key) == id)
        })
        .collect()
}

/// Update a fault's duration while keeping multi-step faults ordered and
/// coherent:
/// - Adjacent start/partner pairs (ordinary 2-input faults, each crash/reboot
///   pair in `CrashRecovery` or `CrashRecoveryDiskSpan`, the inner crash/reboot
///   of `CrashDiskSpan`, or any burst of `PctPreempt`) move `partner` to
///   `start + dur_ns` and shift every later step of the same fault by the same
///   signed delta so recovery windows, trailing heals, and subsequent bursts
///   stay intact.
/// - Wrapper pairs with interior steps strictly between `start` and `partner`
///   (such as `CrashDiskSpan`'s or `CrashRecoveryDiskSpan`'s outer `DeviceFault`
///   and `HealHandle`) keep the first interior step anchored right after `start`,
///   place the last interior step at `(start + dur_ns).max(first + 1ms)` (scaling
///   any intermediate steps proportionally while preserving strict order), and
///   place `partner` right after the last interior step.
fn set_fault_duration(inputs: &mut [SavedInput], fault_idx: usize, partner: usize, dur_ns: u64) {
    let t_start = inputs[fault_idx].at_ns;
    let old_end = inputs[partner].at_ns;
    let mut members = whole_fault(inputs, fault_idx);
    members.sort_by_key(|&i| (inputs[i].at_ns, i));
    let Some(pos_start) = members.iter().position(|&i| i == fault_idx) else {
        inputs[partner].at_ns = t_start.saturating_add(dur_ns);
        return;
    };
    let Some(pos_end) = members.iter().position(|&i| i == partner) else {
        inputs[partner].at_ns = t_start.saturating_add(dur_ns);
        return;
    };
    if pos_end <= pos_start {
        inputs[partner].at_ns = t_start.saturating_add(dur_ns);
        return;
    }

    let interior = &members[pos_start + 1..pos_end];
    let trailing = &members[pos_end + 1..];

    let new_end = if interior.is_empty() {
        t_start.saturating_add(dur_ns)
    } else if interior.len() == 1 {
        let t_first = inputs[interior[0]].at_ns;
        t_start
            .saturating_add(dur_ns)
            .max(t_first.saturating_add(1))
    } else {
        let first_in = interior[0];
        let last_in = *interior.last().unwrap();
        let t_first = inputs[first_in].at_ns;
        let old_last = inputs[last_in].at_ns;
        let min_span = (interior.len() as u64 - 1).max(1_000_000);
        let new_last = t_start
            .saturating_add(dur_ns)
            .max(t_first.saturating_add(min_span));
        let old_span = old_last.saturating_sub(t_first);
        let new_span = new_last.saturating_sub(t_first);
        let mut prev_t = t_first;
        for (offset, &mid_idx) in interior[1..interior.len() - 1].iter().enumerate() {
            let step_no = (offset + 1) as u64;
            let remaining = (interior.len() - 1 - (offset + 1)) as u64;
            let scaled = if old_span > 0 {
                let rel = u128::from(inputs[mid_idx].at_ns.saturating_sub(t_first));
                ((rel * u128::from(new_span)) / u128::from(old_span)) as u64
            } else {
                step_no.saturating_mul(new_span / (interior.len() as u64 - 1))
            };
            let t = t_first
                .saturating_add(scaled)
                .max(prev_t.saturating_add(1))
                .min(new_last.saturating_sub(remaining));
            inputs[mid_idx].at_ns = t;
            prev_t = t;
        }
        inputs[last_in].at_ns = new_last;
        let heal_tail = old_end.saturating_sub(old_last).max(1);
        new_last.saturating_add(heal_tail)
    };

    inputs[partner].at_ns = new_end;
    for &k in trailing {
        let after = inputs[k].at_ns.saturating_sub(old_end);
        inputs[k].at_ns = new_end.saturating_add(after);
    }
}

/// Produce a mutated copy of `base` for a single sweep point `value` (ms, signed for `OffsetMs`).
pub fn mutate_for_sweep(
    base: &Reproducer,
    param: SweepParam,
    fault_idx: usize,
    value_ms: i64,
) -> Result<Reproducer, String> {
    if base.inputs.is_empty() && matches!(param, SweepParam::OffsetMs) && value_ms == 0 {
        // Nothing to shift: an offset of zero is the saved program itself, and
        // it is the one point a reproducer with no fault inputs can still be
        // evaluated at.
        return Ok(base.clone());
    }
    if fault_idx >= base.inputs.len() {
        return Err(format!(
            "fault_idx {fault_idx} out of range ({} inputs)",
            base.inputs.len()
        ));
    }
    let mut copy = base.clone();
    let partner = find_saved_partner(&copy.inputs, fault_idx);
    match param {
        SweepParam::OffsetMs => {
            let delta_ns = value_ms.saturating_mul(1_000_000);
            let shift = |t: u64| -> u64 {
                if delta_ns >= 0 {
                    t.saturating_add(delta_ns as u64)
                } else {
                    t.saturating_sub(delta_ns.unsigned_abs())
                }
            };
            for i in whole_fault(&copy.inputs, fault_idx) {
                copy.inputs[i].at_ns = shift(copy.inputs[i].at_ns);
            }
        }
        SweepParam::DurationMs => {
            if value_ms < 1 {
                return Err("duration sweep value must be >= 1ms".into());
            }
            let Some(j) = partner else {
                return Err(format!(
                    "input #{fault_idx} (`{}`) has no paired recovery input for duration sweep",
                    copy.inputs[fault_idx].key
                ));
            };
            let dur_ns = (value_ms as u64).saturating_mul(1_000_000);
            set_fault_duration(&mut copy.inputs, fault_idx, j, dur_ns);
        }
        SweepParam::LatencyMs => {
            if value_ms < 1 {
                return Err("latency sweep value must be >= 1ms".into());
            }
            let latency_ns = (value_ms as u64).saturating_mul(1_000_000);
            match &mut copy.inputs[fault_idx].what {
                SavedWhat::DeviceFault {
                    fault:
                        DeviceFault::DiskLatency {
                            latency_ns: l,
                            jitter_ns: j,
                            ..
                        },
                    ..
                } => {
                    *l = latency_ns;
                    *j = latency_ns / 2;
                }
                SavedWhat::Shape { policy, .. } => {
                    policy.latency_ns = latency_ns;
                    policy.jitter_ns = latency_ns / 3;
                }
                other => {
                    return Err(format!(
                        "input #{fault_idx} is not DiskLatency or Shape ({other:?})"
                    ));
                }
            }
        }
    }
    copy.inputs.sort_by_key(|i| i.at_ns);
    Ok(copy)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::general_oracles::MachineCounters;
    use seedbox_engine_protocol::control::DiskOp;

    #[test]
    fn reproducer_round_trips_actions_and_sweeps() {
        let services = vec!["n1".to_owned(), "n2".to_owned(), "n3".to_owned()];
        let h = FaultHandle::named("h-s3").unwrap();
        let inputs = [
            Input {
                at: Timestamp::from_nanos(1_909_000_000),
                key: InputKey::new("s3-start").unwrap(),
                what: What::Action {
                    action: Action::DeviceFault {
                        target: Target::Name("n2".into()),
                        fault: DeviceFault::DiskLatency {
                            op: DiskOp::Any,
                            latency_ns: 75_000_000,
                            jitter_ns: 37_500_000,
                        },
                    },
                    handle: Some(h.clone()),
                },
            },
            Input::action(
                Timestamp::from_nanos(2_501_000_000),
                InputKey::new("s3-end").unwrap(),
                Action::Heal(HealTarget::Handle(h)),
            ),
        ];
        let saved: Vec<SavedInput> = inputs
            .iter()
            .map(|i| SavedInput::from_input(i, &services).unwrap())
            .collect();
        let repro = Reproducer {
            version: Reproducer::CURRENT_VERSION,
            seed: 1,
            torn_writes: false,
            until_ns: 24_000_000_000,
            finish_break: None,
            judge_invoked: false,
            judge_settle_ns: 200_000_000,
            judge_patience_ns: 5_000_000_000,
            ready_timeout_ns: 15_000_000_000,
            oracles: GeneralOracleConfig::default(),
            baseline: None,
            failure_at_ns: Some(22_450_000_000),
            failure_kind: Some(FailureKind::OracleFailed { code: 1 }),
            triage: None,
            detail: Some("test".into()),
            inputs: saved,
            oracle_tail: vec![],
            service_alerts: vec![],
        };
        let json = serde_json::to_string(&repro).unwrap();
        let parsed: Reproducer = serde_json::from_str(&json).unwrap();
        let prog = parsed.to_program(&services).unwrap();
        assert_eq!(prog.pending().len(), 2);

        let swept_lat = mutate_for_sweep(&parsed, SweepParam::LatencyMs, 0, 25).unwrap();
        assert!(matches!(
            swept_lat.inputs[0].what,
            SavedWhat::DeviceFault {
                fault: DeviceFault::DiskLatency {
                    latency_ns: 25_000_000,
                    jitter_ns: 12_500_000,
                    ..
                },
                ..
            }
        ));
        let swept_off = mutate_for_sweep(&parsed, SweepParam::OffsetMs, 0, -50).unwrap();
        assert_eq!(swept_off.inputs[0].at_ns, 1_859_000_000);
        assert_eq!(swept_off.inputs[1].at_ns, 2_451_000_000);
        let swept_dur = mutate_for_sweep(&parsed, SweepParam::DurationMs, 0, 200).unwrap();
        assert_eq!(swept_dur.inputs[1].at_ns, 2_109_000_000);
    }

    /// An offset asks what the same fault does a little earlier or later, so
    /// every input of it moves: with a crash left behind, each neighbouring
    /// point of a verify-fix crashes the node at the saved time again, and a
    /// candidate that only moved the race reads as fixed.
    #[test]
    fn an_offset_moves_every_input_of_the_fault() {
        use crate::faults::{build_fault, FaultKind};

        let services = vec!["n1".to_owned(), "n2".to_owned()];
        let saved = |inputs: Vec<Input>| Reproducer {
            inputs: inputs
                .iter()
                .map(|i| SavedInput::from_input(i, &services).unwrap())
                .collect(),
            ..Reproducer::from_failure(
                1,
                false,
                &Judging::default(),
                &services,
                &Failure {
                    at: Timestamp::from_nanos(1),
                    kind: FailureKind::OracleFailed { code: 1 },
                    program: Program::default(),
                    detail: String::new(),
                    oracle_tail: Vec::new(),
                    service_alerts: Vec::new(),
                    oracle_class: None,
                    observed: Observation::at(Timestamp::from_nanos(1)),
                },
            )
            .unwrap()
        };
        let times = |r: &Reproducer| -> std::collections::BTreeMap<String, u64> {
            r.inputs.iter().map(|i| (i.key.clone(), i.at_ns)).collect()
        };
        let build = |kind, id: &str, seed| {
            build_fault(
                kind,
                MachineId::ORACLE,
                &[],
                Timestamp::from_nanos(1_000_000_000),
                Duration::from_millis(500),
                id,
                &mut crate::Rng::new(seed),
            )
            .unwrap()
            .into_inputs()
        };
        for kind in [
            FaultKind::Crash,
            FaultKind::CrashRecovery,
            FaultKind::PctPreempt,
        ] {
            for seed in 0..20 {
                let fault = build(kind, "c1-0", seed);
                let count = fault.len();
                let mut inputs = fault;
                // Another fault stays where it is.
                inputs.extend(build(FaultKind::Pause, "c1-1", seed));
                let base = saved(inputs);
                for idx in 0..count {
                    for offset in [-50i64, 50] {
                        let moved =
                            mutate_for_sweep(&base, SweepParam::OffsetMs, idx, offset).unwrap();
                        let (before, after) = (times(&base), times(&moved));
                        for (key, at) in &before {
                            let by = if key.starts_with("c1-0") { offset } else { 0 };
                            let expected = at.checked_add_signed(by * 1_000_000).unwrap();
                            assert_eq!(after[key], expected, "{kind:?} #{idx} {offset}: {key}");
                        }
                    }
                }
            }
        }

        // What shrinking a crash during recovery to its first crash leaves: a
        // start whose recovery is not called `-end`.
        let mut pair = build(FaultKind::CrashRecovery, "s3", 1);
        pair.truncate(2);
        let pair = saved(pair);
        let down = mutate_for_sweep(&pair, SweepParam::DurationMs, 0, 30).unwrap();
        assert_eq!(down.inputs[1].at_ns - down.inputs[0].at_ns, 30_000_000);
    }

    #[test]
    fn duration_sweep_preserves_multistep_fault_ordering() {
        use crate::faults::{
            build_crash_disk_span, build_crash_recovery_disk_span, build_fault, FaultKind,
        };
        use seedbox_driver::pv::CrashDiskMode;

        let services = vec!["n1".to_owned(), "n2".to_owned()];
        let target = MachineId::at(1);
        let t0 = Timestamp::from_nanos(1_000_000_000);
        let saved = |inputs: Vec<Input>| Reproducer {
            inputs: inputs
                .iter()
                .map(|i| SavedInput::from_input(i, &services).unwrap())
                .collect(),
            ..Reproducer::from_failure(
                1,
                false,
                &Judging::default(),
                &services,
                &Failure {
                    at: Timestamp::from_nanos(1),
                    kind: FailureKind::OracleFailed { code: 1 },
                    program: Program::default(),
                    detail: String::new(),
                    oracle_tail: Vec::new(),
                    service_alerts: Vec::new(),
                    oracle_class: None,
                    observed: Observation::at(Timestamp::from_nanos(1)),
                },
            )
            .unwrap()
        };

        // 1. CrashRecovery: Crash -> Reboot -> Crash -> Reboot stays strictly ordered
        // when extending or shortening the first crash's duration, and sibling faults
        // stay untouched.
        let mut cr_inputs = build_fault(
            FaultKind::CrashRecovery,
            target,
            &[],
            t0,
            Duration::from_millis(500),
            "cr0",
            &mut crate::Rng::new(7),
        )
        .unwrap()
        .into_inputs();
        let sibling = build_fault(
            FaultKind::Pause,
            MachineId::at(2),
            &[],
            Timestamp::from_nanos(5_000_000_000),
            Duration::from_millis(200),
            "sib",
            &mut crate::Rng::new(1),
        )
        .unwrap()
        .into_inputs();
        cr_inputs.extend(sibling);
        let cr_base = saved(cr_inputs);
        let orig_boot_window = cr_base.inputs[2].at_ns - cr_base.inputs[1].at_ns;
        let orig_second_down = cr_base.inputs[3].at_ns - cr_base.inputs[2].at_ns;

        for dur_ms in [10i64, 500, 1500] {
            let swept = mutate_for_sweep(&cr_base, SweepParam::DurationMs, 0, dur_ms).unwrap();
            let cr: Vec<&SavedInput> = swept
                .inputs
                .iter()
                .filter(|i| i.key.starts_with("cr0-"))
                .collect();
            assert_eq!(cr.len(), 4);
            assert!(matches!(cr[0].what, SavedWhat::Crash { .. }));
            assert!(matches!(cr[1].what, SavedWhat::Reboot { .. }));
            assert!(matches!(cr[2].what, SavedWhat::Crash { .. }));
            assert!(matches!(cr[3].what, SavedWhat::Reboot { .. }));
            assert_eq!(cr[1].at_ns - cr[0].at_ns, (dur_ms as u64) * 1_000_000);
            assert_eq!(cr[2].at_ns - cr[1].at_ns, orig_boot_window);
            assert_eq!(cr[3].at_ns - cr[2].at_ns, orig_second_down);
            // Sibling fault did not move.
            let sib: Vec<&SavedInput> = swept
                .inputs
                .iter()
                .filter(|i| i.key.starts_with("sib-"))
                .collect();
            assert_eq!(sib[0].at_ns, 5_000_000_000);
            assert_eq!(sib[1].at_ns, 5_200_000_000);
        }

        // 2. CrashDiskSpan: DeviceFault -> Crash -> Reboot -> HealHandle stays ordered
        // whether sweeping idx=0 (DeviceFault wrapper) or idx=1 (inner Crash).
        let cd_base = saved(
            build_crash_disk_span(
                target,
                CrashDiskMode::PrefixPermille { permille: 500 },
                t0,
                Duration::from_millis(500),
                "cd0",
            )
            .unwrap()
            .into_inputs(),
        );
        for dur_ms in [1i64, 50, 1200] {
            let by_wrapper = mutate_for_sweep(&cd_base, SweepParam::DurationMs, 0, dur_ms).unwrap();
            assert!(matches!(
                by_wrapper.inputs[0].what,
                SavedWhat::DeviceFault { .. }
            ));
            assert!(matches!(by_wrapper.inputs[1].what, SavedWhat::Crash { .. }));
            assert!(matches!(
                by_wrapper.inputs[2].what,
                SavedWhat::Reboot { .. }
            ));
            assert!(matches!(
                by_wrapper.inputs[3].what,
                SavedWhat::HealHandle { .. }
            ));
            assert!(by_wrapper.inputs[0].at_ns < by_wrapper.inputs[1].at_ns);
            assert!(by_wrapper.inputs[1].at_ns < by_wrapper.inputs[2].at_ns);
            assert_eq!(by_wrapper.inputs[3].at_ns, by_wrapper.inputs[2].at_ns + 1);
            let expected_reboot = (t0.as_nanos() + (dur_ms as u64) * 1_000_000)
                .max(by_wrapper.inputs[1].at_ns + 1_000_000);
            assert_eq!(by_wrapper.inputs[2].at_ns, expected_reboot);

            let by_crash = mutate_for_sweep(&cd_base, SweepParam::DurationMs, 1, dur_ms).unwrap();
            assert!(matches!(
                by_crash.inputs[0].what,
                SavedWhat::DeviceFault { .. }
            ));
            assert!(matches!(by_crash.inputs[1].what, SavedWhat::Crash { .. }));
            assert!(matches!(by_crash.inputs[2].what, SavedWhat::Reboot { .. }));
            assert!(matches!(
                by_crash.inputs[3].what,
                SavedWhat::HealHandle { .. }
            ));
            assert_eq!(
                by_crash.inputs[2].at_ns - by_crash.inputs[1].at_ns,
                (dur_ms as u64) * 1_000_000
            );
            assert_eq!(by_crash.inputs[3].at_ns, by_crash.inputs[2].at_ns + 1);
        }

        // 3. CrashRecoveryDiskSpan: DeviceFault -> Crash1 -> Reboot1 -> Crash2 -> Reboot2 -> Heal
        // stays strictly ordered whether sweeping idx=0, idx=1, or idx=3.
        let crd_base = saved(
            build_crash_recovery_disk_span(
                target,
                CrashDiskMode::Tear4k { keep_upper: true },
                t0,
                Duration::from_millis(100),
                Duration::from_millis(50),
                "crd0",
            )
            .unwrap()
            .into_inputs(),
        );
        for idx in [0usize, 1, 3] {
            for dur_ms in [1i64, 50, 600] {
                let swept =
                    mutate_for_sweep(&crd_base, SweepParam::DurationMs, idx, dur_ms).unwrap();
                assert!(matches!(
                    swept.inputs[0].what,
                    SavedWhat::DeviceFault { .. }
                ));
                assert!(matches!(swept.inputs[1].what, SavedWhat::Crash { .. }));
                assert!(matches!(swept.inputs[2].what, SavedWhat::Reboot { .. }));
                assert!(matches!(swept.inputs[3].what, SavedWhat::Crash { .. }));
                assert!(matches!(swept.inputs[4].what, SavedWhat::Reboot { .. }));
                assert!(matches!(swept.inputs[5].what, SavedWhat::HealHandle { .. }));
                for pair in swept.inputs.windows(2) {
                    assert!(
                        pair[0].at_ns < pair[1].at_ns,
                        "idx={idx} dur_ms={dur_ms}: {} ({}) not before {} ({})",
                        pair[0].key,
                        pair[0].at_ns,
                        pair[1].key,
                        pair[1].at_ns
                    );
                }
                assert_eq!(swept.inputs[5].at_ns, swept.inputs[4].at_ns + 1);
            }
        }

        // 4. PctPreempt with multiple bursts: extending burst 0 shifts later bursts cleanly
        // so burst handles never overlap or invert.
        let pct_inputs = (0u64..100)
            .find_map(|seed| {
                let inputs = build_fault(
                    FaultKind::PctPreempt,
                    target,
                    &[],
                    t0,
                    Duration::from_millis(500),
                    "pct0",
                    &mut crate::Rng::new(seed),
                )
                .unwrap()
                .into_inputs();
                (inputs.len() >= 4).then_some(inputs)
            })
            .expect("some seed yields depth >= 2");
        let pct_base = saved(pct_inputs);
        let swept = mutate_for_sweep(&pct_base, SweepParam::DurationMs, 0, 250).unwrap();
        assert_eq!(swept.inputs[1].at_ns - swept.inputs[0].at_ns, 250_000_000);
        let (chunks, rem) = swept.inputs.as_chunks::<2>();
        assert!(rem.is_empty());
        for [start, end] in chunks {
            assert!(matches!(start.what, SavedWhat::DeviceFault { .. }));
            assert!(matches!(end.what, SavedWhat::HealHandle { .. }));
            assert!(start.at_ns < end.at_ns);
        }
        for pair in swept.inputs.windows(2) {
            assert!(pair[0].at_ns < pair[1].at_ns);
        }
    }

    /// A reproducer whose failure needed no faults at all still has one point
    /// worth evaluating: the program exactly as it was saved.
    #[test]
    fn an_offset_of_zero_is_the_saved_program_even_with_no_faults() {
        let failure = Failure {
            at: Timestamp::from_nanos(5_000),
            kind: FailureKind::OracleFailed { code: 1 },
            program: Program::default(),
            detail: "no faults needed".into(),
            oracle_tail: Vec::new(),
            service_alerts: Vec::new(),
            oracle_class: None,
            observed: Observation::at(Timestamp::from_nanos(9_000)),
        };
        let repro = Reproducer::from_failure(1, false, &Judging::default(), &[], &failure).unwrap();
        assert!(repro.inputs.is_empty());

        let unchanged = mutate_for_sweep(&repro, SweepParam::OffsetMs, 0, 0)
            .expect("the unchanged program is always evaluable");
        assert!(unchanged.inputs.is_empty());
        assert_eq!(unchanged.until_ns, repro.until_ns);
        // Shifting a fault that does not exist is still an error.
        assert!(mutate_for_sweep(&repro, SweepParam::OffsetMs, 0, 25).is_err());
    }

    #[test]
    fn saved_judging_survives_a_round_trip_and_a_stale_version_is_refused() {
        let judging = Judging {
            finish_break: Some("finish".into()),
            // Sub-millisecond durations have to survive the file, not round to
            // zero on the way in.
            settle: Duration::from_micros(500),
            patience: Duration::from_secs(9),
            oracles: GeneralOracleConfig::all(),
            // A populated control: without its counters and names surviving the
            // file, a replay cannot compare anything against it.
            baseline: Some(CleanBaseline {
                ready_at_ns: 1_000_000_000,
                duration_ns: 2_000_000_000,
                total_service_sent: 100,
                per_machine_names: vec!["oracle".into(), "n1".into(), "n2".into()],
                at_ready: MachineCounters {
                    sent: vec![5, 40, 30],
                    busy_ns: vec![0, 900_000_000, 800_000_000],
                    saturations: vec![0, 120, 90],
                },
                at_finish: MachineCounters {
                    sent: vec![9, 140, 30],
                    busy_ns: vec![0, 1_000_000_000, 800_000_000],
                    saturations: vec![0, 130, 90],
                },
            }),
            ready: None,
            ready_timeout: Duration::from_secs(9),
        };
        let failure = Failure {
            at: Timestamp::from_nanos(5_000),
            kind: FailureKind::BusySpin {
                machine: "n2".into(),
                busy_pct: 97,
                window_ms: 500,
            },
            program: Program::default(),
            detail: "busy".into(),
            oracle_tail: Vec::new(),
            service_alerts: Vec::new(),
            oracle_class: None,
            observed: Observation {
                until: Timestamp::from_nanos(9_000),
                judged: true,
            },
        };
        let repro = Reproducer::from_failure(7, true, &judging, &[], &failure).unwrap();
        // The saved horizon is the one the finding was observed at, and the
        // judge is only re-invoked where the search invoked it.
        assert_eq!(repro.until_ns, 9_000);
        assert!(repro.judge_invoked);
        let parsed = repro.round_trip().unwrap();
        assert_eq!(parsed.observation(), failure.observed);
        let back = parsed.judging();
        assert_eq!(back.finish_break.as_deref(), Some("finish"));
        assert_eq!(back.settle, Duration::from_micros(500));
        assert_eq!(back.patience, Duration::from_secs(9));
        assert_eq!(back.oracles, GeneralOracleConfig::all());
        assert_eq!(back, judging);
        // The measurements the replay actually makes from it, not just its
        // duration: lost counters would leave every comparison reading zero.
        let base = back.baseline.expect("the control survives");
        assert_eq!(base.per_machine_names[1], "n1");
        assert_eq!(base.busy_ns_since_ready(1), 100_000_000);
        assert!((base.busy_fraction(1) - 0.05).abs() < 1e-9);
        assert_eq!(base.sent_since_ready(1), 100);
        assert_eq!(base.sent_since_ready(2), 0);
        assert_eq!(base.total_service_sent, 100);

        // An edited file that lost what judged the finding is refused, rather
        // than replayed without it and reported as no longer reproducing.
        let text = repro.to_json().unwrap();
        for (from, to, expected) in [
            ("\"finish_break\"", "\"finish_brake\"", "finish_brake"),
            ("\"baseline\"", "\"base_line\"", "base_line"),
            ("\"finish_break\": \"finish\",", "", "does not name one"),
        ] {
            assert!(text.contains(from), "{from}");
            let err = Reproducer::from_json(&text.replace(from, to), "edited").unwrap_err();
            assert!(err.contains(expected), "{err}");
        }

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("old.json");
        let mut stale = repro.clone();
        stale.version = Reproducer::CURRENT_VERSION - 1;
        stale.write_json(&path).unwrap();
        let err = Reproducer::read_json(&path).unwrap_err();
        assert!(
            err.contains(&format!("version {}", Reproducer::CURRENT_VERSION - 1)),
            "{err}"
        );
    }

    #[test]
    fn block_request_and_resume_break_round_trip_without_tag_collision() {
        let services = vec!["n1".to_owned(), "n2".to_owned()];
        let inputs = [
            Input::block_request(
                Timestamp::from_nanos(1_250_000_000),
                InputKey::new("cs-arm-1").unwrap(),
                Target::Machine(MachineId::at(1)),
                DiskOp::Flush,
                3,
            ),
            Input::resume_break(
                Timestamp::from_nanos(1_300_000_000),
                InputKey::new("cs-resume-1").unwrap(),
                7,
            ),
        ];
        let saved: Vec<SavedInput> = inputs
            .iter()
            .map(|i| SavedInput::from_input(i, &services).unwrap())
            .collect();
        let json = serde_json::to_string(&saved).unwrap();
        let decoded: Vec<SavedInput> = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded, saved);
        let back: Vec<Input> = decoded
            .iter()
            .map(|s| s.into_input(&services).unwrap())
            .collect();
        assert!(matches!(
            &back[0].what,
            What::BlockRequest {
                target: Target::Name(n),
                op: DiskOp::Flush,
                nth: 3,
            } if n == "n1"
        ));
        assert!(matches!(&back[1].what, What::ResumeBreak { break_id: 7 }));
    }
}
