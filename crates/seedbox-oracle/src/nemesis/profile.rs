//! A fault profile: the faults an oracle wants, written as data. Which kinds,
//! on which machines, in what window, how often and with what ranges; the
//! oracle ships it (YAML or JSON) and runs it as its [`Nemesis`].
//!
//! Each entry is named by the [`Action`] it starts and carries that action's
//! own snake_case fields, with `{min, max}` ranges where the profile draws a
//! value. [`Profile::validate`] checks every entry with its action's own
//! validator, so an entry is refused with the message the action would get.
//! Checks that need the world, such as the network's latency floor, are the
//! world's when the action is applied.
use crate::{
    control::{self, Action, DiskEffect, DiskOp, DiskScope},
    patterns::{InForce, Sleep},
    random::RandomExt,
    Error, Nemesis, Pace, Random, World,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    time::Duration,
};

/// The fault count a profile allows when it does not say.
pub const DEFAULT_MAX_FAULTS: u32 = 64;

/// Faults start between `start_ns` and `end_ns` after [`Nemesis::run`]
/// begins, one gap apart; each gap is drawn uniformly from half to one and a
/// half times `interval_ns`. Each start draws an entry by weight, then a
/// target among `targets` (or the entry's own, for the partition, shape and
/// disk kinds) where no fault of this profile holds any of the entry's
/// [`Domain`]s (a start with none free is skipped), then the entry's ranges,
/// and holds the fault for its drawn duration before ending it, which frees
/// only its own domains. So faults of different domains overlap on one
/// target: a crash can start while a disk latency holds it, but not while a
/// pause does. At most `max_faults` start. `run` returns at `end_ns`, or once
/// the last fault ends if that is later; faults still in force when a
/// failure cuts it short are ended by [`Nemesis::heal`].
///
/// Every draw comes from the scenario's [`Random`] in that order, so a seed
/// fixes the applied sequence.
///
/// A fault the world refuses fails `run`. With `skip_unsupported`, a refusal
/// whose code is `unsupported` (an engine that lacks the fault, such as
/// `preempt` on x86_64 PV) skips that start instead, and no entry of that
/// kind is drawn again; `run` fails once no kind is left.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Profile {
    #[serde(default, skip_serializing_if = "is_zero")]
    pub start_ns: u64,
    pub end_ns: u64,
    pub interval_ns: u64,
    #[serde(
        default = "default_max_faults",
        skip_serializing_if = "is_default_max_faults"
    )]
    pub max_faults: u32,
    /// The machines faults target, by name. The oracle's world cannot list
    /// machines, so the profile names them.
    pub targets: Vec<String>,
    /// The kinds of fault to draw, by weight.
    pub faults: Vec<Fault>,
    /// Drop the kinds the world refuses as `unsupported` rather than fail. A
    /// refusal counts when its message has the form the guest control RPC
    /// gives one, `{op}: unsupported: {message}`, where `op` names the action.
    #[serde(default, skip_serializing_if = "is_false")]
    pub skip_unsupported: bool,
    #[serde(skip)]
    state: State,
}

/// An exclusion domain: faults of one domain never hold one target
/// together. See [`Fault::domains`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Domain {
    /// The VM's or its application's run state: crash, stop, pause,
    /// pause_process (and clock_skew, which needs that state). Each needs
    /// the state the others take away, and its counterpart undoes only its
    /// own.
    Lifecycle,
    /// The target's links: partition and shape.
    Network,
    /// The target's clock: clock_skew and clock_drift.
    Clock,
    DiskError,
    DiskLatency,
    /// The target's CPU and thread scheduling: throttle and preempt.
    Scheduler,
}

fn default_max_faults() -> u32 {
    DEFAULT_MAX_FAULTS
}
fn is_default_max_faults(value: &u32) -> bool {
    *value == DEFAULT_MAX_FAULTS
}
fn is_zero(value: &u64) -> bool {
    *value == 0
}
fn is_false(value: &bool) -> bool {
    !*value
}
fn weight() -> u32 {
    1
}
fn is_one(value: &u32) -> bool {
    *value == 1
}

