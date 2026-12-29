//! A live run with its program and trace, and saved points of it.
use crate::{Error, Input, Program, Record, Trace, What};
use seedbox_driver::driver::{Barrier, Checkpoint, Driver, FrameFact, InputKey, StepOutcome};
use seedbox_engine_protocol::property::Assessment;
use seedbox_machine::machine::{ExitReason, Machine, Timestamp};
use std::time::Duration;

/// Steps in a row that may return at the run's time with nothing delivered
/// before the run counts as stuck: a step can end at the same instant while
/// the Driver settles work due then, but not indefinitely.
const STALL_LIMIT: u32 = 2;

type TraceWatch<'a> = (u64, &'a mut dyn FnMut(&Trace, usize) -> bool);
/// Rewound [`Run`] together with an opportunistically cached intermediate [`Branch`].
pub type RewoundWithCache<M, S> = (Run<M>, Option<Branch<S>>);

/// Why [`Run::advance`] returned.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stop {
    /// The run is at the time asked for.
    Reached,
    /// The caller's watch asked to stop at this barrier.
    Watched,
    /// The oracle finished; the run goes no further.
    Finished(ExitReason),
}

/// A Driver, the program it is given and the trace of what it published.
///
/// The Driver holds no future input: each is scheduled at the barrier it
/// falls due. So a run is defined by its machines, its seed and the inputs
/// delivered so far, and [`Run::save`] captures a point any program can
/// follow.
pub struct Run<M: Machine> {
    driver: Driver<M>,
    now: Timestamp,
    program: Program,
    trace: Trace,
    missed: Vec<InputKey>,
    finished: Option<ExitReason>,
    /// What was sent since it was last taken, if this run records it.
    frames: Option<Vec<FrameFact>>,
}

/// A run's program and trace, live or saved.
#[derive(Clone, Copy)]
pub struct History<'a> {
    pub program: &'a Program,
    pub trace: &'a Trace,
}

