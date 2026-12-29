//! Automatic fault minimization (delta debugging + duration tightening).
//!
//! Given a failing [`Program`] and a post-boot [`Branch`], repeatedly rewinds
//! in place to find a minimal subset of fault spans (and shorter fault
//! durations) that still reproduces the failure.
use crate::{
    add_duration, matches_saved_failure, oracle_failure_tag, repro::Judging, Failure, FailureKind,
    Observation, World,
};
use seedbox_branch::{Branch, Error as BranchError, Input, Program, Restore, What};
use seedbox_driver::driver::{Action, HealTarget};
use seedbox_machine::machine::Timestamp;
use std::time::{Duration, Instant};

#[derive(Clone, Debug)]
pub struct ShrinkConfig {
    /// Where each candidate is evaluated: the horizon the original failure was
    /// observed at, and whether the finish-break judge ran there. Shrinking at
    /// another point minimizes against another question.
    pub observation: Observation,
    /// How each candidate is taken to a verdict. Must be the judging that found
    /// the failure, or shrinking minimizes against a different question.
    pub judging: Judging,
    /// If `true`, only accept candidates that trigger the same [`FailureKind`]
    /// (and same `RESULT fail <CLASS>` tag if emitted by the oracle).
    pub preserve_kind: bool,
    /// If `true`, allow Phase 3 to drop the recovery half (`Reboot`/`Heal`/
    /// `Resume`/`Restart`) of a paired fault. Defaults to `false` so shrinking
    /// never turns a real recovery/consistency bug into an unhealed outage.
    pub allow_drop_recovery: bool,
    /// Maximum number of candidate evaluations before stopping.
    pub max_evaluations: usize,
    /// Minimum fault duration when tightening paired faults.
    pub min_duration: Duration,
}

impl Default for ShrinkConfig {
    fn default() -> Self {
        Self {
            observation: Observation::at(Timestamp::from_nanos(60_000_000_000)),
            judging: Judging::default(),
            preserve_kind: true,
            allow_drop_recovery: false,
            max_evaluations: 64,
            min_duration: Duration::from_millis(10),
        }
    }
}

#[derive(Clone, Debug)]
pub struct ShrinkReport {
    pub original_inputs: usize,
    pub minimized_inputs: usize,
    pub evaluations: usize,
    pub failure: Failure,
    pub elapsed: Duration,
    /// Which of the arm's failures this result minimized, filled in by the arm.
    /// A shrink result belongs to one finding; a campaign that pairs it with
    /// another reports the minimized program under the wrong failure.
    pub source_index: Option<usize>,
}

impl ShrinkReport {
    /// Keys of every non-judge input surviving in the minimized reproducer.
    /// Used by `CampaignPlanner` to apply exact counterfactual credit (pruning
    /// bystander faults from multi-fault rewards).
    pub fn retained_keys(&self) -> std::collections::BTreeSet<String> {
        finding_inputs(&self.failure.program)
            .into_iter()
            .map(|i| i.key.as_str().to_owned())
            .collect()
    }
}

/// Group inputs into atomic fault units (pairing a fault with its matching
/// heal/resume/reboot/thaw when present) so ddmin never leaves dangling faults.
fn group_units(inputs: &[Input]) -> Vec<Vec<Input>> {
    let mut used = vec![false; inputs.len()];
    let mut units = Vec::new();
    for i in 0..inputs.len() {
        if used[i] {
            continue;
        }
        used[i] = true;
        let first = inputs[i].clone();
        let partner = find_partner(i, &first, inputs, &used);
        if let Some(j) = partner {
            used[j] = true;
            units.push(vec![first, inputs[j].clone()]);
        } else {
            units.push(vec![first]);
        }
    }
    units
}

