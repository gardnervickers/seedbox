//! Systematic CoW Crash-Disk Fork Sweeper (ALICE / CrashMonkey style).
//!
//! Runs the clean workload once taking periodic checkpoints, then picks
//! write-active timestamps across the workload and forks every structured
//! [`CrashDiskMode`] (`AllLost`, `PrefixPermille`, `SuffixPermille`,
//! `DropWindowPermille`, `Tear4k`, plus optional mid-recovery double-crash)
//! from the nearest CoW checkpoint in one tight loop.
use crate::{
    add_duration,
    faults::{build_crash_disk_span, build_crash_recovery_disk_span, running_targets},
    repro::Judging,
    search::{checkpoint_before_index, finished_cleanly, is_store_full, judging_at_ready},
    sub_duration, triage_failure, Failure, FailureClass, FailureTriage, Observation, World,
};
use seedbox_branch::{Branch, Error as BranchError, Program, Restore, Run, Stop};
use seedbox_driver::{driver::MachineId, pv::CrashDiskMode};
use seedbox_machine::machine::Timestamp;
use std::collections::BTreeMap;
use std::time::{Duration, Instant};

#[derive(Clone, Debug)]
pub struct CrashSweepConfig {
    /// Simulated time to scout for write activity after `ready`, as in every
    /// other arm: a sweep of a slow-booting cluster must not shrink because
    /// boot ate the window.
    pub horizon: Duration,
    pub probe_window: Duration,
    pub checkpoint_interval: Duration,
    /// Number of crash timestamps evenly sampled across the active write window.
    pub crash_points: usize,
    /// Downtime between Crash and Reboot for each probe.
    pub crash_duration: Duration,
    /// Also probe crash-during-recovery (`Crash(mode) -> Reboot -> Crash(AllLost) 40ms later -> Reboot`).
    pub double_crash: bool,
    /// Structured crash modes to sweep at every `(timestamp, target)` point.
    pub modes: Vec<CrashDiskMode>,
    /// How every attempt reaches a verdict. Shrinking and any saved reproducer
    /// re-judge a finding with the same value.
    pub judging: Judging,
}

impl Default for CrashSweepConfig {
    fn default() -> Self {
        Self {
            judging: Judging {
                ready_timeout: Duration::from_secs(15),
                ..Judging::default()
            },
            horizon: Duration::from_secs(12),
            probe_window: Duration::from_secs(20),
            checkpoint_interval: Duration::from_millis(500),
            crash_points: 4,
            crash_duration: Duration::from_millis(40),
            double_crash: true,
            modes: default_crash_modes(),
        }
    }
}

pub fn default_crash_modes() -> Vec<CrashDiskMode> {
    vec![
        CrashDiskMode::AllLost,
        CrashDiskMode::PrefixPermille { permille: 250 },
        CrashDiskMode::PrefixPermille { permille: 500 },
        CrashDiskMode::PrefixPermille { permille: 750 },
        CrashDiskMode::SuffixPermille { permille: 500 },
        CrashDiskMode::DropWindowPermille {
            start_permille: 250,
            drop_permille: 250,
        },
        CrashDiskMode::Tear4k { keep_upper: false },
        CrashDiskMode::Tear4k { keep_upper: true },
    ]
}

pub fn mode_label(mode: CrashDiskMode) -> String {
    match mode {
        CrashDiskMode::AllLost => "all-lost".to_owned(),
        CrashDiskMode::PrefixPermille { permille } => format!("prefix-{permille}"),
        CrashDiskMode::SuffixPermille { permille } => format!("suffix-{permille}"),
        CrashDiskMode::DropWindowPermille {
            start_permille,
            drop_permille,
        } => format!("drop-{start_permille}+{drop_permille}"),
        CrashDiskMode::Tear4k { keep_upper } => {
            if keep_upper {
                "tear4k-upper".to_owned()
            } else {
                "tear4k-lower".to_owned()
            }
        }
    }
}