impl<M> Run<M>
where
    M: Machine + Send + 'static,
    M::Context: 'static,
    M::Error: Send + 'static,
{
    /// Take over `driver` at its current barrier. It must hold no scheduled
    /// input of its own; `program` supplies them all from here.
    pub fn new(mut driver: Driver<M>, program: Program) -> Result<Self, Error<M::Error>> {
        let now = driver.with_barrier(|barrier| Ok(barrier.playback().position.at))?;
        let finished = driver.finished();
        let mut trace = Trace::default();
        trace.take(driver.drain_observations().events);
        if program.next_at().is_some_and(|at| at < now) {
            return Err(Error::Stale);
        }
        Ok(Self {
            driver,
            now,
            program,
            trace,
            missed: Vec::new(),
            finished,
            frames: None,
        })
    }

    pub fn now(&self) -> Timestamp {
        self.now
    }

    pub fn trace(&self) -> &Trace {
        &self.trace
    }

    pub fn program(&self) -> &Program {
        &self.program
    }

    pub fn history(&self) -> History<'_> {
        History {
            program: &self.program,
            trace: &self.trace,
        }
    }

    /// Drop the Driver (parking any retained workers for in-place rewind)
    /// while keeping this run's program and trace as a history to rewind from.
    pub fn into_parts(self) -> (Program, Trace) {
        (self.program, self.trace)
    }

    /// The breakpoint inputs that fell due when no machine had declared
    /// their name, and so did nothing.
    pub fn missed(&self) -> &[InputKey] {
        &self.missed
    }

    /// The oracle's exit, once it has finished.
    pub fn finished(&self) -> Option<ExitReason> {
        self.finished
    }

    /// The property findings so far.
    pub fn properties(&self) -> Option<Assessment> {
        self.driver.properties()
    }

    /// Read the world at the current barrier. Only reads are offered: every
    /// change goes through the program, so the program keeps describing the
    /// run.
    pub fn barrier<R>(
        &mut self,
        read: impl FnOnce(&Barrier<'_, M>) -> Result<R, seedbox_driver::driver::Error<M::Error>>,
    ) -> Result<R, Error<M::Error>> {
        Ok(self.driver.with_barrier(|barrier| read(barrier))?)
    }

    /// The application code each machine that records it ran since this was last
    /// called. Advances no time and runs no code.
    pub fn take_coverage(
        &mut self,
    ) -> Result<Vec<seedbox_driver::driver::MachineCoverage>, Error<M::Error>> {
        Ok(self
            .driver
            .with_barrier(|barrier| barrier.take_coverage())?)
    }

    /// Read-only disk epoch telemetry for `id` at the current barrier.
    pub fn disk_telemetry(
        &mut self,
        id: seedbox_driver::driver::MachineId,
    ) -> Result<Option<seedbox_machine::machine::DiskTelemetry>, Error<M::Error>> {
        Ok(self
            .driver
            .with_barrier(|barrier| barrier.disk_telemetry(id))?)
    }

    /// Preview `(mode, lost_sectors, surviving_state_digest)` for each crash
    /// mode against `id`'s stopped or just-crashed disk store without mutating
    /// execution or durability.
    #[allow(clippy::type_complexity)]
    pub fn preview_crash_modes(
        &mut self,
        id: seedbox_driver::driver::MachineId,
        modes: &[seedbox_driver::pv::CrashDiskMode],
    ) -> Result<Option<Vec<(seedbox_driver::pv::CrashDiskMode, u64, String)>>, Error<M::Error>>
    {
        Ok(self
            .driver
            .with_barrier(|barrier| barrier.preview_crash_modes(id, modes))?)
    }

    /// Record every frame sent from here on, also in runs restored from
    /// branches saved later. It is only watched: the run is the same.
    pub fn record_frames(&mut self) {
        self.driver.set_frame_capacity(usize::MAX);
        self.frames.get_or_insert_default();
    }

    /// The frames sent since this was last called, or since this run was
    /// restored or rewound, in the order they were routed.
    pub fn take_frames(&mut self) -> Vec<FrameFact> {
        self.frames.as_mut().map(std::mem::take).unwrap_or_default()
    }

    fn drain(&mut self) {
        let seen = self.driver.drain_observations();
        self.trace.take(seen.events);
        if let Some(frames) = &mut self.frames {
            frames.extend(seen.frames.facts);
        }
    }

    /// Replace everything the program has not yet delivered.
    pub fn replace_pending(&mut self, inputs: Vec<Input>) -> Result<(), Error<M::Error>> {
        Ok(self.program.replace_pending(inputs, self.now)?)
    }

    /// Add inputs to those the program has not yet delivered.
    pub fn extend_pending(
        &mut self,
        inputs: impl IntoIterator<Item = Input>,
    ) -> Result<(), Error<M::Error>> {
        Ok(self.program.extend_pending(inputs, self.now)?)
    }

    /// Run to `until` exactly, delivering each input at the barrier it falls
    /// due. Where a run stops changes nothing its machines do, so stopping
    /// here and going on is the same run as not stopping. Inputs are
    /// delivered at their own times; one for a time the run has passed is
    /// refused as stale.
    ///
    /// The trace can trail the run's time. It holds everything machines
    /// wrote that is stamped before the Driver's committed frontier
    /// ([`Barrier::committed_before`], read through [`Self::barrier`]);
    /// what they wrote at the frontier or later may still be held by the
    /// Driver and reaches the trace as the run goes on. The frontier is
    /// `until`, or the nanosecond before it while a machine with a slow
    /// clock could still stamp output there. An action due at `until` is
    /// handed to the Driver there and takes effect, at `until`, when the run
    /// goes on.
    pub fn advance(&mut self, until: Timestamp) -> Result<Stop, Error<M::Error>> {
        self.advance_loop(until, None)
    }

    /// [`Self::advance`], asking `watch` every `stride` of simulated time
    /// (one Driver quantum when `None`) whether to stop there. Its times
    /// count from where the call starts, and inputs due at one are delivered
    /// before it is asked. It gets the trace and the index of the first
    /// record added since it was last asked. As after [`Self::advance`], the
    /// trace it sees holds what was stamped before the Driver's committed
    /// frontier, which can be the nanosecond before the look; a record
    /// stamped there or at the look itself can arrive with a later look.
    pub fn advance_watching(
        &mut self,
        until: Timestamp,
        stride: Option<Duration>,
        mut watch: impl FnMut(&Trace, usize) -> bool,
    ) -> Result<Stop, Error<M::Error>> {
        let stride = stride.unwrap_or_else(|| self.driver.quantum());
        let stride = u64::try_from(stride.as_nanos()).unwrap_or(u64::MAX).max(1);
        self.advance_loop(until, Some((stride, &mut watch)))
    }

    fn advance_loop(
        &mut self,
        until: Timestamp,
        mut watch: Option<TraceWatch<'_>>,
    ) -> Result<Stop, Error<M::Error>> {
        let mut look = watch
            .as_ref()
            .map(|(stride, _)| self.now.as_nanos().saturating_add(*stride));
        let mut first = self.trace.len();
        let mut stalled = 0;
        let mut delivered = false;
        loop {
            if let Some(reason) = self.finished {
                return Ok(Stop::Finished(reason));
            }
            delivered |= self.deliver_due()?;
            if self.now >= until {
                return Ok(Stop::Reached);
            }
            let mut upto = self.program.next_at().map_or(until, |at| at.min(until));
            if let Some(look_ns) = look {
                upto = upto.min(Timestamp::from_nanos(look_ns));
            }
            // Time moves toward the bound also while every machine is idle:
            // the next input, the watch or the caller is waiting there.
            let outcome = self.driver.step_toward_external(upto)?;
            self.drain();
            let at = match outcome {
                StepOutcome::BarrierReached { at } | StepOutcome::Blocked { at } => at,
                StepOutcome::Finished { at, reason } => {
                    self.now = at;
                    self.finished = Some(reason);
                    return Ok(Stop::Finished(reason));
                }
                other => return Err(Error::Held(format!("{other:?}"))),
            };
            stalled = if at == self.now && !delivered {
                stalled + 1
            } else {
                0
            };
            if stalled > STALL_LIMIT {
                return Err(Error::Held(format!(
                    "no progress at {} ns toward {} ns",
                    at.as_nanos(),
                    upto.as_nanos()
                )));
            }
            self.now = at;
            delivered = self.deliver_due()?;
            if let (Some((stride, watch_fn)), Some(look_ns)) = (watch.as_mut(), look.as_mut()) {
                if at.as_nanos() >= *look_ns {
                    if watch_fn(&self.trace, first) {
                        return Ok(Stop::Watched);
                    }
                    first = self.trace.len();
                    *look_ns = look_ns.saturating_add(*stride);
                }
            }
        }
    }

    /// Deliver every input due now; whether there was one.
    ///
    /// A host breakpoint is admitted at this barrier, so the Driver first
    /// commits and publishes the output it held here. That output is taken
    /// into the trace at once: a watch asked next, the caller the run
    /// returns to and a save taken here must all see it, and a checkpoint
    /// carries no published events, so a run restored from that save could
    /// never recover it.
    fn deliver_due(&mut self) -> Result<bool, Error<M::Error>> {
        let mut delivered = false;
        while let Some(input) = self.program.take_due(self.now) {
            self.deliver(input)?;
            delivered = true;
        }
        if delivered {
            self.drain();
        }
        Ok(delivered)
    }

    fn deliver(&mut self, input: Input) -> Result<(), Error<M::Error>> {
        if input.at < self.now {
            return Err(Error::Stale);
        }
        let now = self.now;
        let key = input.key.clone();
        let heard = self.driver.with_barrier(|barrier| match input.what {
            What::Action {
                action,
                handle: Some(handle),
            } => barrier
                .schedule_with_handle(now, input.key, action, handle)
                .map(|_| true),
            What::Action {
                action,
                handle: None,
            } => barrier.schedule(now, input.key, action).map(|_| true),
            What::Break(name) => barrier.host_break(&name),
            What::BlockRequest { target, op, nth } => {
                barrier.break_on_block_request(&target, op, nth)
            }
            What::ResumeBreak { break_id } => barrier.resume_break(break_id),
        })?;
        if !heard {
            self.missed.push(key);
        }
        Ok(())
    }

    /// Save this point. The run continues; the branch can be restored any
    /// number of times, in any order.
    pub fn save(&mut self) -> Result<Branch<M::Snapshot>, Error<M::Error>>
    where
        M::Snapshot: Send,
    {
        Ok(Branch {
            at: self.now,
            checkpoint: self.driver.checkpoint_parallel()?,
            program: self.program.clone(),
            trace: self.trace.fork(),
            missed: self.missed.clone(),
            records_frames: self.frames.is_some(),
            finished: self.finished,
        })
    }
}

