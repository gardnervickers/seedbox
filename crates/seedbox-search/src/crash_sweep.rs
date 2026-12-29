//! Systematic Epoch-Driven CoW Crash-Disk Fork Sweeper (ALICE / CrashMonkey /
//! Vinter / EXPLODE style).
//!
//! When disk epoch telemetry is available (PV worlds):
//! 1. Scouts dirty pre-`Flush` epochs during the clean walk (skipping empty
//!    `unflushed == 0` barriers).
//! 2. Rewinds from the pre-epoch clean checkpoint, arms `What::BlockRequest {
//!    target, op: Flush, nth }` to hold the flush unwritten, crashes cleanly,
//!    and previews every candidate `CrashDiskMode` on the host `Store` via
//!    `Run::preview_crash_modes` in microseconds — skipping duplicate
//!    `surviving_disk` SHA-256 digests before launching any recovery VM!
//! 3. Supports chronological write-order modes (`WriteOrderPrefixPermille`,
//!    `WriteOrderSuffixPermille`, `KeepLastWriteRequest`), PACE correlated
//!    2-node crashes, and 2-stage block-I/O-driven double-crashes (JBD2 journal
//!    replay + post-boot app WAL flushes).
//!
//! When running over a mock `World` without `DiskTelemetry`, falls back cleanly
//! to `sample_crash_points`.
use crate::{
    add_duration,
    causal::FaultInteraction,
    faults::{build_crash_disk_span, build_crash_recovery_disk_span, running_targets, FaultKind},
    knowledge::{CounterfactualScore, PendingCrashWork},
    repro::Judging,
    search::{checkpoint_before, finished_cleanly, judging_at_ready},
    sub_duration, triage_failure,
    wave::{CrashEpochTask, EmitterKind, SlotOutcome},
    Failure, FailureClass, FailureTriage, Observation, World,
};
use seedbox_branch::{Branch, Entry, Error as BranchError, Input, Program, Restore, Run, Stop};
use seedbox_driver::{
    driver::{Action, FaultHandle, HealTarget, InputKey, MachineId, Target},
    pv::{CrashDiskMode, DeviceFault, DiskOp},
};
use seedbox_machine::machine::Timestamp;
use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant};

#[derive(Clone, Debug)]
pub struct CrashSweepConfig {
    pub horizon: Duration,
    pub probe_window: Duration,
    pub checkpoint_interval: Duration,
    pub crash_points: usize,
    pub crash_duration: Duration,
    pub double_crash: bool,
    pub modes: Vec<CrashDiskMode>,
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
        CrashDiskMode::Tear4k { keep_upper: false },
        CrashDiskMode::Tear4k { keep_upper: true },
        CrashDiskMode::KeepLastWriteRequest,
        CrashDiskMode::WriteOrderPrefixPermille { permille: 500 },
        CrashDiskMode::WriteOrderSuffixPermille { permille: 500 },
        CrashDiskMode::PrefixPermille { permille: 500 },
        CrashDiskMode::DropWindowPermille {
            start_permille: 250,
            drop_permille: 250,
        },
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
        CrashDiskMode::WriteOrderPrefixPermille { permille } => format!("write-prefix-{permille}"),
        CrashDiskMode::WriteOrderSuffixPermille { permille } => format!("write-suffix-{permille}"),
        CrashDiskMode::KeepLastWriteRequest => "keep-last-write".to_owned(),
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
    pub modes_previewed: usize,
    pub boots_deduped: usize,
    pub probes: Vec<CrashSweepProbe>,
    pub decided: usize,
    pub hits_by_mode: BTreeMap<String, usize>,
    pub unique_hits: Vec<CrashSweepHit>,
    pub total_wall: Duration,
}