fn find_partner(start_idx: usize, first: &Input, inputs: &[Input], used: &[bool]) -> Option<usize> {
    let What::Action { action, handle } = &first.what else {
        return None;
    };
    // 1. Match by explicit FaultHandle -> Action::Heal(HealTarget::Handle(h)).
    if let Some(h) = handle {
        for (j, cand) in inputs.iter().enumerate().skip(start_idx + 1) {
            if used[j] {
                continue;
            }
            if matches!(
                &cand.what,
                What::Action {
                    action: Action::Heal(HealTarget::Handle(ch)),
                    ..
                } if ch == h
            ) {
                return Some(j);
            }
        }
    }
    // 2. Match lifecycle counterparts by target (Crash->Reboot, Pause->Resume,
    //    PauseProcess->ResumeProcess, Stop->Restart).
    for (j, cand) in inputs.iter().enumerate().skip(start_idx + 1) {
        if used[j] {
            continue;
        }
        let What::Action {
            action: next_action,
            ..
        } = &cand.what
        else {
            continue;
        };
        let matched = match (action, next_action) {
            (Action::Crash(a), Action::Reboot(b))
            | (Action::Pause(a), Action::Resume(b))
            | (Action::PauseProcess { target: a, .. }, Action::ResumeProcess { target: b, .. })
            | (Action::Stop { target: a, .. }, Action::Restart { target: b, .. }) => a == b,
            _ => false,
        };
        if matched {
            return Some(j);
        }
    }
    // 3. Match by "<prefix>-start" / "<prefix>-end" key convention.
    if let Some(prefix) = first.key.as_str().strip_suffix("-start") {
        let expected = format!("{prefix}-end");
        for (j, cand) in inputs.iter().enumerate().skip(start_idx + 1) {
            if !used[j] && cand.key.as_str() == expected {
                return Some(j);
            }
        }
    }
    None
}

fn flatten_units(units: &[Vec<Input>]) -> Vec<Input> {
    let mut flat: Vec<Input> = units.iter().flatten().cloned().collect();
    flat.sort_by_key(|i| i.at);
    flat
}

/// The inputs that belong to the finding: all but those a judge scheduled for
/// itself, which every evaluation adds again.
fn finding_inputs(program: &Program) -> Vec<Input> {
    program
        .delivered()
        .iter()
        .chain(program.pending())
        .filter(|input| !crate::is_judge_input(input))
        .cloned()
        .collect()
}