/// What a running profile has in force and still has to end.
struct State {
    faults: InForce,
    /// Teardowns not yet due, in the order their faults started.
    ending: Vec<Ending>,
    /// Active hold count per `(Domain, target)` for faults of this profile and
    /// any inherited `in_force` faults.
    busy: BTreeMap<(Domain, String), usize>,
    /// Kinds the world refused as unsupported.
    unsupported: BTreeSet<&'static str>,
    pace: Box<dyn Pace>,
    /// The faults started so far, while [`Profile::plan`] runs.
    planned: Option<Vec<Planned>>,
}

impl Default for State {
    fn default() -> Self {
        Self {
            faults: InForce::default(),
            ending: Vec::new(),
            busy: BTreeMap::new(),
            unsupported: BTreeSet::new(),
            pace: Box::new(Sleep),
            planned: None,
        }
    }
}

impl std::fmt::Debug for State {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("State")
            .field("faults", &self.faults)
            .field("ending", &self.ending)
            .field("busy", &self.busy)
            .field("unsupported", &self.unsupported)
            .finish_non_exhaustive()
    }
}

#[derive(Debug)]
struct Ending {
    at_ns: u64,
    /// `None` for a fault another plan ends: it only holds its domains.
    action: Option<Action>,
    target: String,
    /// The domains its fault holds on `target`, freed when it ends.
    domains: &'static [Domain],
}

/// One fault of a [`Profile::plan`]: the action that starts it and the one
/// that ends it, each with its time.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Planned {
    pub start_ns: u64,
    pub start: Action,
    pub end_ns: u64,
    pub end: Action,
    /// The machine whose domains it holds from `start_ns` to `end_ns`.
    pub target: String,
    pub domains: &'static [Domain],
}

/// A world that only keeps time: sleeping advances it and every action is
/// accepted at once.
struct Clockwork(u64);

impl World for Clockwork {
    fn now_ns(&mut self) -> Result<u64, Error> {
        Ok(self.0)
    }
    fn sleep(&mut self, duration: Duration) -> Result<(), Error> {
        self.0 = self.0.saturating_add(duration.as_nanos() as u64);
        Ok(())
    }
    fn apply(&mut self, _: &Action) -> Result<(), Error> {
        Ok(())
    }
}

impl Profile {
    /// Wait through `pace` instead of the world's sleep.
    pub fn with_pace(mut self, pace: impl Pace + 'static) -> Self {
        self.state.pace = Box::new(pace);
        self
    }

    /// The profile's own bounds, then every entry with its action's
    /// validator. [`Nemesis::run`] checks this before applying anything.
    pub fn validate(&self) -> Result<(), Error> {
        let refuse = |message: String| Err(Error(format!("fault profile {message}")));
        if self.end_ns <= self.start_ns {
            return refuse("end_ns must be after its start_ns".into());
        }
        if self.interval_ns == 0 {
            return refuse("interval_ns must be positive".into());
        }
        if self.max_faults == 0 {
            return refuse("max_faults must be positive".into());
        }
        if self.targets.is_empty() || self.targets.iter().any(String::is_empty) {
            return refuse("targets must name at least one machine".into());
        }
        let distinct: BTreeSet<&String> = self.targets.iter().collect();
        if distinct.len() != self.targets.len() {
            return refuse("targets must be distinct".into());
        }
        if self.faults.iter().all(|fault| fault.weight() == 0) {
            return refuse("needs a fault kind with positive weight".into());
        }
        for fault in &self.faults {
            if let Err(error) = fault.validate(&self.targets) {
                return refuse(format!("{}: {error}", fault.name()));
            }
        }
        Ok(())
    }

    fn until(&mut self, world: &mut dyn World, at_ns: u64) -> Result<(), Error> {
        let now = world.now_ns()?;
        if at_ns > now {
            self.state
                .pace
                .wait(world, Duration::from_nanos(at_ns - now))?;
        }
        Ok(())
    }