#[derive(Debug)]
pub struct CrashSweepHit {
    pub target: MachineId,
    pub at: Timestamp,
    pub mode: CrashDiskMode,
    pub double_crash: bool,
    pub failure: Failure,
    pub triage: FailureTriage,
    pub program: Program,
    pub until: Timestamp,
    pub wall: Duration,
}

/// One forked world: which timestamp, target and mode it crashed with.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CrashSweepProbe {
    pub at: Timestamp,
    pub target: MachineId,
    pub mode: CrashDiskMode,
    pub double_crash: bool,
    pub failed: bool,
}

#[derive(Debug)]
pub struct CrashSweepReport {
    pub scout_wall: Duration,
    pub checkpoints_taken: usize,
    pub probes_run: usize,
    /// Every fork in the order it ran, so "every mode at every point, rotating
    /// the target" is a claim about this list rather than about a total.
    pub probes: Vec<CrashSweepProbe>,
    pub decided: usize,
    pub hits_by_mode: BTreeMap<String, usize>,
    pub unique_hits: Vec<CrashSweepHit>,
    pub total_wall: Duration,
}

/// Evenly sample `count` crash timestamps across the active write window, inset
/// a sixth of the scouted span at each end so no crash lands in startup or after
/// the workload has wound down. A single point lands in the middle.
pub fn sample_crash_points(
    ready_at: Timestamp,
    scout_end: Timestamp,
    count: usize,
) -> Vec<Timestamp> {
    let span_ns = scout_end.as_nanos().saturating_sub(ready_at.as_nanos());
    let lo_ns = ready_at.as_nanos().saturating_add(span_ns / 6);
    let hi_ns = scout_end.as_nanos().saturating_sub(span_ns / 6).max(lo_ns);
    let count = count.max(1);
    (0..count)
        .map(|i| {
            let frac = if count == 1 {
                0.5
            } else {
                i as f64 / (count - 1) as f64
            };
            Timestamp::from_nanos(lo_ns + ((hi_ns - lo_ns) as f64 * frac) as u64)
        })
        .collect()
}