/// Minimize `failure`'s [`Program`] by restoring `anchor` (rewinding in place)
/// and running pair-aware delta debugging + fault duration tightening.
pub fn shrink<M: World>(
    anchor: &Branch<M::Snapshot>,
    failure: &Failure,
    world: &mut impl Restore<M>,
    config: &ShrinkConfig,
) -> Result<ShrinkReport, BranchError<M::Error>> {
    let started = Instant::now();
    let delivered_before = anchor
        .program()
        .delivered()
        .iter()
        .filter(|input| !crate::is_judge_input(input))
        .count();
    let all_inputs = finding_inputs(&failure.program);
    let original_inputs = all_inputs.len();

    let suffix: Vec<Input> = all_inputs
        .into_iter()
        .skip(delivered_before)
        .filter(|input| input.at >= anchor.at())
        .collect();

    let mut units = group_units(&suffix);
    let mut best_failure = failure.clone();
    let target_kind: Option<FailureKind> = config.preserve_kind.then(|| failure.kind.clone());
    let target_tag: Option<String> = config
        .preserve_kind
        .then(|| oracle_failure_tag(failure))
        .flatten();
    let mut evaluations = 0usize;

    // Phase 1: check if zero faults already fail.
    if !units.is_empty() {
        if let Some(found) = eval_candidate(
            anchor,
            world,
            config,
            target_kind.as_ref(),
            target_tag.as_deref(),
            &mut evaluations,
            Vec::new(),
        )? {
            units.clear();
            best_failure = found;
        }
    }

    // Phase 1b: O(1) pre-ddmin pass stripping any fault unit that begins
    // strictly after `best_failure.at` (causally impossible to have caused it).
    if units.len() > 1 && evaluations < config.max_evaluations {
        let fail_at = best_failure.at;
        let causal_units: Vec<Vec<Input>> = units
            .iter()
            .filter(|u| u.first().is_some_and(|i| i.at <= fail_at))
            .cloned()
            .collect();
        if !causal_units.is_empty() && causal_units.len() < units.len() {
            if let Some(found) = eval_candidate(
                anchor,
                world,
                config,
                target_kind.as_ref(),
                target_tag.as_deref(),
                &mut evaluations,
                flatten_units(&causal_units),
            )? {
                units = causal_units;
                best_failure = found;
            }
        }
    }

    // Phase 2: pair-aware ddmin.
    let mut granularity = 2usize;
    while units.len() > 1 && evaluations < config.max_evaluations {
        let chunk_size = units.len().div_ceil(granularity);
        let mut reduced = false;

        // First try keeping only a single chunk.
        let mut start = 0;
        while start < units.len() && evaluations < config.max_evaluations {
            let end = (start + chunk_size).min(units.len());
            let subset = units[start..end].to_vec();
            if subset.len() < units.len() {
                if let Some(found) = eval_candidate(
                    anchor,
                    world,
                    config,
                    target_kind.as_ref(),
                    target_tag.as_deref(),
                    &mut evaluations,
                    flatten_units(&subset),
                )? {
                    units = subset;
                    best_failure = found;
                    granularity = 2;
                    reduced = true;
                    break;
                }
            }
            start = end;
        }
        if reduced {
            continue;
        }

        // Next try removing one chunk at a time (complements).
        let mut start = 0;
        while start < units.len() && evaluations < config.max_evaluations {
            let end = (start + chunk_size).min(units.len());
            let mut complement = Vec::with_capacity(units.len() - (end - start));
            complement.extend_from_slice(&units[..start]);
            complement.extend_from_slice(&units[end..]);
            if !complement.is_empty() {
                if let Some(found) = eval_candidate(
                    anchor,
                    world,
                    config,
                    target_kind.as_ref(),
                    target_tag.as_deref(),
                    &mut evaluations,
                    flatten_units(&complement),
                )? {
                    units = complement;
                    best_failure = found;
                    granularity = (granularity - 1).max(2);
                    reduced = true;
                    break;
                }
            }
            start = end;
        }
        if !reduced {
            if granularity >= units.len() {
                break;
            }
            granularity = (granularity * 2).min(units.len());
        }
    }

    // Phase 3: binary-search shorter durations for surviving 2-input units
    // (optionally dropping the recovery half only if `allow_drop_recovery`).
    let min_ns = u64::try_from(config.min_duration.as_nanos())
        .unwrap_or(1)
        .max(1);
    for idx in 0..units.len() {
        if evaluations >= config.max_evaluations {
            break;
        }
        if units[idx].len() != 2 {
            continue;
        }
        if config.allow_drop_recovery {
            let mut without_end = units.clone();
            without_end[idx].truncate(1);
            if let Some(found) = eval_candidate(
                anchor,
                world,
                config,
                target_kind.as_ref(),
                target_tag.as_deref(),
                &mut evaluations,
                flatten_units(&without_end),
            )? {
                units = without_end;
                best_failure = found;
                continue;
            }
        }
        // Binary-search shorter duration while keeping start+end paired.
        let t_start = units[idx][0].at;
        let mut hi = units[idx][1]
            .at
            .as_nanos()
            .saturating_sub(t_start.as_nanos());
        let mut lo = min_ns.min(hi);
        while hi > lo.saturating_add(min_ns) && evaluations < config.max_evaluations {
            let mid = lo + (hi - lo) / 2;
            let mut trial = units.clone();
            trial[idx][1].at = add_duration(t_start, Duration::from_nanos(mid));
            if let Some(found) = eval_candidate(
                anchor,
                world,
                config,
                target_kind.as_ref(),
                target_tag.as_deref(),
                &mut evaluations,
                flatten_units(&trial),
            )? {
                units = trial;
                best_failure = found;
                hi = mid;
            } else {
                lo = mid;
            }
        }
    }

    let minimized_inputs = finding_inputs(&best_failure.program).len();

    Ok(ShrinkReport {
        original_inputs,
        minimized_inputs,
        evaluations,
        failure: best_failure,
        elapsed: started.elapsed(),
        source_index: None,
    })
}