    fn gap(&self, random: &mut dyn Random) -> u64 {
        let half = self.interval_ns / 2;
        random.range(
            self.interval_ns - half,
            self.interval_ns.saturating_add(half),
        )
    }

    /// The faults a run of this profile beginning at `origin_ns` would apply,
    /// in start order, without a world: the same draws from `random` in the
    /// same order as [`Nemesis::run`], with every action taking no time. A
    /// host that schedules the faults itself turns each into two inputs.
    ///
    /// `label` prefixes every handle the plan names, so the plans of one run
    /// never share a handle. A fault of `in_force` still holds its domains on
    /// its target until its `end_ns`, so the plan starts nothing there that
    /// could not hold with it; the plan does not end it. Nothing is refused
    /// here: what needs the world is the world's when the inputs are admitted.
    ///
    /// A fault may start at the very time another one on the same target
    /// ends; apply every end due at a time before any start due then, as
    /// [`Nemesis::run`] does. `skip_unsupported` plays no part: a plan names
    /// every fault the profile draws, supported by the target or not.
    pub fn plan(
        &mut self,
        origin_ns: u64,
        label: &str,
        in_force: &[Planned],
        random: &mut dyn Random,
    ) -> Result<Vec<Planned>, Error> {
        let kept = std::mem::take(&mut self.state);
        self.state.faults = InForce::labelled(label);
        self.state.planned = Some(Vec::new());
        for fault in in_force.iter().filter(|fault| fault.end_ns > origin_ns) {
            for domain in fault.domains {
                *self
                    .state
                    .busy
                    .entry((*domain, fault.target.clone()))
                    .or_insert(0) += 1;
            }
            self.state.ending.push(Ending {
                at_ns: fault.end_ns,
                action: None,
                target: fault.target.clone(),
                domains: fault.domains,
            });
        }
        let result = self.run(&mut Clockwork(origin_ns), random);
        let planned = std::mem::replace(&mut self.state, kept).planned;
        result.map(|()| planned.unwrap_or_default())
    }

    /// The kinds skipped because the world refused them as unsupported.
    pub fn unsupported(&self) -> impl Iterator<Item = &'static str> + '_ {
        self.state.unsupported.iter().copied()
    }

    /// Draw and apply one fault; false when every target is busy, or when
    /// the world refuses the fault as unsupported and the profile skips it.
    fn start(&mut self, world: &mut dyn World, random: &mut dyn Random) -> Result<bool, Error> {
        let weights: Vec<u64> = self
            .faults
            .iter()
            .map(|fault| {
                if self.state.unsupported.contains(fault.name()) {
                    0
                } else {
                    u64::from(fault.weight())
                }
            })
            .collect();
        let total: u64 = weights.iter().sum();
        let mut pick = random.below(total);
        let index = weights
            .iter()
            .position(|&weight| {
                if pick < weight {
                    return true;
                }
                pick -= weight;
                false
            })
            .expect("a draw below the total weight lands on an entry");
        let fault = &self.faults[index];
        let domains = fault.domains();
        let free: Vec<String> = fault
            .targets(&self.targets)
            .iter()
            .filter(|target| {
                domains
                    .iter()
                    .all(|domain| !self.state.busy.contains_key(&(*domain, (*target).clone())))
            })
            .cloned()
            .collect();
        if free.is_empty() {
            return Ok(false);
        }
        let target = random.choice(&free).clone();
        let drawn = fault.draw(&target, &self.targets, random, &mut self.state.faults);
        match self.state.faults.apply(world, &drawn.action) {
            Err(Error(message))
                if self.skip_unsupported
                    && message.starts_with(&format!("{}: unsupported: ", drawn.action.name())) =>
            {
                let kind = fault.name();
                self.state.unsupported.insert(kind);
                let left: u64 = self
                    .faults
                    .iter()
                    .zip(&weights)
                    .filter(|(entry, _)| entry.name() != kind)
                    .map(|(_, weight)| weight)
                    .sum();
                if left == 0 {
                    return Err(Error(format!(
                        "fault profile has no supported fault kind left: {message}"
                    )));
                }
                return Ok(false);
            }
            result => result?,
        }
        let applied = world.now_ns()?;
        for domain in domains {
            *self
                .state
                .busy
                .entry((*domain, target.clone()))
                .or_insert(0) += 1;
        }
        let end_ns = applied.saturating_add(drawn.hold_ns);
        if let Some(planned) = &mut self.state.planned {
            planned.push(Planned {
                start_ns: applied,
                start: drawn.action,
                end_ns,
                end: drawn.teardown.clone(),
                target: target.clone(),
                domains,
            });
        }
        self.state.ending.push(Ending {
            at_ns: end_ns,
            action: Some(drawn.teardown),
            target,
            domains,
        });
        Ok(true)
    }