/// Evenly sample `count` crash timestamps across the active write window, inset
/// a sixth of the scouted span at each end so no crash lands in startup or after
/// the workload has wound down.
pub fn sample_crash_points(
    ready_at: Timestamp,
    scout_end: Timestamp,
    count: usize,
) -> Vec<Timestamp> {
    let span_ns = scout_end.as_nanos().saturating_sub(ready_at.as_nanos());
    let lo_ns = ready_at.as_nanos().saturating_add(span_ns / 6);
    let hi_ns = scout_end.as_nanos().saturating_sub(span_ns / 6).max(lo_ns);
    let count = count.max(1);
    let mut pts: Vec<Timestamp> = (0..count)
        .map(|i| {
            let frac = if count == 1 {
                0.5
            } else {
                i as f64 / (count - 1) as f64
            };
            let delta = ((hi_ns.saturating_sub(lo_ns)) as f64 * frac) as u64;
            Timestamp::from_nanos(lo_ns.saturating_add(delta).min(hi_ns))
        })
        .collect();
    pts.dedup();
    pts
}

/// Execute one `SlotOperation::CrashEpochProbe` inside a cooperative `hunt` wave.
#[allow(clippy::too_many_arguments)]
pub(crate) fn execute_crash_slot<M: World>(
    round: usize,
    slot_id: usize,
    sim_seed: u64,
    task: CrashEpochTask,
    checkpoints: &[Branch<M::Snapshot>],
    world: &mut impl Restore<M>,
    judging: &Judging,
    probe_window: Duration,
    crash_duration: Duration,
    enable_double_crash: bool,
    boot_flush_baseline: Option<u64>,
) -> Result<SlotOutcome, BranchError<M::Error>> {
    let started = Instant::now();
    match task {
        CrashEpochTask::PreviewEpoch {
            target,
            peer_for_pace,
            checkpoint_at_ns,
            flush_ordinal,
            flush_ordinal_from_checkpoint,
            crash_at_ns,
            dirty_sectors,
            candidate_modes,
            use_write_hold,
        } => {
            let anchor = checkpoint_before(checkpoints, Timestamp::from_nanos(checkpoint_at_ns));
            let mut run = anchor.restore(world)?;
            let mut held = false;
            if let Some(t_ns) = crash_at_ns {
                let target_at = Timestamp::from_nanos(t_ns).max(run.now());
                let _ = run.advance(target_at)?;
                held = true;
            } else {
                let op = if use_write_hold {
                    DiskOp::Write
                } else {
                    DiskOp::Flush
                };
                let arm_at = run.now();
                let arm_key = InputKey::new(format!("cs-arm-r{round}-s{slot_id}")).unwrap();
                run.extend_pending(vec![Input::block_request(
                    arm_at,
                    arm_key,
                    Target::Machine(target),
                    op,
                    flush_ordinal_from_checkpoint.max(1),
                )])?;
                // Watch for the block-request hold (emitted as BreakHit in trace)
                // up to 4 seconds past the checkpoint.
                let deadline = add_duration(arm_at, Duration::from_secs(4));
                let _ = run.advance_watching(
                    deadline,
                    Some(Duration::from_millis(5)),
                    |trace, from| {
                        for rec in trace.since(from) {
                            if matches!(
                                &rec.entry,
                                Entry::Event(ev)
                                    if matches!(
                                        &**ev,
                                        seedbox_driver::driver::EventKind::BreakHit { machine, .. }
                                            if *machine == target
                                    )
                            ) {
                                held = true;
                                return true;
                            }
                        }
                        false
                    },
                )?;
            }
            let hold_at = run.now();
            // Crash cleanly at hold_at so PV exports SBXSTOR3 to host without
            // rebooting, clearing `self.held`.
            let crash_key = InputKey::new(format!("cs-prev-r{round}-s{slot_id}")).unwrap();
            run.extend_pending(vec![Input::action(
                hold_at,
                crash_key,
                Action::Crash(Target::Machine(target)),
            )])?;
            let _ = run.advance(add_duration(hold_at, Duration::from_millis(1)))?;
            let preview = run.preview_crash_modes(target, &candidate_modes)?;
            drop(run);

            let mut dedup_local: BTreeSet<String> = BTreeSet::new();
            let mut queued = Vec::new();
            let mut previewed_count = 0usize;
            if let Some(entries) = preview {
                previewed_count = entries.len();
                for (mode, lost, digest) in entries {
                    if mode != CrashDiskMode::AllLost && lost == 0 {
                        continue;
                    }
                    if !dedup_local.insert(digest.clone()) {
                        continue;
                    }
                    queued.push(PendingCrashWork {
                        sim_seed,
                        target,
                        peer_for_pace: None,
                        checkpoint_at_ns: anchor.at().as_nanos(),
                        flush_ordinal,
                        flush_ordinal_from_checkpoint,
                        crash_at_ns,
                        mode,
                        double_crash_flush_nth: None,
                        use_write_hold,
                        surviving_digest: digest.clone(),
                        dirty_sectors,
                    });
                    // Stage II+: schedule 2-stage JBD2 & app-WAL I/O double-crashes.
                    if enable_double_crash
                        && matches!(
                            mode,
                            CrashDiskMode::AllLost
                                | CrashDiskMode::Tear4k { keep_upper: false }
                                | CrashDiskMode::KeepLastWriteRequest
                        )
                    {
                        // Stage A: JBD2 journal replay flush #1
                        queued.push(PendingCrashWork {
                            sim_seed,
                            target,
                            peer_for_pace: None,
                            checkpoint_at_ns: anchor.at().as_nanos(),
                            flush_ordinal,
                            flush_ordinal_from_checkpoint,
                            crash_at_ns,
                            mode,
                            double_crash_flush_nth: Some(1),
                            use_write_hold,
                            surviving_digest: format!("{digest}+dc-jbd2"),
                            dirty_sectors,
                        });
                        // Stage B: post-boot application WAL flush
                        if let Some(boot_f) = boot_flush_baseline {
                            queued.push(PendingCrashWork {
                                sim_seed,
                                target,
                                peer_for_pace: None,
                                checkpoint_at_ns: anchor.at().as_nanos(),
                                flush_ordinal,
                                flush_ordinal_from_checkpoint,
                                crash_at_ns,
                                mode,
                                double_crash_flush_nth: Some(boot_f.saturating_add(1)),
                                use_write_hold,
                                surviving_digest: format!("{digest}+dc-wal"),
                                dirty_sectors,
                            });
                        }
                    }
                    // Stage III+: PACE correlated 2-node pre-flush crash.
                    if let Some(peer) = peer_for_pace {
                        if matches!(
                            mode,
                            CrashDiskMode::AllLost | CrashDiskMode::KeepLastWriteRequest
                        ) {
                            queued.push(PendingCrashWork {
                                sim_seed,
                                target,
                                peer_for_pace: Some(peer),
                                checkpoint_at_ns: anchor.at().as_nanos(),
                                flush_ordinal,
                                flush_ordinal_from_checkpoint,
                                crash_at_ns,
                                mode,
                                double_crash_flush_nth: None,
                                use_write_hold,
                                surviving_digest: format!("{digest}+pace-{}", peer.index()),
                                dirty_sectors,
                            });
                        }
                    }
                }
            }
            let _ = held;
            Ok(SlotOutcome {
                round,
                slot_id,
                sim_seed,
                emitter: EmitterKind::CrashSweep,
                parent_cell: None,
                action_keys: Vec::new(),
                timing_coords: Vec::new(),
                fault_kinds: vec![FaultKind::Crash],
                span_actions: Vec::new(),
                decided: true,
                interaction: FaultInteraction {
                    interacted: true,
                    ..Default::default()
                },
                score: CounterfactualScore::default(),
                child_cell: None,
                failures: Vec::new(),
                primed_baseline: None,
                previewed_modes: queued,
                previewed_count,
                previewed_epoch_key: Some((sim_seed, target, flush_ordinal)),
                calibrated_boot_flushes: None,
                wall_ms: started.elapsed().as_secs_f64() * 1e3,
            })
        }
        CrashEpochTask::RunMode(work) => {
            let anchor =
                checkpoint_before(checkpoints, Timestamp::from_nanos(work.checkpoint_at_ns));
            let mut run = anchor.restore(world)?;
            let arm_at = run.now();
            let mode_handle = FaultHandle::named(format!("cs-mode-r{round}-s{slot_id}")).unwrap();
            // Arm `CrashDisk` before the block-request hold or crash timestamp
            // so the mode is already installed in the worker when `Crash` fires
            // (a `DeviceFault` scheduled at the same timestamp as `Crash` while
            // suspended at `BreakHit` cannot settle before the crash runs).
            let mut pre_inputs = vec![Input {
                at: arm_at,
                key: InputKey::new(format!("cs-dm-r{round}-s{slot_id}")).unwrap(),
                what: seedbox_branch::What::Action {
                    action: Action::DeviceFault {
                        target: Target::Machine(work.target),
                        fault: DeviceFault::CrashDisk { mode: work.mode },
                    },
                    handle: Some(mode_handle.clone()),
                },
            }];
            if let Some(t_ns) = work.crash_at_ns {
                run.extend_pending(pre_inputs)?;
                let target_at = Timestamp::from_nanos(t_ns).max(run.now());
                let _ = run.advance(target_at)?;
            } else {
                let op = if work.use_write_hold {
                    DiskOp::Write
                } else {
                    DiskOp::Flush
                };
                pre_inputs.push(Input::block_request(
                    arm_at,
                    InputKey::new(format!("cs-arm-r{round}-s{slot_id}")).unwrap(),
                    Target::Machine(work.target),
                    op,
                    work.flush_ordinal_from_checkpoint.max(1),
                ));
                run.extend_pending(pre_inputs)?;
                let deadline = add_duration(arm_at, Duration::from_secs(4));
                let _ = run.advance_watching(
                    deadline,
                    Some(Duration::from_millis(5)),
                    |trace, from| {
                        trace.since(from).any(|r| {
                            matches!(
                                &r.entry,
                                Entry::Event(ev)
                                    if matches!(
                                        &**ev,
                                        seedbox_driver::driver::EventKind::BreakHit { machine, .. }
                                            if *machine == work.target
                                    )
                            )
                        })
                    },
                )?;
            }
            let hold_at = run.now();
            let reboot_at = add_duration(hold_at, crash_duration);
            let mut inputs = vec![Input::action(
                hold_at,
                InputKey::new(format!("cs-c1-r{round}-s{slot_id}")).unwrap(),
                Action::Crash(Target::Machine(work.target)),
            )];
            if let Some(peer) = work.peer_for_pace {
                inputs.push(Input::action(
                    hold_at,
                    InputKey::new(format!("cs-pace-c-r{round}-s{slot_id}")).unwrap(),
                    Action::Crash(Target::Machine(peer)),
                ));
                inputs.push(Input::action(
                    reboot_at,
                    InputKey::new(format!("cs-pace-rb-r{round}-s{slot_id}")).unwrap(),
                    Action::Reboot(Target::Machine(peer)),
                ));
            }
            inputs.push(Input::action(
                reboot_at,
                InputKey::new(format!("cs-rb1-r{round}-s{slot_id}")).unwrap(),
                Action::Reboot(Target::Machine(work.target)),
            ));
            inputs.push(Input::action(
                reboot_at,
                InputKey::new(format!("cs-heal-r{round}-s{slot_id}")).unwrap(),
                Action::Heal(HealTarget::Handle(mode_handle)),
            ));
            if let Some(dc_nth) = work.double_crash_flush_nth {
                inputs.push(Input::block_request(
                    reboot_at,
                    InputKey::new(format!("cs-dc-arm-r{round}-s{slot_id}")).unwrap(),
                    Target::Machine(work.target),
                    DiskOp::Flush,
                    dc_nth.max(1),
                ));
            }
            run.extend_pending(inputs)?;

            let mut calibrated = None;
            if let Some(_dc_nth) = work.double_crash_flush_nth {
                let dc_deadline = add_duration(reboot_at, Duration::from_secs(4));
                let mut dc_hit = false;
                let _ = run.advance_watching(
                    dc_deadline,
                    Some(Duration::from_millis(5)),
                    |trace, from| {
                        for rec in trace.since(from) {
                            if rec.at >= reboot_at
                                && matches!(
                                    &rec.entry,
                                    Entry::Event(ev)
                                        if matches!(
                                            &**ev,
                                            seedbox_driver::driver::EventKind::BreakHit { machine, .. }
                                                if *machine == work.target
                                        )
                                )
                            {
                                dc_hit = true;
                                return true;
                            }
                        }
                        false
                    },
                )?;
                if dc_hit {
                    let c2_at = run.now();
                    let rb2_at = add_duration(c2_at, crash_duration);
                    run.extend_pending(vec![
                        Input::action(
                            c2_at,
                            InputKey::new(format!("cs-c2-r{round}-s{slot_id}")).unwrap(),
                            Action::Crash(Target::Machine(work.target)),
                        ),
                        Input::action(
                            rb2_at,
                            InputKey::new(format!("cs-rb2-r{round}-s{slot_id}")).unwrap(),
                            Action::Reboot(Target::Machine(work.target)),
                        ),
                    ])?;
                }
            } else if boot_flush_baseline.is_none() && work.mode == CrashDiskMode::AllLost {
                // Calibrate clean-reboot flush count between Reboot and Ready.
                let _ = run.advance(add_duration(reboot_at, Duration::from_millis(500)))?;
                if let Ok(Some(dt)) = run.disk_telemetry(work.target) {
                    calibrated = Some((sim_seed, work.target, dt.total_flushes));
                }
            }

            let until = add_duration(hold_at, probe_window);
            let _ = run.advance(until)?;
            let obs = Observation {
                until: run.now(),
                judged: judging.judge_unfinished(&mut run)?,
            };
            let failures = judging.detect_all_at(&mut run, obs)?.0;
            let decided = !failures.is_empty() || finished_cleanly(&run);
            drop(run);

            Ok(SlotOutcome {
                round,
                slot_id,
                sim_seed,
                emitter: EmitterKind::CrashSweep,
                parent_cell: None,
                action_keys: Vec::new(),
                timing_coords: Vec::new(),
                fault_kinds: vec![if work.double_crash_flush_nth.is_some() {
                    FaultKind::CrashRecovery
                } else {
                    FaultKind::Crash
                }],
                span_actions: Vec::new(),
                decided,
                interaction: FaultInteraction {
                    interacted: true,
                    ..Default::default()
                },
                score: CounterfactualScore::default(),
                child_cell: None,
                failures,
                primed_baseline: None,
                previewed_modes: Vec::new(),
                previewed_count: 0,
                previewed_epoch_key: None,
                calibrated_boot_flushes: calibrated,
                wall_ms: started.elapsed().as_secs_f64() * 1e3,
            })
        }
    }
}