fn eval_candidate<M: World>(
    anchor: &Branch<M::Snapshot>,
    world: &mut impl Restore<M>,
    config: &ShrinkConfig,
    target_kind: Option<&FailureKind>,
    target_tag: Option<&str>,
    evaluations: &mut usize,
    candidate: Vec<Input>,
) -> Result<Option<Failure>, BranchError<M::Error>> {
    if *evaluations >= config.max_evaluations {
        return Ok(None);
    }
    *evaluations += 1;
    let mut run = anchor.restore(world)?;
    run.replace_pending(candidate)?;
    let (_evaluation, failures) = config.judging.observe_all(&mut run, config.observation)?;
    let found = failures.into_iter().find(|f| {
        target_kind.is_none_or(|expected| matches_saved_failure(f, expected, target_tag))
    });
    drop(run);
    Ok(found)
}

#[cfg(test)]
mod tests {
    use super::*;
    use seedbox_driver::driver::{InputKey, Target};

    /// A judged failure's program holds the judge's own inputs, one for each
    /// time it asked. Counting them reports a two-input program as minimized to
    /// more inputs than it started with.
    #[test]
    fn a_judges_own_inputs_are_not_counted() {
        let at = Timestamp::from_nanos;
        let key = |k: &str| InputKey::new(k).unwrap();
        let target = || Target::Name("n1".into());
        let program = Program::new(vec![
            Input::action(at(1), key("s1-start"), Action::Crash(target())),
            Input::action(at(2), key("s1-end"), Action::Reboot(target())),
            Input::host_break(at(3), key("judge-finish-0"), "finish"),
            Input::host_break(at(4), key("judge-finish-1"), "finish"),
        ])
        .unwrap();
        let kept = finding_inputs(&program);
        let keys: Vec<_> = kept.iter().map(|input| input.key.as_str()).collect();
        assert_eq!(keys, ["s1-start", "s1-end"]);
    }