    /// End the fault of `ending[index]`, freeing its domains on its target.
    fn end(&mut self, world: &mut dyn World, index: usize) -> Result<(), Error> {
        if let Some(action) = self.state.ending[index].action.clone() {
            self.state.faults.apply(world, &action)?;
        }
        let ended = self.state.ending.remove(index);
        for domain in ended.domains {
            let key = (*domain, ended.target.clone());
            if let Some(count) = self.state.busy.get_mut(&key) {
                *count -= 1;
                if *count == 0 {
                    self.state.busy.remove(&key);
                }
            }
        }
        Ok(())
    }
}

impl Nemesis for Profile {
    fn run(&mut self, world: &mut dyn World, random: &mut dyn Random) -> Result<(), Error> {
        self.validate()?;
        let origin = world.now_ns()?;
        let end = origin.saturating_add(self.end_ns);
        let mut next = origin
            .saturating_add(self.start_ns)
            .saturating_add(self.gap(random));
        let mut started = 0;
        loop {
            let start = (started < self.max_faults && next < end).then_some(next);
            // The first fault to end, of those due together.
            let ending = self
                .state
                .ending
                .iter()
                .enumerate()
                .min_by_key(|(_, ending)| ending.at_ns)
                .map(|(index, ending)| (index, ending.at_ns));
            match (start, ending) {
                (_, Some((index, at))) if start.is_none_or(|start| at <= start) => {
                    self.until(world, at)?;
                    self.end(world, index)?;
                }
                (Some(at), _) => {
                    self.until(world, at)?;
                    if self.start(world, random)? {
                        started += 1;
                    }
                    next = at.saturating_add(self.gap(random));
                }
                (None, _) => break,
            }
        }
        self.until(world, end)
    }

    fn heal(&mut self, world: &mut dyn World) -> Result<(), Error> {
        self.state.ending.clear();
        self.state.busy.clear();
        self.state.faults.heal(world)
    }
}

/// An inclusive range, drawn uniformly.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Range {
    pub min: u64,
    pub max: u64,
}

impl Range {
    fn validate(&self, field: &str) -> Result<(), String> {
        if self.min == 0 || self.max < self.min {
            return Err(format!("{field} needs 0 < min <= max"));
        }
        Ok(())
    }

    fn draw(&self, random: &mut dyn Random) -> u64 {
        random.range(self.min, self.max)
    }
}

/// A nonzero value within `max` either way.
fn signed(random: &mut dyn Random, max: u64) -> i64 {
    let magnitude = random.range(1, max) as i64;
    if random.below(2) == 0 {
        magnitude
    } else {
        -magnitude
    }
}