/// Builds a Driver from a checkpoint: the caller's machines, workers and
/// factory. Implemented by any `FnMut(&Checkpoint<S>) -> Result<Driver<M>, _>`.
pub trait Restore<M: Machine> {
    fn restore(
        &mut self,
        checkpoint: &Checkpoint<M::Snapshot>,
    ) -> Result<Driver<M>, seedbox_driver::driver::Error<M::Error>>;
}

impl<M, F> Restore<M> for F
where
    M: Machine,
    F: FnMut(
        &Checkpoint<M::Snapshot>,
    ) -> Result<Driver<M>, seedbox_driver::driver::Error<M::Error>>,
{
    fn restore(
        &mut self,
        checkpoint: &Checkpoint<M::Snapshot>,
    ) -> Result<Driver<M>, seedbox_driver::driver::Error<M::Error>> {
        self(checkpoint)
    }
}

/// A saved point of a run: its checkpoint, the program that led to it and
/// its trace up to it.
pub struct Branch<S> {
    at: Timestamp,
    checkpoint: Checkpoint<S>,
    program: Program,
    trace: Trace,
    missed: Vec<InputKey>,
    records_frames: bool,
    finished: Option<ExitReason>,
}

impl<S> Branch<S> {
    pub fn at(&self) -> Timestamp {
        self.at
    }

