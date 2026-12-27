//! Reverse-time Point-of-No-Return Bisector (fork ladder).
//!
//! Given a failing [`Program`], runs it once with sparse checkpoints and then
//! binary-searches backward in simulated time using an **empty-suffix recovery
//! screen** (`rewind` to `t`, drop all future faults, `recover` all currently
//! active faults, advance to `until`):
//!
//! - If recovery at `t` **passes** (no failure *and* a clean program exit), the
//!   cluster was still salvageable at `t` (`lo = t`).
//! - If recovery at `t` **fails**, the point of no return was already crossed (`hi = t`).
//! - If recovery at `t` neither fails nor completes, the cut is **undecided**:
//!   it bounds nothing, and a window bounded by one is reported as such rather
//!   than as a measured point of no return.
//!
//! Narrowing `[lo, hi]` to `resolution` (e.g. 25 ms) isolates the exact
//! causal moment and prints every fault input and trace record inside `[lo, hi]`.
use crate::{
    add_duration, matches_saved_failure, repro::Judging, Failure, FailureKind, Observation,
};
use seedbox_branch::{Branch, Entry, Error as BranchError, History, Restore, Run, Stop};
use seedbox_driver::driver::MachineId;
use seedbox_machine::machine::{Machine, Timestamp};
use std::time::{Duration, Instant};

#[derive(Clone, Debug)]
pub struct BisectConfig {
    /// Where the saved finding was observed. The initial replay runs to exactly
    /// there, and every recovery check gets the same horizon.
    pub target: Observation,
    /// Spacing between checkpoints during the initial failing replay.
    pub checkpoint_interval: Duration,
    /// Stop binary search once `broken_at - safe_at <= resolution`.
    pub resolution: Duration,
    /// Settle duration passed to [`Run::recover`] at each bisect cut point.
    pub recover_settle: Duration,
    /// How the initial replay and every recovery check reach a verdict.
    pub judging: Judging,
    /// The finding the cut search is about. The initial replay has to produce
    /// *this* failure: bisecting whatever else turned up isolates the wrong
    /// moment, and with a runtime oracle it isolates a measurement.
    pub expect_kind: Option<FailureKind>,
    /// `RESULT fail <CLASS>` tag the saved finding carried, where the oracle
    /// emitted one.
    pub expect_tag: Option<String>,
    pub max_steps: usize,
}

impl Default for BisectConfig {
    fn default() -> Self {
        Self {
            target: Observation::at(Timestamp::from_nanos(30_000_000_000)),
            checkpoint_interval: Duration::from_millis(500),
            resolution: Duration::from_millis(25),
            recover_settle: Duration::from_millis(50),
            judging: Judging::default(),
            expect_kind: None,
            expect_tag: None,
            max_steps: 20,
        }
    }
}

#[derive(Clone, Debug)]
pub struct BisectStep {
    pub cut_at: Timestamp,
    /// `true` only when healing every fault at this cut reached a clean
    /// program exit. An undecided probe is neither bound, so it is not safe.
    pub recoverable: bool,
    /// The recovery run neither failed nor completed inside `until`, so this
    /// cut says nothing about the point of no return.
    pub undecided: bool,
    /// What this cut could not measure, if a required measurement was
    /// unavailable. Such a cut is never safe.
    pub unmeasured: Option<String>,
    /// Where this cut's evaluation stopped, which the completion allowance can
    /// push past the saved horizon.
    pub ran_to: Timestamp,
    /// Whether what failed at this cut is the finding being bisected. Any
    /// failure makes a cut broken — an unhealed cluster that fails some other
    /// way has not recovered either — but only a matching one measures the
    /// saved finding's own boundary.
    pub matched: bool,
    pub elapsed: Duration,
}

/// What the cut search established about `[safe_at, broken_at]`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Window {
    /// Both bounds are decided: a measured point of no return.
    Measured,
    /// Healing every fault at the earliest cut still failed, so there is no
    /// safe lower bound to measure from. The failure does not depend on
    /// anything the cut search could have moved.
    NoSafeLowerBound,
    /// A cut bounding the window never reached a verdict, so the window is not
    /// a measurement.
    Undecided,
}