/// One kind of fault, named by the action it starts and ended by that
/// action's counterpart: a heal, resume, reboot or restart. `weight`
/// defaults to 1.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Fault {
    /// Cut one target off from `from`, or from the other targets when `from`
    /// is empty, then heal. `targets` narrows the profile's targets, as for
    /// the disk kinds, so a `from` may name some of them. It narrows only
    /// which target is cut off: with no `from`, the far side is still every
    /// other target of the profile, not just of the entry.
    Partition {
        #[serde(default = "weight", skip_serializing_if = "is_one")]
        weight: u32,
        duration_ns: Range,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        from: Vec<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        targets: Vec<String>,
    },
    /// Delay and drop the traffic from one target to `to`, or to the other
    /// targets when `to` is empty, then heal. Every latency in the range,
    /// with `jitter_ns` and `loss_ppm`, must be a valid link policy.
    /// `targets` narrows the profile's targets as for a partition: a `to` may
    /// name some of them, and with no `to` the traffic shaped is still to
    /// every other target of the profile.
    Shape {
        #[serde(default = "weight", skip_serializing_if = "is_one")]
        weight: u32,
        duration_ns: Range,
        latency_ns: Range,
        #[serde(default, skip_serializing_if = "is_zero")]
        jitter_ns: u64,
        #[serde(default, skip_serializing_if = "is_zero")]
        loss_ppm: u64,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        to: Vec<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        targets: Vec<String>,
    },
    /// Destroy one target's VM, then reboot it.
    Crash {
        #[serde(default = "weight", skip_serializing_if = "is_one")]
        weight: u32,
        downtime_ns: Range,
    },
    /// Freeze one target's whole VM, then resume it.
    Pause {
        #[serde(default = "weight", skip_serializing_if = "is_one")]
        weight: u32,
        duration_ns: Range,
    },
    /// SIGSTOP one target's application, then continue it.
    PauseProcess {
        #[serde(default = "weight", skip_serializing_if = "is_one")]
        weight: u32,
        duration_ns: Range,
    },
    /// Kill one target's application, then start it again.
    Stop {
        #[serde(default = "weight", skip_serializing_if = "is_one")]
        weight: u32,
        downtime_ns: Range,
    },
    /// Step one target's wall clock by a nonzero offset drawn within
    /// `max_offset_ns` either way, then heal.
    ClockSkew {
        #[serde(default = "weight", skip_serializing_if = "is_one")]
        weight: u32,
        duration_ns: Range,
        max_offset_ns: u64,
    },
    /// Run one target's clock fast or slow by a nonzero rate drawn within
    /// `max_rate_ppb`, then heal.
    ClockDrift {
        #[serde(default = "weight", skip_serializing_if = "is_one")]
        weight: u32,
        duration_ns: Range,
        max_rate_ppb: u64,
    },
    /// Scale one target's CPU cost by `factor_permille`, then heal.
    Throttle {
        #[serde(default = "weight", skip_serializing_if = "is_one")]
        weight: u32,
        duration_ns: Range,
        factor_permille: u64,
    },
    /// A `disk_error` on one target, then heal. As in the action, `request` and
    /// `ppm` are required. Only machines with a retained disk can take it,
    /// so `targets` narrows the profile's targets to those.
    DiskError {
        #[serde(default = "weight", skip_serializing_if = "is_one")]
        weight: u32,
        duration_ns: Range,
        request: DiskOp,
        ppm: u64,
        #[serde(default, skip_serializing_if = "DiskEffect::is_eio")]
        effect: DiskEffect,
        #[serde(default, skip_serializing_if = "DiskScope::is_all")]
        scope: DiskScope,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        targets: Vec<String>,
    },
    /// A `disk_latency` on one target with a latency drawn from `latency_ns`,
    /// then heal. As in the action, `request` is required; `targets` narrows the
    /// profile's targets.
    DiskLatency {
        #[serde(default = "weight", skip_serializing_if = "is_one")]
        weight: u32,
        duration_ns: Range,
        latency_ns: Range,
        request: DiskOp,
        #[serde(default, skip_serializing_if = "is_zero")]
        jitter_ns: u64,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        targets: Vec<String>,
    },
    /// A `preempt` on one target, then heal.
    Preempt {
        #[serde(default = "weight", skip_serializing_if = "is_one")]
        weight: u32,
        duration_ns: Range,
        ppm: u64,
    },
}

/// A drawn fault: the action that starts it, the one that ends it, and how
/// long it holds.
struct Drawn {
    action: Action,
    teardown: Action,
    hold_ns: u64,
}