    pub fn trace(&self) -> &Trace {
        &self.trace
    }

    pub fn program(&self) -> &Program {
        &self.program
    }

    pub fn history(&self) -> History<'_> {
        History {
            program: &self.program,
            trace: &self.trace,
        }
    }

    /// The oracle's exit, if the run had already finished when saved.
    pub fn finished(&self) -> Option<ExitReason> {
        self.finished
    }

    /// Transform each machine snapshot in parallel while preserving exact
    /// branch timestamp, program, trace, and Driver state.
    pub fn try_map_snapshots_parallel<U, E>(
        &self,
        f: impl Fn(&S) -> Result<U, E> + Sync,
    ) -> Result<Branch<U>, E>
    where
        S: Sync,
        U: Send,
        E: Send,
    {
        Ok(Branch {
            at: self.at,
            checkpoint: self.checkpoint.try_map_snapshots_parallel(f)?,
            program: self.program.clone(),
            trace: self.trace.continued(),
            missed: self.missed.clone(),
            records_frames: self.records_frames,
            finished: self.finished,
        })
    }

    /// A run continuing from this point with the inputs that were pending
    /// when it was saved.
    pub fn restore<M>(&self, world: &mut impl Restore<M>) -> Result<Run<M>, Error<M::Error>>
    where
        M: Machine<Snapshot = S> + Send + 'static,
        M::Context: 'static,
        M::Error: Send + 'static,
    {
        let driver = world.restore(&self.checkpoint)?;
        let finished = self.finished.or_else(|| driver.finished());
        let mut run = Run {
            driver,
            now: self.at,
            program: self.program.clone(),
            trace: self.trace.continued(),
            missed: self.missed.clone(),
            finished,
            frames: None,
        };
        if self.records_frames {
            run.record_frames();
        }
        Ok(run)
    }

    /// Go back to just before something `history` saw: restore this branch,
    /// which must be an earlier point of the same run, and replay
    /// `history`'s own inputs up to `until`. The run returned is where
    /// `history` stood at `until`: every input due at or before `until` is
    /// delivered, as [`Run::advance`] delivers them, and no machine has run
    /// past `until`. No input is pending; `history`'s later ones are
    /// dropped, so what follows is this run's own. To leave out an input due
    /// at `until`, rewind to a nanosecond earlier.
    ///
    /// The replay is checked against `history`: every machine must say and
    /// do the same things at the same times. A difference is
    /// [`Error::Diverged`], which means the two are not one run after all.
    /// The check covers what is stamped before the replay's committed
    /// frontier ([`Barrier::committed_before`]) and before `until`, both
    /// exclusive: `history` must hold nothing there that the replay lacks.
    /// What `history` has from the frontier on may not have reached the
    /// replay's trace yet (see [`Run::advance`]), so it is not required; a
    /// record the replay does hold must be `history`'s next one whatever its
    /// time.
    pub fn rewind<M>(
        &self,
        history: History<'_>,
        until: Timestamp,
        world: &mut impl Restore<M>,
    ) -> Result<Run<M>, Error<M::Error>>
    where
        M: Machine<Snapshot = S> + Send + 'static,
        M::Context: 'static,
        M::Error: Send + 'static,
    {
        let delivered = self.program.delivered().len();
        if until < self.at
            || !self.program.begins(history.program)
            || self.trace.len() > history.trace.len()
        {
            return Err(Error::NotOnHistory);
        }
        let between: Vec<Input> = history.program.delivered()[delivered..]
            .iter()
            .chain(history.program.pending())
            .filter(|input| input.at <= until)
            .cloned()
            .collect();
        let mut run = self.restore(world)?;
        run.replace_pending(between)?;
        if let Stop::Finished(_) = run.advance(until)? {
            run.replace_pending(Vec::new())?;
        }
        self.verify_rewind(history, &mut run, until)?;
        run.take_frames();
        Ok(run)
    }

    /// Like [`Self::rewind`], opportunistically saving an intermediate checkpoint
    /// at `cache_at` (`self.at < cache_at <= until`) during the replay.
    ///
    /// If saving the intermediate checkpoint fails (for example when the snapshot
    /// store is full), the replay still succeeds and returns `None` for the cached
    /// branch. Only saves if the run reaches `cache_at` without finishing early.
    pub fn rewind_caching<M>(
        &self,
        history: History<'_>,
        cache_at: Timestamp,
        until: Timestamp,
        world: &mut impl Restore<M>,
    ) -> Result<RewoundWithCache<M, S>, Error<M::Error>>
    where
        M: Machine<Snapshot = S> + Send + 'static,
        M::Context: 'static,
        M::Error: Send + 'static,
        S: Send,
    {
        if cache_at <= self.at || cache_at > until {
            return Ok((self.rewind(history, until, world)?, None));
        }
        let delivered = self.program.delivered().len();
        if until < self.at
            || !self.program.begins(history.program)
            || self.trace.len() > history.trace.len()
        {
            return Err(Error::NotOnHistory);
        }
        let between: Vec<Input> = history.program.delivered()[delivered..]
            .iter()
            .chain(history.program.pending())
            .filter(|input| input.at <= until)
            .cloned()
            .collect();
        let mut run = self.restore(world)?;
        run.replace_pending(between)?;
        let cached = match run.advance(cache_at)? {
            Stop::Finished(_) => {
                run.replace_pending(Vec::new())?;
                None
            }
            _ => {
                let saved = run.save().ok();
                if cache_at < until {
                    if let Stop::Finished(_) = run.advance(until)? {
                        run.replace_pending(Vec::new())?;
                    }
                }
                saved
            }
        };
        self.verify_rewind(history, &mut run, until)?;
        run.take_frames();
        Ok((run, cached))
    }

    fn verify_rewind<M>(
        &self,
        history: History<'_>,
        run: &mut Run<M>,
        until: Timestamp,
    ) -> Result<(), Error<M::Error>>
    where
        M: Machine<Snapshot = S> + Send + 'static,
        M::Context: 'static,
        M::Error: Send + 'static,
    {
        // Records stamped before this are all in the replay's trace; later
        // ones may still be held by its Driver.
        let frontier = run
            .barrier(|barrier| Ok(barrier.committed_before()))?
            .map_or(until, |frontier| frontier.min(until));
        let from = self.trace.len();
        let expected = history.trace.occurrences(from);
        let found = run.trace.occurrences(from);
        for index in 0..expected.len().max(found.len()) {
            let expected = expected.get(index).map_or(&[][..], Vec::as_slice);
            let found = found.get(index).map_or(&[][..], Vec::as_slice);
            let agree = expected
                .iter()
                .zip(found)
                .take_while(|(expected, found)| expected == found)
                .count();
            // What history has beyond the replay must not be committed yet
            // in the replay; a line may have begun before the frontier and
            // ended after, and the replay then holds its beginning.
            let ahead = expected[agree..]
                .iter()
                .find(|record| record.at < frontier && !run.trace.begins(record));
            if let Some(unexpected) = found.get(agree) {
                return Err(Error::diverged(expected.get(agree), Some(unexpected)));
            }
            if let Some(missing) = ahead {
                return Err(Error::diverged(Some(missing), None));
            }
        }
        Ok(())
    }
}

impl<E> Error<E> {
    fn diverged(expected: Option<&&Record>, found: Option<&&Record>) -> Self {
        Self::Diverged {
            expected: expected.map(|record| Box::new((*record).clone())),
            found: found.map(|record| Box::new((*record).clone())),
        }
    }
}