#[derive(Debug)]
pub struct BisectReport {
    /// Latest tested timestamp at which healing all faults still passed.
    pub safe_at: Timestamp,
    /// Earliest tested timestamp at which healing all faults still failed.
    pub broken_at: Timestamp,
    /// Whether the window is a measurement, and if not, why not.
    pub window: Window,
    pub checkpoints_taken: usize,
    pub steps: Vec<BisectStep>,
    /// Inputs from the failing program delivered inside `[safe_at, broken_at]`.
    pub window_inputs: Vec<String>,
    /// Trace lines emitted inside `[safe_at, broken_at]`.
    pub window_logs: Vec<String>,
    pub failure: Failure,
    pub total_wall: Duration,
}

/// Binary-search backward along `program` to isolate the exact point of no return.
pub fn bisect_point_of_no_return<M>(
    mut run: Run<M>,
    world: &mut impl Restore<M>,
    services: &[String],
    config: &BisectConfig,
) -> Result<BisectReport, BranchError<M::Error>>
where
    M: Machine + Send + 'static,
    M::Context: 'static,
    M::Error: Send + 'static,
{
    if config.checkpoint_interval.is_zero() {
        return Err(BranchError::Held(
            "checkpoint_interval must be positive".into(),
        ));
    }
    let started = Instant::now();
    let mut checkpoints: Vec<Branch<M::Snapshot>> = Vec::new();
    let first_input_ns = run
        .program()
        .pending()
        .first()
        .map(|i| i.at.as_nanos())
        .unwrap_or(0);
    // Never anchor past the horizon the target was observed at: an input can
    // remain pending beyond it, and a cut search that started after the horizon
    // would be bisecting a window nobody measured.
    let wanted_anchor =
        Timestamp::from_nanos(first_input_ns.saturating_sub(10_000_000)).min(config.target.until);

    // Take this world's own `ready` mark from its boot — the one way a mark is
    // ever taken — and only then start checkpointing. Every cut rewinds into
    // this boot, so the mark is theirs too; without one a saved busy or storm
    // finding could not even be confirmed, because the run-wide detector has
    // nothing to measure from.
    let (readiness, mark) = config.judging.anchor_ready_mark(&mut run, wanted_anchor)?;
    if config.judging.needs_ready_mark() && mark.is_none() {
        return Err(BranchError::Held(format!(
            "this world never reported every service ready ({readiness:?}), so the busy and \
             storm comparisons the finding was saved with have no measurement boundary"
        )));
    }
    let judging = Judging {
        ready: mark,
        ..config.judging.clone()
    };
    // The first checkpoint sits at or after that boundary, so a cut restored
    // from it measures the same window the finding was measured over. A fault
    // scheduled inside the world's startup is therefore not cut before
    // readiness: the search starts at readiness instead, with those faults
    // already delivered, and says so if even that cut is broken.
    checkpoints.push(run.save()?);

    // Take checkpoints all the way to the saved observation point. Stopping at
    // the first thing an oracle measures in passing would make a transient
    // early reading the bisect target instead of the saved finding, and would
    // let --checkpoint-interval-ms decide which failure is being bisected.
    while run.finished().is_none() && run.now() < config.target.until {
        let next = add_duration(run.now(), config.checkpoint_interval).min(config.target.until);
        let stop = run.advance(next)?;
        if matches!(stop, Stop::Finished(_)) {
            break;
        }
        if run.now() < config.target.until {
            if let Ok(cp) = run.save() {
                checkpoints.push(cp);
            }
        }
    }
    if config.target.judged {
        let _ = judging.judge_unfinished(&mut run)?;
    }

    let (confirmed, confirm_coverage) = judging.detect_at(&mut run, config.target)?;
    if let Some(gap) = confirm_coverage.gap() {
        return Err(BranchError::Held(format!(
            "bisect cannot confirm the saved finding: {gap}"
        )));
    }
    let failure = match confirmed {
        Some(f)
            if config.expect_kind.as_ref().is_none_or(|kind| {
                matches_saved_failure(&f, kind, config.expect_tag.as_deref())
            }) =>
        {
            f
        }
        Some(f) => {
            return Err(BranchError::Held(format!(
                "bisect target program failed with {:?} (class {:?}), not the saved finding {:?} \
                 (class {:?}); re-save or re-shrink the reproducer against this project",
                f.kind,
                crate::oracle_failure_tag(&f),
                config.expect_kind,
                config.expect_tag,
            )))
        }
        None => {
            return Err(BranchError::Held(
                "bisect target program did not fail on initial replay".into(),
            ))
        }
    };

    // A judge heals everything at the horizon and the finding still followed, so
    // the horizon is itself a broken cut. A later one would replay the judge's
    // own inputs and then judge again under the same keys, which is refused.
    let fail_at = failure.at.min(run.now()).min(config.target.until);
    let (full_program, full_trace) = run.into_parts();
    let history = History {
        program: &full_program,
        trace: &full_trace,
    };

    let mut lo_ns = checkpoints[0].at().as_nanos();
    let mut hi_ns = fail_at.as_nanos().max(lo_ns);
    let res_ns = u64::try_from(config.resolution.as_nanos())
        .unwrap_or(25_000_000)
        .max(1);
    let mut steps = Vec::new();

    // First verify lo_ns is actually recoverable; if even lo_ns fails, the bug
    // does not depend on any faults after `anchor_start`.
    let lo_step = eval_bisect_cut(lo_ns, 0, &checkpoints, history, world, config, &judging)?;
    let lo_safe = lo_step.recoverable;
    // Two separate facts about the window: whether a cut established a safe
    // lower bound at all, and whether every cut that bounds it reached a
    // verdict. `hi_ns` starts at the observed failure, which is decided by
    // definition, so only the cuts tested here can take this away.
    let mut safe_bound_established = lo_step.recoverable;
    // Whether the cut currently holding the broken end reached a verdict. It
    // starts at the observed failure, which is decided by definition, and a
    // later decided cut replaces an earlier undecided one rather than being
    // tainted by it.
    let mut hi_decided = true;
    let lo_decided = !lo_step.undecided && lo_step.unmeasured.is_none();
    steps.push(lo_step);

    if !lo_safe {
        hi_ns = lo_ns;
    } else {
        for step_idx in 1..=config.max_steps {
            if hi_ns.saturating_sub(lo_ns) <= res_ns {
                break;
            }
            let mid_ns = lo_ns + (hi_ns - lo_ns) / 2;
            let step = eval_bisect_cut(
                mid_ns,
                step_idx,
                &checkpoints,
                history,
                world,
                config,
                &judging,
            )?;
            if step.recoverable {
                lo_ns = mid_ns;
                safe_bound_established = true;
            } else {
                hi_ns = mid_ns;
                hi_decided = !step.undecided && step.unmeasured.is_none();
            }
            steps.push(step);
        }
    }

    let safe_at = Timestamp::from_nanos(lo_ns);
    let broken_at = Timestamp::from_nanos(hi_ns);
    let window = if safe_bound_established && hi_decided {
        Window::Measured
    } else if !lo_safe && lo_decided {
        Window::NoSafeLowerBound
    } else {
        Window::Undecided
    };

    // Collect inputs and trace lines inside [safe_at, broken_at] (with small 5ms pad).
    let pad_lo = lo_ns.saturating_sub(5_000_000);
    let pad_hi = hi_ns.saturating_add(5_000_000);
    let window_inputs: Vec<String> = full_program
        .delivered()
        .iter()
        .filter(|i| i.at.as_nanos() >= pad_lo && i.at.as_nanos() <= pad_hi)
        .map(|i| {
            format!(
                "@{:.3}s key={} {:?}",
                i.at.as_nanos() as f64 / 1e9,
                i.key.as_str(),
                i.what
            )
        })
        .collect();

    let mut window_logs = Vec::new();
    for rec in full_trace.records() {
        let t = rec.at.as_nanos();
        if t < pad_lo || t > pad_hi {
            continue;
        }
        let who = match rec.machine {
            Some(m) if m == MachineId::ORACLE => "oracle".to_owned(),
            Some(m) => services
                .get(m.index().saturating_sub(1))
                .cloned()
                .unwrap_or_else(|| format!("m{}", m.index())),
            None => "sys".to_owned(),
        };
        match &rec.entry {
            Entry::Line { text, .. } if !text.trim().is_empty() => {
                window_logs.push(format!("[{:.3}s {who}] {}", t as f64 / 1e9, text.trim()));
            }
            Entry::Exit { code } => {
                window_logs.push(format!("[{:.3}s {who}] <EXIT code={code}>", t as f64 / 1e9));
            }
            Entry::Transition { change, .. } => {
                window_logs.push(format!("[{:.3}s {who}] <{change:?}>", t as f64 / 1e9));
            }
            _ => {}
        }
    }
    if window_logs.len() > 60 {
        window_logs.truncate(60);
    }

    Ok(BisectReport {
        safe_at,
        broken_at,
        window,
        checkpoints_taken: checkpoints.len(),
        steps,
        window_inputs,
        window_logs,
        failure,
        total_wall: started.elapsed(),
    })
}