/// `side` without `target`, or the other targets when `side` is empty.
fn far_side(side: &[String], target: &str, targets: &[String]) -> Vec<String> {
    let side = if side.is_empty() { targets } else { side };
    side.iter().filter(|m| *m != target).cloned().collect()
}

/// An entry's own `targets` are some of the profile's, each named once (a
/// repeat would weigh that target's draws).
fn narrows(own: &[String], targets: &[String]) -> Result<(), String> {
    if let Some(machine) = own.iter().find(|machine| !targets.contains(machine)) {
        return Err(format!("targets must be profile targets, not {machine:?}"));
    }
    if own.iter().collect::<BTreeSet<_>>().len() != own.len() {
        return Err("targets must be distinct".into());
    }
    Ok(())
}

impl Fault {
    /// The action this kind starts.
    pub fn name(&self) -> &'static str {
        match self {
            Self::Partition { .. } => "partition",
            Self::Shape { .. } => "shape",
            Self::Crash { .. } => "crash",
            Self::Pause { .. } => "pause",
            Self::PauseProcess { .. } => "pause_process",
            Self::Stop { .. } => "stop",
            Self::ClockSkew { .. } => "clock_skew",
            Self::ClockDrift { .. } => "clock_drift",
            Self::Throttle { .. } => "throttle",
            Self::DiskError { .. } => "disk_error",
            Self::DiskLatency { .. } => "disk_latency",
            Self::Preempt { .. } => "preempt",
        }
    }

    /// The domains this kind holds its target in. Each kind holds one,
    /// except `clock_skew`, which also holds [`Domain::Lifecycle`]: the
    /// engine refuses a realtime step, or its heal, on a paused VM and fails
    /// one on a crashed VM. For `pause_process` and `stop` that grouping is
    /// deliberately conservative, since a step is a guest command. Every
    /// other pair of domains is one the engine takes in either order:
    /// network faults bind to links, and clock_drift, throttle and the
    /// device faults (disk_error, disk_latency, preempt) apply in every VM
    /// state and outlast a crash.
    pub fn domains(&self) -> &'static [Domain] {
        match self {
            Self::Crash { .. }
            | Self::Stop { .. }
            | Self::Pause { .. }
            | Self::PauseProcess { .. } => &[Domain::Lifecycle],
            Self::Partition { .. } | Self::Shape { .. } => &[Domain::Network],
            Self::ClockSkew { .. } => &[Domain::Clock, Domain::Lifecycle],
            Self::ClockDrift { .. } => &[Domain::Clock],
            Self::DiskError { .. } => &[Domain::DiskError],
            Self::DiskLatency { .. } => &[Domain::DiskLatency],
            Self::Throttle { .. } | Self::Preempt { .. } => &[Domain::Scheduler],
        }
    }

    pub fn weight(&self) -> u32 {
        match self {
            Self::Partition { weight, .. }
            | Self::Shape { weight, .. }
            | Self::Crash { weight, .. }
            | Self::Pause { weight, .. }
            | Self::PauseProcess { weight, .. }
            | Self::Stop { weight, .. }
            | Self::ClockSkew { weight, .. }
            | Self::ClockDrift { weight, .. }
            | Self::Throttle { weight, .. }
            | Self::DiskError { weight, .. }
            | Self::DiskLatency { weight, .. }
            | Self::Preempt { weight, .. } => *weight,
        }
    }

    /// The machines this entry may target: its own `targets`, or the
    /// profile's.
    fn targets<'a>(&'a self, profile: &'a [String]) -> &'a [String] {
        match self {
            Self::Partition { targets, .. }
            | Self::Shape { targets, .. }
            | Self::DiskError { targets, .. }
            | Self::DiskLatency { targets, .. }
                if !targets.is_empty() =>
            {
                targets
            }
            _ => profile,
        }
    }

    /// Every range is well formed, and every value the entry can draw, on
    /// every target, is one its action accepts.
    fn validate(&self, targets: &[String]) -> Result<(), String> {
        let own = self.targets(targets);
        let sides = |field: &str, side: &[String]| -> Result<(), String> {
            if side.iter().any(String::is_empty) {
                return Err(format!("{field} must name machines"));
            }
            if side.iter().collect::<BTreeSet<_>>().len() != side.len() {
                return Err(format!("{field} must be distinct"));
            }
            match own
                .iter()
                .find(|target| far_side(side, target, targets).is_empty())
            {
                Some(target) => Err(format!("{field} needs a machine other than {target}")),
                None => Ok(()),
            }
        };
        match self {
            Self::Partition {
                duration_ns,
                from,
                targets: narrowed,
                ..
            } => {
                duration_ns.validate("duration_ns")?;
                narrows(narrowed, targets)?;
                sides("from", from)
            }
            Self::Shape {
                duration_ns,
                latency_ns,
                jitter_ns,
                loss_ppm,
                to,
                targets: narrowed,
                ..
            } => {
                duration_ns.validate("duration_ns")?;
                latency_ns.validate("latency_ns")?;
                narrows(narrowed, targets)?;
                // The same checks as every shape action, at both ends of
                // the range; the floor is the world's, checked on apply.
                for latency in [latency_ns.min, latency_ns.max] {
                    control::validate_link(latency, *jitter_ns, *loss_ppm, None, None, 0)?;
                }
                sides("to", to)
            }
            Self::Pause { duration_ns, .. } | Self::PauseProcess { duration_ns, .. } => {
                duration_ns.validate("duration_ns")
            }
            Self::Crash { downtime_ns, .. } | Self::Stop { downtime_ns, .. } => {
                downtime_ns.validate("downtime_ns")
            }
            Self::ClockSkew {
                duration_ns,
                max_offset_ns,
                ..
            } => {
                duration_ns.validate("duration_ns")?;
                control::validate_clock_skew(None, Some(*max_offset_ns))
            }
            Self::ClockDrift {
                duration_ns,
                max_rate_ppb,
                ..
            } => {
                duration_ns.validate("duration_ns")?;
                control::validate_clock_drift(None, Some(*max_rate_ppb))
            }
            Self::Throttle {
                duration_ns,
                factor_permille,
                ..
            } => {
                duration_ns.validate("duration_ns")?;
                control::validate_throttle(*factor_permille)
            }
            Self::DiskError {
                duration_ns,
                request,
                ppm,
                effect,
                scope,
                targets: own,
                ..
            } => {
                duration_ns.validate("duration_ns")?;
                narrows(own, targets)?;
                control::validate_disk_error(*request, *ppm, *effect, *scope)
            }
            Self::DiskLatency {
                duration_ns,
                latency_ns,
                jitter_ns,
                targets: own,
                ..
            } => {
                duration_ns.validate("duration_ns")?;
                latency_ns.validate("latency_ns")?;
                narrows(own, targets)?;
                control::validate_disk_latency(latency_ns.min, *jitter_ns)?;
                control::validate_disk_latency(latency_ns.max, *jitter_ns)
            }
            Self::Preempt {
                duration_ns, ppm, ..
            } => {
                duration_ns.validate("duration_ns")?;
                control::validate_preempt(*ppm)
            }
        }
    }

    /// Draw this fault on `target`: its duration first, then its values.
    fn draw(
        &self,
        target: &str,
        targets: &[String],
        random: &mut dyn Random,
        faults: &mut InForce,
    ) -> Drawn {
        let machine = target.to_owned();
        let mut handle = || faults.name(self.name());
        let healed = |handle: &String| Action::Heal {
            handle: handle.clone(),
        };
        match self {
            Self::Partition {
                duration_ns, from, ..
            } => {
                let handle = handle();
                Drawn {
                    hold_ns: duration_ns.draw(random),
                    teardown: healed(&handle),
                    action: Action::Partition {
                        handle,
                        left: vec![machine],
                        right: far_side(from, target, targets),
                    },
                }
            }
            Self::Shape {
                duration_ns,
                latency_ns,
                jitter_ns,
                loss_ppm,
                to,
                ..
            } => {
                let handle = handle();
                Drawn {
                    hold_ns: duration_ns.draw(random),
                    teardown: healed(&handle),
                    action: Action::Shape {
                        handle,
                        from: vec![machine],
                        to: far_side(to, target, targets),
                        latency_ns: latency_ns.draw(random),
                        jitter_ns: *jitter_ns,
                        loss_ppm: *loss_ppm,
                        bandwidth_bps: None,
                        queue_bound_ns: None,
                        network_faults: control::NetworkFaults::default(),
                    },
                }
            }
            Self::Crash { downtime_ns, .. } => Drawn {
                hold_ns: downtime_ns.draw(random),
                action: Action::Crash {
                    machine: machine.clone(),
                },
                teardown: Action::Reboot { machine },
            },
            Self::Pause { duration_ns, .. } => Drawn {
                hold_ns: duration_ns.draw(random),
                action: Action::Pause {
                    machine: machine.clone(),
                },
                teardown: Action::Resume { machine },
            },
            Self::PauseProcess { duration_ns, .. } => Drawn {
                hold_ns: duration_ns.draw(random),
                action: Action::PauseProcess {
                    machine: machine.clone(),
                },
                teardown: Action::ResumeProcess { machine },
            },
            Self::Stop { downtime_ns, .. } => Drawn {
                hold_ns: downtime_ns.draw(random),
                action: Action::Stop {
                    machine: machine.clone(),
                },
                teardown: Action::Restart { machine },
            },
            Self::ClockSkew {
                duration_ns,
                max_offset_ns,
                ..
            } => {
                let handle = handle();
                Drawn {
                    hold_ns: duration_ns.draw(random),
                    teardown: healed(&handle),
                    action: Action::ClockSkew {
                        handle,
                        machine,
                        offset_ns: Some(signed(random, *max_offset_ns)),
                        max_offset_ns: None,
                    },
                }
            }
            Self::ClockDrift {
                duration_ns,
                max_rate_ppb,
                ..
            } => {
                let handle = handle();
                Drawn {
                    hold_ns: duration_ns.draw(random),
                    teardown: healed(&handle),
                    action: Action::ClockDrift {
                        handle,
                        machine,
                        rate_ppb: Some(signed(random, *max_rate_ppb)),
                        max_rate_ppb: None,
                    },
                }
            }
            Self::Throttle {
                duration_ns,
                factor_permille,
                ..
            } => {
                let handle = handle();
                Drawn {
                    hold_ns: duration_ns.draw(random),
                    teardown: healed(&handle),
                    action: Action::Throttle {
                        handle,
                        machine,
                        factor_permille: *factor_permille,
                    },
                }
            }
            Self::DiskError {
                duration_ns,
                request,
                ppm,
                effect,
                scope,
                ..
            } => {
                let handle = handle();
                Drawn {
                    hold_ns: duration_ns.draw(random),
                    teardown: healed(&handle),
                    action: Action::DiskError {
                        handle,
                        machine,
                        request: *request,
                        ppm: *ppm,
                        effect: *effect,
                        scope: *scope,
                    },
                }
            }
            Self::DiskLatency {
                duration_ns,
                latency_ns,
                request,
                jitter_ns,
                ..
            } => {
                let handle = handle();
                Drawn {
                    hold_ns: duration_ns.draw(random),
                    teardown: healed(&handle),
                    action: Action::DiskLatency {
                        handle,
                        machine,
                        request: *request,
                        latency_ns: latency_ns.draw(random),
                        jitter_ns: *jitter_ns,
                    },
                }
            }
            Self::Preempt {
                duration_ns, ppm, ..
            } => {
                let handle = handle();
                Drawn {
                    hold_ns: duration_ns.draw(random),
                    teardown: healed(&handle),
                    action: Action::Preempt {
                        handle,
                        machine,
                        ppm: *ppm,
                    },
                }
            }
        }
    }
}

#[cfg(test)]
mod tests;