/// Run a systematic structured crash-disk sweep across `(timestamp, target, mode)`.
pub fn crash_sweep<M: World>(
    mut scout: Run<M>,
    world: &mut impl Restore<M>,
    config: &CrashSweepConfig,
) -> Result<CrashSweepReport, BranchError<M::Error>> {
    if config.checkpoint_interval.is_zero() {
        return Err(BranchError::Held(
            "checkpoint_interval must be positive".into(),
        ));
    }
    let total_started = Instant::now();
    let scout_started = Instant::now();
    let (judging, unmeasurable) = judging_at_ready(&mut scout, config.judging.clone())?;
    if let Some(why) = unmeasurable {
        if judging.detect(&mut scout)?.0.is_none() {
            return Err(BranchError::Held(why));
        }
    }
    let ready_at = scout.now();
    let horizon_at = add_duration(ready_at, config.horizon);
    let mut checkpoints: Vec<Branch<M::Snapshot>> = Vec::new();
    checkpoints.push(scout.save()?);

    while scout.finished().is_none() && scout.now() < horizon_at {
        let next = add_duration(scout.now(), config.checkpoint_interval).min(horizon_at);
        let stop = scout.advance(next)?;
        if matches!(stop, Stop::Finished(_)) || scout.now() >= horizon_at {
            break;
        }
        if let Ok(cp) = scout.save() {
            checkpoints.push(cp);
        }
    }
    // Without a crash the workload has to pass, or every fork fails the same way
    // and the sweep names the mode it happened to be trying.
    if let Some(failure) = judging.detect(&mut scout)?.0 {
        return Err(BranchError::Held(format!(
            "the workload fails with no crash at all, so a crash sweep cannot tell what a crash \
             broke: {}",
            failure.detail
        )));
    }
    let scout_end = scout.now();
    let scout_wall = scout_started.elapsed();
    let (scout_program, scout_trace) = scout.into_parts();
    let scout_history = seedbox_branch::History {
        program: &scout_program,
        trace: &scout_trace,
    };

    let checkpoints_taken = checkpoints.len();
    let points = sample_crash_points(ready_at, scout_end, config.crash_points);

    let mut probes_run = 0usize;
    let mut probes = Vec::new();
    let mut decided = 0usize;
    let mut hits_by_mode: BTreeMap<String, usize> = BTreeMap::new();
    let mut seen_sigs: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    let mut unique_hits: Vec<CrashSweepHit> = Vec::new();
    let mut seq = 0usize;

    for (pt_idx, &crash_at) in points.iter().enumerate() {
        let rewind_to = sub_duration(crash_at, Duration::from_millis(5)).max(ready_at);
        // Crash points are strictly chronological: checkpoints strictly earlier
        // than this point's anchor will never be needed again, so drop them now
        // to reclaim CoW snapshot RAM for the per-point anchor below.
        let anchor_idx = checkpoint_before_index(&checkpoints, rewind_to);
        if anchor_idx > 0 {
            checkpoints.drain(..anchor_idx);
        }

        // Rewind once to `rewind_to`, inspect live targets, and keep this run
        // alive for the first mode while caching one point-local checkpoint for
        // the remaining modes at this timestamp (skipping repeated replays).
        let mut first_run = checkpoints[0].rewind(scout_history, rewind_to, world)?;
        let view = first_run.barrier(|b| b.view())?;
        let targets = running_targets(&view);
        if targets.is_empty() {
            drop(first_run);
            continue;
        }
        // Rotate target across crash points so every node gets hit without
        // multiplying probes by cluster size.
        let target = targets[pt_idx % targets.len()];

        let mut tasks = Vec::new();
        for &mode in &config.modes {
            let variants: &[bool] = if config.double_crash {
                &[false, true]
            } else {
                &[false]
            };
            for &is_double in variants {
                // Only run double-crash on AllLost + Tear4k(false) + Suffix(500)
                // to keep the matrix crisp and high-signal.
                if is_double
                    && !matches!(
                        mode,
                        CrashDiskMode::AllLost
                            | CrashDiskMode::SuffixPermille { .. }
                            | CrashDiskMode::Tear4k { keep_upper: false }
                    )
                {
                    continue;
                }
                seq += 1;
                let id = format!("cs{seq}");
                let span = if is_double {
                    build_crash_recovery_disk_span(
                        target,
                        mode,
                        crash_at,
                        config.crash_duration,
                        Duration::from_millis(40),
                        &id,
                    )
                } else {
                    build_crash_disk_span(target, mode, crash_at, config.crash_duration, &id)
                };
                if let Some(span) = span {
                    tasks.push((mode, is_double, span));
                }
            }
        }
        if tasks.is_empty() {
            drop(first_run);
            continue;
        }

        // Save a temporary point-local checkpoint right at `rewind_to` so every
        // subsequent mode at this timestamp restores in O(1) without replaying
        // `[anchor.at(), rewind_to]` again. If the snapshot store is full and
        // `checkpoints[0]` is the only remaining scout checkpoint (strictly
        // before `rewind_to`), drop it and retry: `point_anchor` is strictly
        // closer for both this point and every later chronological point.
        let mut point_anchor = if tasks.len() > 1 && rewind_to > checkpoints[0].at() {
            match first_run.save() {
                Ok(cp) => Some(cp),
                Err(err) if is_store_full(&err) && checkpoints.len() == 1 => {
                    checkpoints.remove(0);
                    match first_run.save() {
                        Ok(cp) => Some(cp),
                        Err(err) => return Err(err),
                    }
                }
                Err(err) if is_store_full(&err) => None,
                Err(err) => return Err(err),
            }
        } else {
            None
        };
        let mut initial_run = Some(first_run);

        for (mode, is_double, span) in tasks {
            probes_run += 1;
            let t0 = Instant::now();
            let probe_idx = probes.len();
            probes.push(CrashSweepProbe {
                at: crash_at,
                target,
                mode,
                double_crash: is_double,
                failed: false,
            });
            let mut branch = match initial_run.take() {
                Some(run) => run,
                None => match &point_anchor {
                    Some(cp) => cp.restore(world)?,
                    None => checkpoints[0].rewind(scout_history, rewind_to, world)?,
                },
            };
            branch.extend_pending(span.into_inputs())?;
            let until = add_duration(crash_at, config.probe_window);
            let _ = branch.advance(until)?;
            let observed_at = branch.now();
            let observation = Observation {
                until: observed_at,
                judged: judging.judge_unfinished(&mut branch)?,
            };
            let maybe_fail = judging.detect_at(&mut branch, observation)?.0;
            if maybe_fail.is_some() || finished_cleanly(&branch) {
                decided += 1;
            }
            if let Some(failure) = maybe_fail {
                probes[probe_idx].failed = true;
                let triage = triage_failure(&failure);
                let lbl = if is_double {
                    format!("{}+double", mode_label(mode))
                } else {
                    mode_label(mode)
                };
                let sig = format!("{}::{}", lbl, triage.signature);
                if triage.class == FailureClass::ExpectedFailStopOnEio {
                    // A node that fail-stops on the disk error this mode
                    // injected is doing what it should, and the sweep does
                    // not report it. Counting it per mode anyway made
                    // `hits_by_mode` disagree with the hits themselves.
                    drop(branch);
                    continue;
                }
                *hits_by_mode.entry(lbl.clone()).or_insert(0) += 1;
                if seen_sigs.insert(sig) {
                    let (program, _) = branch.into_parts();
                    unique_hits.push(CrashSweepHit {
                        target,
                        at: crash_at,
                        mode,
                        double_crash: is_double,
                        failure,
                        triage,
                        program,
                        until,
                        wall: t0.elapsed(),
                    });
                    continue;
                }
            }
            drop(branch);
        }
        // If we dropped `checkpoints[0]` to make room for `point_anchor`, retain
        // `point_anchor` as the anchor for any subsequent chronological point.
        if let Some(cp) = point_anchor.take() {
            if pt_idx + 1 < points.len()
                && checkpoints.first().is_none_or(|first| first.at() > cp.at())
            {
                checkpoints.insert(0, cp);
            }
        }
    }

    Ok(CrashSweepReport {
        scout_wall,
        checkpoints_taken,
        probes_run,
        probes,
        decided,
        hits_by_mode,
        unique_hits,
        total_wall: total_started.elapsed(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crash_points_are_evenly_spaced_inside_the_write_window() {
        let ready = Timestamp::from_nanos(1_000);
        let end = Timestamp::from_nanos(7_000);
        // A sixth of the 6000ns span is inset at each end, leaving [2000, 6000].
        assert_eq!(
            sample_crash_points(ready, end, 5)
                .iter()
                .map(|t| t.as_nanos())
                .collect::<Vec<_>>(),
            vec![2_000, 3_000, 4_000, 5_000, 6_000]
        );
        // One point lands in the middle of that window, and zero is one.
        assert_eq!(
            sample_crash_points(ready, end, 1)
                .iter()
                .map(|t| t.as_nanos())
                .collect::<Vec<_>>(),
            vec![4_000]
        );
        assert_eq!(sample_crash_points(ready, end, 0).len(), 1);
        // A workload that never got going still yields a point to crash at.
        assert_eq!(
            sample_crash_points(ready, ready, 3)
                .iter()
                .map(|t| t.as_nanos())
                .collect::<Vec<_>>(),
            vec![1_000, 1_000, 1_000]
        );
    }
}