    #[test]
    fn shrink_with_zero_min_duration_terminates_and_tightens_every_unit() {
        use seedbox_branch::Run;
        use seedbox_driver::{
            driver::{Checkpoint, Driver},
            pv::{Output, Request, Response},
            test_support::{definition, floor},
        };
        use seedbox_machine::machine::{ExitReason, Machine, RunContext, StopReason};
        use std::sync::{
            atomic::{AtomicBool, Ordering},
            Arc,
        };

        #[derive(Clone, Default)]
        struct SharedDown {
            m1_enough: Arc<AtomicBool>,
            m2_enough: Arc<AtomicBool>,
        }

        #[derive(Clone)]
        struct TwoUnitGuest {
            role: u8,
            ready: bool,
            crashed_at: Option<u64>,
            enough_downtime: bool,
            shared: SharedDown,
        }

        impl Machine for TwoUnitGuest {
            type Context = ();
            type Error = String;
            type Snapshot = Self;

            fn run(
                &mut self,
                context: &mut RunContext<'_, ()>,
                upto: Timestamp,
            ) -> Result<StopReason, Self::Error> {
                let now = context.clock.now();
                while let Some(input) = context.inbox.take() {
                    match input.payload {
                        Request::Crash => self.crashed_at = Some(now),
                        Request::Reboot => {
                            if let Some(down_at) = self.crashed_at.take() {
                                if now.saturating_sub(down_at) >= 5 {
                                    self.enough_downtime = true;
                                }
                            }
                        }
                        _ => {}
                    }
                }
                if self.crashed_at.is_some() {
                    return Ok(StopReason::Exited {
                        reached: Timestamp::from_nanos(now),
                        reason: ExitReason::Crashed,
                    });
                }
                if !self.ready {
                    self.ready = true;
                    context
                        .outbox
                        .emit(Output {
                            at: Timestamp::from_nanos(now),
                            payload: Response::Ready,
                        })
                        .unwrap();
                }
                if self.role == 1 && self.enough_downtime {
                    self.shared.m1_enough.store(true, Ordering::SeqCst);
                } else if self.role == 2 && self.enough_downtime {
                    self.shared.m2_enough.store(true, Ordering::SeqCst);
                } else if self.role == 0 && upto.as_nanos() >= 350 {
                    let both = self.shared.m1_enough.load(Ordering::SeqCst)
                        && self.shared.m2_enough.load(Ordering::SeqCst);
                    return Ok(StopReason::Exited {
                        reached: Timestamp::from_nanos(350u64.max(now)),
                        reason: ExitReason::ProgramExit {
                            code: i32::from(both),
                        },
                    });
                }
                Ok(StopReason::BoundaryReached)
            }

            fn snapshot(&mut self) -> Result<Self::Snapshot, Self::Error> {
                Ok(self.clone())
            }
        }

        let make_driver = || {
            let step = Duration::from_nanos(1);
            let shared = SharedDown::default();
            let role_of = |name: &str| match name {
                "oracle" => 0,
                "m1" => 1,
                _ => 2,
            };
            Driver::new_seeded(
                Timestamp::from_nanos(0),
                step,
                1,
                || Ok(()),
                definition("oracle"),
                vec![definition("m1"), definition("m2")],
                vec![],
                floor(step),
                move |def| {
                    Ok(TwoUnitGuest {
                        role: role_of(def.name.as_str()),
                        ready: false,
                        crashed_at: None,
                        enough_downtime: false,
                        shared: shared.clone(),
                    })
                },
            )
            .unwrap()
        };

        let mut restore = |cp: &Checkpoint<TwoUnitGuest>| {
            let shared = SharedDown::default();
            Driver::from_checkpoint(
                cp,
                || Ok(()),
                move |snap: &TwoUnitGuest| {
                    let mut g = snap.clone();
                    g.shared = shared.clone();
                    Ok(g)
                },
                |_| unreachable!("no spawns"),
            )
        };

        let at = Timestamp::from_nanos;
        let key = |k: &str| InputKey::new(k).unwrap();
        let mut run = Run::new(make_driver(), Program::default()).unwrap();
        let _ = run.advance(at(20)).unwrap();
        let anchor = run.save().unwrap();
        drop(run);

        let inputs = vec![
            Input::action(
                at(100),
                key("u1-start"),
                Action::Crash(Target::Name("m1".into())),
            ),
            Input::action(
                at(180),
                key("u1-end"),
                Action::Reboot(Target::Name("m1".into())),
            ),
            Input::action(
                at(200),
                key("u2-start"),
                Action::Crash(Target::Name("m2".into())),
            ),
            Input::action(
                at(280),
                key("u2-end"),
                Action::Reboot(Target::Name("m2".into())),
            ),
        ];
        let mut failing = anchor.restore(&mut restore).unwrap();
        failing.replace_pending(inputs).unwrap();
        let _ = failing.advance(at(400)).unwrap();
        let failure = crate::detect_failure(&failing).expect("two-unit program fails");
        drop(failing);

        let report = shrink(
            &anchor,
            &failure,
            &mut restore,
            &ShrinkConfig {
                observation: Observation::at(at(400)),
                min_duration: Duration::ZERO,
                max_evaluations: 64,
                ..ShrinkConfig::default()
            },
        )
        .unwrap();

        assert_eq!(report.minimized_inputs, 4);
        assert!(
            report.evaluations < 40,
            "zero min_duration must not stall and burn max_evaluations; used {}",
            report.evaluations
        );
        let delivered = report.failure.program.delivered();
        let d1 = delivered[1].at.as_nanos() - delivered[0].at.as_nanos();
        let d2 = delivered[3].at.as_nanos() - delivered[2].at.as_nanos();
        assert!(d1 <= 6, "first unit should tighten from 80ns, got {d1}ns");
        assert!(d2 <= 6, "second unit should tighten from 80ns, got {d2}ns");
    }