/// Run a systematic structured crash-disk sweep (epoch-driven when disk
/// telemetry is available, falling back to `sample_crash_points` on mock worlds).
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

    let mut clean_baseline = crate::knowledge::CleanSpineBaseline {
        sim_seed: 1,
        ready_at,
        horizon_end: horizon_at,
        ..Default::default()
    };
    let mut flushes_at_cp: BTreeMap<MachineId, u64> = BTreeMap::new();
    let mut last_cp_at = ready_at;

    while scout.finished().is_none() && scout.now() < horizon_at {
        let next = add_duration(scout.now(), config.checkpoint_interval).min(horizon_at);
        let stop = scout.advance(next)?;
        let view = scout.barrier(|b| b.view())?;
        let step_at = scout.now();
        for (m, dt) in crate::causal_tree::collect_disk_telemetry(&mut scout, &view) {
            let prev_f = flushes_at_cp.get(&m).copied().unwrap_or(0);
            clean_baseline.record_disk_epochs(m, &dt, last_cp_at, prev_f, step_at);
        }
        if matches!(stop, Stop::Finished(_)) || scout.now() >= horizon_at {
            break;
        }
        if let Ok(cp) = scout.save() {
            last_cp_at = cp.at();
            for (m, dt) in crate::causal_tree::collect_disk_telemetry(&mut scout, &view) {
                flushes_at_cp.insert(m, dt.total_flushes);
            }
            checkpoints.push(cp);
        }
    }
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

    let mut probes_run = 0usize;
    let mut modes_previewed = 0usize;
    let mut boots_deduped = 0usize;
    let mut probes = Vec::new();
    let mut decided = 0usize;
    let mut hits_by_mode: BTreeMap<String, usize> = BTreeMap::new();
    let mut seen_sigs: BTreeSet<String> = BTreeSet::new();
    let mut unique_hits: Vec<CrashSweepHit> = Vec::new();

    // Epoch-driven path (PV worlds with real disk telemetry).
    let epochs = clean_baseline.select_stratified_epochs(config.crash_points.max(1));
    if !epochs.is_empty() {
        let mut seen_digests: BTreeSet<(MachineId, String)> = BTreeSet::new();
        let mut boot_flushes: BTreeMap<MachineId, u64> = BTreeMap::new();
        for (ep_idx, ep) in epochs.iter().enumerate() {
            let preview_out = execute_crash_slot(
                0,
                ep_idx,
                1,
                CrashEpochTask::PreviewEpoch {
                    target: ep.machine,
                    peer_for_pace: None,
                    checkpoint_at_ns: ep.checkpoint_at.as_nanos(),
                    flush_ordinal: ep.flush_ordinal,
                    flush_ordinal_from_checkpoint: ep.flush_ordinal_from_checkpoint.max(1),
                    crash_at_ns: ep.crash_at_ns,
                    dirty_sectors: ep.dirty_sectors,
                    candidate_modes: config.modes.clone(),
                    use_write_hold: false,
                },
                &checkpoints,
                world,
                &judging,
                config.probe_window,
                config.crash_duration,
                config.double_crash,
                boot_flushes.get(&ep.machine).copied(),
            )?;
            modes_previewed += preview_out.previewed_count;
            let mut work_items = Vec::new();
            for item in preview_out.previewed_modes {
                if seen_digests.insert((item.target, item.surviving_digest.clone())) {
                    work_items.push(item);
                } else {
                    boots_deduped += 1;
                }
            }
            for (w_idx, work) in work_items.into_iter().enumerate() {
                let t0 = Instant::now();
                let is_double = work.double_crash_flush_nth.is_some();
                let mode = work.mode;
                let target = work.target;
                let cp_ts = Timestamp::from_nanos(work.checkpoint_at_ns);
                probes_run += 1;
                let p_idx = probes.len();
                probes.push(CrashSweepProbe {
                    at: cp_ts,
                    target,
                    mode,
                    double_crash: is_double,
                    failed: false,
                });
                let out = execute_crash_slot(
                    ep_idx + 1,
                    w_idx,
                    1,
                    CrashEpochTask::RunMode(work),
                    &checkpoints,
                    world,
                    &judging,
                    config.probe_window,
                    config.crash_duration,
                    config.double_crash,
                    boot_flushes.get(&target).copied(),
                )?;
                if let Some((_, m, bf)) = out.calibrated_boot_flushes {
                    boot_flushes.entry(m).or_insert(bf);
                }
                if out.decided {
                    decided += 1;
                }
                for failure in out.failures {
                    probes[p_idx].failed = true;
                    let triage = triage_failure(&failure);
                    let lbl = if is_double {
                        format!("{}+double", mode_label(mode))
                    } else {
                        mode_label(mode)
                    };
                    let sig = format!("{}::{}", lbl, triage.signature);
                    if triage.class != FailureClass::ExpectedFailStopOnEio {
                        *hits_by_mode.entry(lbl).or_insert(0) += 1;
                        if seen_sigs.insert(sig) {
                            let program = failure.program.clone();
                            let until = failure.observed.until;
                            unique_hits.push(CrashSweepHit {
                                target,
                                at: cp_ts,
                                mode,
                                double_crash: is_double,
                                failure,
                                triage,
                                program,
                                until,
                                wall: t0.elapsed(),
                            });
                        }
                    }
                }
            }
        }
        return Ok(CrashSweepReport {
            scout_wall,
            checkpoints_taken: checkpoints.len(),
            probes_run,
            modes_previewed,
            boots_deduped,
            probes,
            decided,
            hits_by_mode,
            unique_hits,
            total_wall: total_started.elapsed(),
        });
    }

    // Fallback timestamp-grid path (for mock worlds without disk telemetry).
    let points = sample_crash_points(ready_at, scout_end, config.crash_points);
    let mut seq = 0usize;
    for (pt_idx, &crash_at) in points.iter().enumerate() {
        let rewind_to = sub_duration(crash_at, Duration::from_millis(5)).max(ready_at);
        let anchor = checkpoint_before(&checkpoints, rewind_to);
        let targets: Vec<MachineId> = {
            let mut probe = anchor.rewind(scout_history, rewind_to, world)?;
            let view = probe.barrier(|b| b.view())?;
            let running = running_targets(&view);
            drop(probe);
            running
        };
        if targets.is_empty() {
            continue;
        }
        let target = targets[pt_idx % targets.len()];

        for &mode in &config.modes {
            let variants: &[bool] = if config.double_crash {
                &[false, true]
            } else {
                &[false]
            };
            for &is_double in variants {
                if is_double
                    && !matches!(
                        mode,
                        CrashDiskMode::AllLost
                            | CrashDiskMode::SuffixPermille { .. }
                            | CrashDiskMode::Tear4k { keep_upper: false }
                            | CrashDiskMode::KeepLastWriteRequest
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
                let Some(span) = span else { continue };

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
                let mut branch = anchor.rewind(scout_history, rewind_to, world)?;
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
                        drop(branch);
                        continue;
                    }
                    *hits_by_mode.entry(lbl).or_insert(0) += 1;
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
        }
    }

    Ok(CrashSweepReport {
        scout_wall,
        checkpoints_taken: checkpoints.len(),
        probes_run,
        modes_previewed,
        boots_deduped,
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
        let ready = Timestamp::from_nanos(1_000_000_000);
        let end = Timestamp::from_nanos(7_000_000_000);
        let pts = sample_crash_points(ready, end, 4);
        assert_eq!(pts.len(), 4);
        assert_eq!(pts[0].as_nanos(), 2_000_000_000);
        assert_eq!(pts[3].as_nanos(), 6_000_000_000);
    }

    #[test]
    fn mode_labels_cover_all_write_order_and_lba_variants() {
        assert_eq!(
            mode_label(CrashDiskMode::KeepLastWriteRequest),
            "keep-last-write"
        );
        assert_eq!(
            mode_label(CrashDiskMode::WriteOrderPrefixPermille { permille: 500 }),
            "write-prefix-500"
        );
        assert_eq!(
            mode_label(CrashDiskMode::WriteOrderSuffixPermille { permille: 500 }),
            "write-suffix-500"
        );
    }

    #[test]
    fn sample_crash_points_deduplicates_narrow_or_inverted_windows() {
        // Inverted window: ready_at > scout_end must not emit duplicate points.
        let inv = sample_crash_points(Timestamp::from_nanos(1), Timestamp::from_nanos(0), 6);
        assert_eq!(inv, vec![Timestamp::from_nanos(1)]);

        // Narrow window with fewer distinct nanoseconds than requested count.
        let narrow = sample_crash_points(Timestamp::from_nanos(10), Timestamp::from_nanos(14), 6);
        for w in narrow.windows(2) {
            assert!(
                w[0] < w[1],
                "duplicate or unsorted crash points: {narrow:?}"
            );
        }
    }
}