#[allow(clippy::too_many_arguments)]
fn eval_bisect_cut<M>(
    cut_ns: u64,
    step_idx: usize,
    checkpoints: &[Branch<M::Snapshot>],
    history: History<'_>,
    world: &mut impl Restore<M>,
    config: &BisectConfig,
    judging: &Judging,
) -> Result<BisectStep, BranchError<M::Error>>
where
    M: Machine + Send + 'static,
    M::Context: 'static,
    M::Error: Send + 'static,
{
    let t0 = Instant::now();
    let cut = Timestamp::from_nanos(cut_ns);
    let anchor = checkpoints
        .iter()
        .rfind(|b| b.at() <= cut)
        .unwrap_or(&checkpoints[0]);
    let mut branch = anchor.rewind(history, cut, world)?;
    // Heal all active faults at `cut` and drop all later faults.
    let _ = branch.recover(&format!("bs{step_idx}"), config.recover_settle, 3)?;
    // A recovery check needs a verdict, so it judges wherever a breakpoint is
    // configured, whether or not the original finding needed the judge. It goes
    // through the same evaluation as every other, so a recovered branch that
    // spins or floods the network is seen rather than called safe.
    // Healing every active fault settles over a few rounds, which can carry a
    // late cut past the saved horizon; a recovery check runs at least to that
    // horizon and then as far as its own healing took it.
    let cut_observation = Observation {
        until: config.target.until.max(branch.now()),
        judged: true,
    };
    // A healed cut gets the same bounded completion allowance a candidate point
    // gets: a recovery that works but finishes later than the broken run did is
    // still a recovery. It delivers no further faults and never re-measures the
    // runtime oracles, so a busy or storm finding cannot be diluted by it.
    let evaluation =
        judging.observe_to_completion(&mut branch, cut_observation, judging.patience)?;
    let failure = evaluation.failure.clone();
    // A cut only counts as safe when healing every fault actually carried the
    // run to a clean exit *and* every check it needed could be measured: a
    // recovery run that did not finish, or whose busy comparison had no
    // boundary to measure from, has proven nothing in either direction.
    drop(branch);
    let matched = failure.as_ref().is_some_and(|f| {
        config
            .expect_kind
            .as_ref()
            .is_none_or(|kind| matches_saved_failure(f, kind, config.expect_tag.as_deref()))
    });
    Ok(BisectStep {
        cut_at: cut,
        recoverable: failure.is_none() && evaluation.decided(),
        undecided: !evaluation.decided() && failure.is_none(),
        unmeasured: evaluation.coverage.gap(),
        ran_to: evaluation.ran_to,
        matched,
        elapsed: t0.elapsed(),
    })
}