    /// Judge inputs already delivered before the anchor must not shift the
    /// index into `finding_inputs` (which filters judge inputs out) and hide
    /// post-anchor faults from minimization.
    #[test]
    fn pre_anchor_judge_inputs_do_not_hide_post_anchor_faults() {
        use seedbox_branch::Run;
        use seedbox_driver::{
            driver::{Checkpoint, Driver, Error as DriverError},
            test_support::{definition, floor},
        };
        use seedbox_machine::machine::{ExitReason, Machine, RunContext, StopReason};

        #[derive(Clone)]
        struct AlwaysFailOracle {
            fail_at: Option<Timestamp>,
        }

        impl Machine for AlwaysFailOracle {
            type Context = ();
            type Error = std::io::Error;
            type Snapshot = Self;

            fn run(
                &mut self,
                context: &mut RunContext<'_, ()>,
                limit: Timestamp,
            ) -> Result<StopReason, Self::Error> {
                let now = Timestamp::from_nanos(context.clock.now());
                while context.inbox.take().is_some() {}
                if let Some(fail_at) = self.fail_at {
                    if limit >= fail_at {
                        return Ok(StopReason::Exited {
                            reached: fail_at,
                            reason: ExitReason::ProgramExit { code: 1 },
                        });
                    }
                    return Ok(StopReason::Blocked {
                        reached: now,
                        deadline: Some(fail_at),
                    });
                }
                Ok(StopReason::Blocked {
                    reached: now,
                    deadline: None,
                })
            }

            fn snapshot(&mut self) -> Result<Self, Self::Error> {
                Ok(self.clone())
            }
        }

        let at = Timestamp::from_nanos;
        let key = |k: &str| InputKey::new(k).unwrap();
        let step = Duration::from_millis(1);
        let fail_at = at(50_000_000);
        let driver = Driver::new_seeded(
            at(0),
            step,
            1,
            || Ok(()),
            definition("oracle"),
            vec![definition("n1")],
            vec![],
            floor(step),
            move |def| {
                Ok(AlwaysFailOracle {
                    fail_at: (def.name == "oracle").then_some(fail_at),
                })
            },
        )
        .unwrap();

        let mut restore = |cp: &Checkpoint<AlwaysFailOracle>| -> Result<Driver<AlwaysFailOracle>, DriverError<std::io::Error>> {
            Driver::from_checkpoint(
                cp,
                || Ok(()),
                |snap: &AlwaysFailOracle| Ok(snap.clone()),
                |_| unreachable!("no spawns"),
            )
        };

        // Deliver two judge-* inputs before taking the anchor.
        let pre_judge = Program::new(vec![
            Input::host_break(at(5_000_000), key("judge-pre-0"), "finish"),
            Input::host_break(at(10_000_000), key("judge-pre-1"), "finish"),
        ])
        .unwrap();
        let mut run = Run::new(driver, pre_judge).unwrap();
        run.advance(at(15_000_000)).unwrap();
        assert_eq!(run.program().delivered().len(), 2);
        let anchor = run.save().unwrap();
        drop(run);

        // Schedule an unnecessary paired fault after the anchor; the oracle
        // fails at 50ms regardless of the fault.
        let mut failing = anchor.restore(&mut restore).unwrap();
        failing
            .replace_pending(vec![
                Input::action(
                    at(20_000_000),
                    key("s1-start"),
                    Action::Pause(Target::Name("n1".into())),
                ),
                Input::action(
                    at(30_000_000),
                    key("s1-end"),
                    Action::Resume(Target::Name("n1".into())),
                ),
            ])
            .unwrap();
        failing.advance(at(60_000_000)).unwrap();
        let failure = crate::detect_failure(&failing).expect("oracle fails at 50ms");
        drop(failing);

        let report = shrink(
            &anchor,
            &failure,
            &mut restore,
            &ShrinkConfig {
                observation: Observation::at(at(60_000_000)),
                ..ShrinkConfig::default()
            },
        )
        .unwrap();

        assert_eq!(report.original_inputs, 2);
        assert!(
            report.evaluations >= 1,
            "must evaluate candidate without post-anchor fault"
        );
        assert_eq!(report.minimized_inputs, 0);
    }
}
