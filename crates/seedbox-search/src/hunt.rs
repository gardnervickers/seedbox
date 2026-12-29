//! Wave-synchronized, effort-scaled multi-lane campaign runner (`seedbox-search hunt`):
//!
//! 1. **Preflight**: verifies clean 0-fault control exits 0, measures workload
//!    duration to auto-size `horizon` and `probe_window`, and simultaneously
//!    captures the step-windowed `CleanSpineBaseline` (`B_d`, `W^clean`,
//!    `CausalGraph`, `DiskEpochTable`) so Stage I (`Effort::Low`) pays 0 extra
//!    clean rollouts.
//! 2. **Wave-Decoupled Parallel Execution (`--effort` / `--waves` / `--time-budget`,
//!    `--wave-size W` independent of `--lanes L`)**: `CampaignPlanner` emits
//!    deterministic waves of `W_r` slots plus wave-(r-1) `ShrinkAuxJob`s across
//!    `L` parked worker threads, then commits outcomes in canonical `slot_id`
//!    order so `--lanes 1` and `--lanes 16` produce bit-for-bit identical
//!    results.
//! 3. **Anytime Wall-Time Bounding (`--time-budget`)**: Checked strictly
//!    between committed waves; `report.json` records `waves_completed` for exact
//!    reproduction via `--waves <waves_completed>`.
use crate::{
    archive::ResidualCellKey,
    causal_tree::{execute_tree_slot, run_clean_spine, PrimedCleanSpine},
    coverage::CoverageConfig,
    crash_sweep::execute_crash_slot,
    effort::{
        estimate_campaign_wall_ms, CurriculumConfig, EffortLevel, FaultMenuSpec, SeedPoolSpec,
    },
    general_oracles::{
        advance_capturing_quiet_branch, probe_quiet_window, quiet_measurement_gap, CleanBaseline,
        QuietWindowReport,
    },
    knowledge::{CleanSpineBaseline, CounterfactualNovelty},
    plain::execute_plain_slot,
    repro::{Judging, Reproducer, SweepParam},
    runner::{
        boot_run,
        world::{replay_in_world, sweep_in_world, BranchWorld},
        PreparedProject, ProjectInputs, SessionRestore,
    },
    shrink::{shrink, ShrinkConfig},
    signals::Detector,
    triage_failure,
    wave::{
        AuxOutcome, CampaignPlanner, EmitterKind, ShrinkAuxJob, SlotOperation, SlotOutcome,
        TriggerWindowSummary, WaveSummary,
    },
    Failure, FailureClass, FailureTriage, Observation, Readiness, World,
};
use seedbox_branch::{Branch, Restore, Run};
use seedbox_driver::driver::WorldFootprint;
use seedbox_machine::machine::{ExitReason, Timestamp};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::PathBuf,
    sync::Mutex,
    time::{Duration, Instant},
};

/// Why a wave campaign stopped.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CampaignStopReason {
    WavesCompleted,
    TimeBudgetReached,
    FirstHitStopped,
    NoWorkRemaining,
}

/// Configuration for a wave-synchronized, effort-scaled campaign.
#[derive(Clone, Debug)]
pub struct HuntConfig {
    pub arms: Vec<EmitterKind>,
    pub effort: Option<EffortLevel>,
    pub waves: Option<usize>,
    pub wave_size: Option<usize>,
    pub time_budget: Option<Duration>,
    pub seeds: SeedPoolSpec,
    pub lanes: usize,
    pub faults: FaultMenuSpec,
    pub keywords: Option<Vec<String>>,
    pub horizon: Option<Duration>,
    pub probe_window: Option<Duration>,
    pub checkpoint_interval: Duration,
    pub fault_duration_min: Duration,
    pub fault_duration_max: Duration,
    pub skip_preflight: bool,
    pub damaged_project: Option<PathBuf>,
    pub verify_cold: bool,
    pub out_dir: Option<PathBuf>,
    pub coverage: CoverageConfig,
    pub max_faults_per_step: Option<usize>,
    pub stop_on_first_failure: bool,
    pub auto_shrink: bool,
    pub judging: Judging,
}

impl Default for HuntConfig {
    fn default() -> Self {
        Self {
            arms: vec![
                EmitterKind::CausalTree,
                EmitterKind::CrashSweep,
                EmitterKind::Plain,
            ],
            effort: Some(EffortLevel::Medium),
            waves: None,
            wave_size: None,
            time_budget: None,
            seeds: SeedPoolSpec::Auto { base_seed: 1 },
            lanes: 4,
            faults: FaultMenuSpec::Auto,
            keywords: None,
            horizon: None,
            probe_window: None,
            checkpoint_interval: Duration::from_secs(1),
            fault_duration_min: Duration::from_millis(150),
            fault_duration_max: Duration::from_millis(1200),
            skip_preflight: false,
            damaged_project: None,
            verify_cold: true,
            out_dir: None,
            coverage: CoverageConfig::default(),
            max_faults_per_step: None,
            stop_on_first_failure: false,
            auto_shrink: true,
            judging: Judging::default(),
        }
    }
}

impl HuntConfig {
    /// Resolve target wave count from `--waves`, `--effort`, and `--time-budget`.
    pub fn resolved_max_waves(&self) -> Option<usize> {
        if let Some(w) = self.waves {
            return Some(w);
        }
        if let Some(eff) = self.effort {
            return Some(eff.target_waves());
        }
        if self.time_budget.is_some() {
            return None; // Escalate along C(r) until time budget stops wave dispatch.
        }
        Some(EffortLevel::Medium.target_waves())
    }

    pub fn curriculum(&self) -> CurriculumConfig {
        CurriculumConfig {
            fixed_wave_size: self.wave_size,
            max_waves: self.resolved_max_waves(),
            faults: self.faults.clone(),
            seeds: self.seeds.clone(),
            max_faults_per_step_cap: self.max_faults_per_step,
        }
    }
}

/// Measured clean (and optional damaged) preflight check.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PreflightSummary {
    pub clean_passed: bool,
    pub ready_at_ns: u64,
    pub finished_at_ns: u64,
    pub clean_wall_ms: f64,
    pub auto_horizon_ms: u64,
    pub auto_probe_window_ms: u64,
    pub damaged_caught: Option<bool>,
    pub baseline: CleanBaseline,
    pub quiet_window: Option<QuietWindowReport>,
}

/// Per-emitter aggregate statistics inside [`HuntReport`].
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct EmitterSummary {
    pub attempts: usize,
    pub decided: usize,
    pub failed_attempts: usize,
    pub unique_buckets: usize,
    pub cells_contributed: usize,
    pub wall_ms: f64,
    pub first_hit_wave: Option<usize>,
    pub first_hit_probe: Option<usize>,
}

/// Deduplicated failure bucket across all waves and emitters.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct FailureBucket {
    pub bucket_id: usize,
    pub class: FailureClass,
    pub signature: String,
    pub oracle_tag: Option<String>,
    pub alert_template: Option<String>,
    pub count: usize,
    pub found_by: Vec<String>,
    pub representative_arm: EmitterKind,
    pub representative_seed: u64,
    pub discovered_wave: usize,
    pub shrunk_inputs: Option<usize>,
    pub cold_reproduced: Option<bool>,
    pub reproducer_path: Option<String>,
    pub trigger_window: Option<TriggerWindowSummary>,
    pub detail: String,
}

/// Complete structured campaign report (`report.json` v2).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct HuntReport {
    pub effort: Option<EffortLevel>,
    pub waves_planned: Option<usize>,
    pub waves_completed: usize,
    pub stopped_reason: CampaignStopReason,
    pub prepare_wall_ms: f64,
    pub total_wall_ms: f64,
    pub lanes: usize,
    pub total_probes: usize,
    pub noops_pruned: usize,
    pub pre_fork_snaps: usize,
    pub residual_cells_discovered: usize,
    pub crash_modes_previewed: usize,
    pub crash_boots_deduped: usize,
    pub preflight: Option<PreflightSummary>,
    pub emitters: BTreeMap<EmitterKind, EmitterSummary>,
    pub waves: Vec<WaveSummary>,
    pub buckets: Vec<FailureBucket>,
}

/// Parse `--seeds` specification (`auto`, comma-separated `1,2`, or range `1..=4`).
pub fn parse_seeds(spec: &str, base_seed: u64) -> Result<SeedPoolSpec, String> {
    let trimmed = spec.trim();
    if trimmed.eq_ignore_ascii_case("auto") {
        return Ok(SeedPoolSpec::Auto { base_seed });
    }
    let mut seeds = Vec::new();
    for part in trimmed.split(',') {
        let p = part.trim();
        if p.is_empty() {
            continue;
        }
        if let Some((a, b)) = p.split_once("..=") {
            let start: u64 = a
                .trim()
                .parse()
                .map_err(|_| format!("invalid seed range start `{a}`"))?;
            let end: u64 = b
                .trim()
                .parse()
                .map_err(|_| format!("invalid seed range end `{b}`"))?;
            if end < start {
                return Err(format!("seed range `{p}` has end < start"));
            }
            if end - start > 64 {
                return Err(format!("seed range `{p}` exceeds 64 seeds"));
            }
            for s in start..=end {
                if !seeds.contains(&s) {
                    seeds.push(s);
                }
            }
        } else {
            let s: u64 = p
                .parse()
                .map_err(|_| format!("invalid seed `{p}` (expected u64 or start..=end)"))?;
            if !seeds.contains(&s) {
                seeds.push(s);
            }
        }
    }
    if seeds.is_empty() {
        return Err("seeds list cannot be empty".into());
    }
    Ok(SeedPoolSpec::Explicit(seeds))
}

/// Parse a human duration (`90s`, `10m`, `1h`, `500ms`) for `--time-budget`.
pub fn parse_duration(spec: &str) -> Result<Duration, String> {
    let s = spec.trim().to_ascii_lowercase();
    if let Some(ms) = s.strip_suffix("ms") {
        let v: u64 = ms
            .trim()
            .parse()
            .map_err(|_| format!("invalid duration `{spec}`"))?;
        if v == 0 {
            return Err("duration must be positive".into());
        }
        return Ok(Duration::from_millis(v));
    }
    if let Some(secs) = s.strip_suffix('s') {
        let v: u64 = secs
            .trim()
            .parse()
            .map_err(|_| format!("invalid duration `{spec}`"))?;
        if v == 0 {
            return Err("duration must be positive".into());
        }
        return Ok(Duration::from_secs(v));
    }
    if let Some(mins) = s.strip_suffix('m') {
        let v: u64 = mins
            .trim()
            .parse()
            .map_err(|_| format!("invalid duration `{spec}`"))?;
        if v == 0 {
            return Err("duration must be positive".into());
        }
        return Ok(Duration::from_secs(v.saturating_mul(60)));
    }
    if let Some(hrs) = s.strip_suffix('h') {
        let v: u64 = hrs
            .trim()
            .parse()
            .map_err(|_| format!("invalid duration `{spec}`"))?;
        if v == 0 {
            return Err("duration must be positive".into());
        }
        return Ok(Duration::from_secs(v.saturating_mul(3600)));
    }
    Err(format!(
        "invalid duration `{spec}` (expected suffix ms, s, m, or h, e.g. `90s` or `10m`)"
    ))
}

/// Validate coverage settings against the selected emitters before preparation.
pub fn validate_hunt_coverage(
    _arms: &[EmitterKind],
    coverage: &CoverageConfig,
) -> Result<(), String> {
    coverage.check()
}

/// Format a concise human-readable campaign summary.
pub fn format_hunt_summary(report: &HuntReport) -> String {
    let mut out = String::new();
    let eff = report.effort.map_or("custom", EffortLevel::as_str);
    out.push_str(&format!(
        "HUNT SUMMARY  effort={eff}  waves={}  probes={}  lanes={}  cells={}  noops_pruned={}  crash_deduped={}  buckets={}  wall={:.1}s  stop={:?}\n",
        report.waves_completed,
        report.total_probes,
        report.lanes,
        report.residual_cells_discovered,
        report.noops_pruned,
        report.crash_boots_deduped,
        report.buckets.len(),
        report.total_wall_ms / 1e3,
        report.stopped_reason,
    ));
    for (emitter, st) in &report.emitters {
        out.push_str(&format!(
            "  emitter={:<12} probes={:<4} decided={:<4} failed={:<3} buckets={:<2} cells={:<3} first_hit_wave={}\n",
            emitter.as_str(),
            st.attempts,
            st.decided,
            st.failed_attempts,
            st.unique_buckets,
            st.cells_contributed,
            st.first_hit_wave
                .map_or_else(|| "-".to_owned(), |w| w.to_string()),
        ));
    }
    for b in &report.buckets {
        let tw = b
            .trigger_window
            .as_ref()
            .map(|t| {
                format!(
                    " window={}({}/{})",
                    t.classification, t.reproduced_count, t.total_tested
                )
            })
            .unwrap_or_default();
        out.push_str(&format!(
            "  bucket #{:02} [{:?}] wave={} arm={} seed={} hits={} shrunk={:?} cold={:?}{}  sig={}\n",
            b.bucket_id,
            b.class,
            b.discovered_wave,
            b.representative_arm.as_str(),
            b.representative_seed,
            b.count,
            b.shrunk_inputs,
            b.cold_reproduced,
            tw,
            b.signature,
        ));
    }
    out
}

/// Abstract world factory so the exact same wave coordinator runs both over
/// real PV `PreparedProject` sessions and over deterministic in-memory
/// `ScriptedWorld` test harnesses.
pub trait HuntWorldFactory: Sync {
    type Machine: World<Error: std::fmt::Display, Snapshot: Send>;
    type WorldHandle: BranchWorld<Machine = Self::Machine> + Restore<Self::Machine> + Send;

    fn open_world(&self, seed: u64) -> Result<Self::WorldHandle, String>;
    fn service_names(&self, handle: &Self::WorldHandle) -> Vec<String>;
    fn torn_writes(&self) -> bool {
        false
    }
    /// Maximum live world sessions retained per worker lane across waves.
    /// Real hypervisor backends cap this to `1` so concurrent VMs stay bounded
    /// by `--lanes * machines` regardless of how many seeds a campaign primes.
    fn max_cached_worlds_per_lane(&self) -> usize {
        4
    }
}

struct HuntSessionWorld {
    session: seedbox_driver_execution::driver_world::branch::Session,
    _dir: tempfile::TempDir,
}

impl BranchWorld for HuntSessionWorld {
    type Machine = seedbox_driver_execution::driver_world::branch::Machine;

    fn boot(&mut self) -> Result<Run<Self::Machine>, String> {
        boot_run(&self.session)
    }

    fn service_names(&self) -> Vec<String> {
        self.session.service_names()
    }

    fn restore(
        &mut self,
        branch: &Branch<seedbox_driver_execution::driver_world::branch::Snapshot>,
    ) -> Result<Run<Self::Machine>, String> {
        let mut restorer = SessionRestore(&mut self.session);
        branch
            .restore(&mut restorer)
            .map_err(|e| format!("restore: {e}"))
    }
}

impl Restore<seedbox_driver_execution::driver_world::branch::Machine> for HuntSessionWorld {
    fn restore(
        &mut self,
        checkpoint: &seedbox_driver::driver::Checkpoint<
            seedbox_driver_execution::driver_world::branch::Snapshot,
        >,
    ) -> Result<
        seedbox_driver::driver::Driver<seedbox_driver_execution::driver_world::branch::Machine>,
        seedbox_driver::driver::Error<String>,
    > {
        self.session.restore(checkpoint)
    }
}

struct PvWorldFactory<'a> {
    prepared: &'a PreparedProject,
    coverage: &'a CoverageConfig,
    torn_writes: bool,
}

impl HuntWorldFactory for PvWorldFactory<'_> {
    type Machine = seedbox_driver_execution::driver_world::branch::Machine;
    type WorldHandle = HuntSessionWorld;

    fn open_world(&self, seed: u64) -> Result<HuntSessionWorld, String> {
        let (mut session, dir) = self.prepared.open_session(seed)?;
        self.coverage.enable(&mut session)?;
        Ok(HuntSessionWorld { session, _dir: dir })
    }

    fn service_names(&self, handle: &HuntSessionWorld) -> Vec<String> {
        handle.session.service_names()
    }

    fn torn_writes(&self) -> bool {
        self.torn_writes
    }

    fn max_cached_worlds_per_lane(&self) -> usize {
        1
    }
}

struct BucketAccum {
    triage: FailureTriage,
    discovered_wave: usize,
    discovered_slot: usize,
    representative_arm: EmitterKind,
    representative_seed: u64,
    failure: Failure,
    count: usize,
    found_by: BTreeSet<String>,
    shrunk_inputs: Option<usize>,
    cold_reproduced: Option<bool>,
    trigger_window: Option<TriggerWindowSummary>,
}

/// Generic deterministic wave-synchronized campaign engine testable directly on
/// in-memory worlds (`ScriptedWorld`) as well as real PV `PreparedProject`s.
///
/// `stop_after_wave`: optional wave-boundary stop predicate (for `--time-budget`
/// or deterministic test hooks); checked strictly *between* committed waves.
#[allow(clippy::too_many_arguments)]
pub fn run_hunt_in_world<F: HuntWorldFactory>(
    factory: &F,
    config: &HuntConfig,
    horizon: Duration,
    probe_window: Duration,
    judging: &Judging,
    preflight_summary: Option<PreflightSummary>,
    prepare_wall_ms: f64,
    stop_after_wave: impl Fn(usize) -> bool,
) -> Result<HuntReport, String> {
    let total_start = Instant::now();
    let step_window = step_window_for_horizon(horizon);
    let fault_duration_max = config
        .fault_duration_max
        .max((horizon / 4).min(Duration::from_secs(6)));
    let mut detector = Detector::default();
    if let Some(kws) = &config.keywords {
        detector.keywords = kws.clone();
    }

    let curriculum = config.curriculum();
    let primary_seed = curriculum.seeds.primary_seed();
    let mut planner = CampaignPlanner::new(
        primary_seed,
        curriculum,
        config.arms.clone(),
        horizon,
        step_window,
        probe_window,
        config.fault_duration_min,
        fault_duration_max,
        config.stop_on_first_failure,
    );

    // Prime the primary simulation seed once on the coordinator before Wave 0.
    let mut primary_world = factory.open_world(primary_seed)?;
    let services = factory.service_names(&primary_world);
    let primary_run = primary_world.boot()?;
    let primed0 = run_clean_spine(
        primary_run,
        primary_seed,
        horizon,
        step_window,
        &detector,
        judging.clone(),
        &config.coverage,
    )
    .map_err(|e| format!("clean spine seed {primary_seed}: {e}"))?;
    let active_judging = primed0.judging.clone();

    let mut buckets: BTreeMap<String, BucketAccum> = BTreeMap::new();
    let mut emitters: BTreeMap<EmitterKind, EmitterSummary> = BTreeMap::new();
    for &e in &config.arms {
        emitters.insert(e, EmitterSummary::default());
    }

    if let Some(bf) = primed0.baseline_failure {
        let triage = triage_failure(&bf);
        buckets.insert(
            triage.signature.clone(),
            BucketAccum {
                triage,
                discovered_wave: 0,
                discovered_slot: 0,
                representative_arm: config.arms[0],
                representative_seed: primary_seed,
                failure: bf,
                count: 1,
                found_by: BTreeSet::from([format!("baseline:s{primary_seed}")]),
                shrunk_inputs: None,
                cold_reproduced: None,
                trigger_window: None,
            },
        );
    }

    planner.seed_preflight(primed0.baseline, primed0.root_cell);

    let lanes = config.lanes.max(1);
    let mut lane_states: Vec<LaneState<F>> = (0..lanes).map(|_| LaneState::new()).collect();
    // Seed Lane 0 with the already-primed primary world + checkpoints so Wave 0
    // avoids a redundant cold boot and open_world call.
    lane_states[0].worlds.insert(
        primary_seed,
        (primary_world, primed0.checkpoints, primed0.judging),
    );
    let mut waves_log: Vec<WaveSummary> = Vec::new();
    let mut total_probes = 0usize;
    let stopped_reason;

    // Persistent per-lane worlds & prefix-hashed branch caches survive across
    // waves as pure transparent memoization (never altering wave decisions).
    loop {
        if planner.is_done() {
            stopped_reason = if planner.stop_on_first_failure && planner.first_hit_seen {
                CampaignStopReason::FirstHitStopped
            } else {
                CampaignStopReason::WavesCompleted
            };
            break;
        }
        if planner.round > 0 && stop_after_wave(planner.round) {
            stopped_reason = CampaignStopReason::TimeBudgetReached;
            break;
        }

        let plan = planner.plan_wave();
        if plan.slots.is_empty() && plan.aux_jobs.is_empty() {
            stopped_reason = CampaignStopReason::NoWorkRemaining;
            break;
        }

        // Read-only shared borrows into coordinator KB during parallel wave
        // execution (zero per-wave clones of baselines or novelty tables).
        let baselines_ref = &planner.kb.baselines;
        let boot_flushes_ref = &planner.kb.boot_flush_baseline;
        let novelty_ref = &planner.kb.novelty;
        #[allow(clippy::type_complexity)]
        let archive_meta: BTreeMap<
            (u64, ResidualCellKey),
            (Timestamp, usize, usize, &BTreeSet<u64>),
        > = planner
            .kb
            .archive
            .values()
            .map(|c| {
                (
                    (c.sim_seed, c.key),
                    (c.scene.at, c.depth, c.fault_spans, &c.lineage_features),
                )
            })
            .collect();

        #[allow(clippy::large_enum_variant)]
        enum WaveJob {
            Slot(crate::wave::SlotSpec),
            Aux(ShrinkAuxJob),
        }
        let mut jobs: Vec<WaveJob> = plan.slots.into_iter().map(WaveJob::Slot).collect();
        jobs.extend(plan.aux_jobs.into_iter().map(WaveJob::Aux));
        let stage = plan.stage;
        let active_lanes = lanes.min(jobs.len().max(1));
        let max_worlds_per_lane = factory.max_cached_worlds_per_lane().max(1);

        let queue = Mutex::new(std::collections::VecDeque::from(jobs));
        let slot_results: Mutex<Vec<SlotOutcome>> = Mutex::new(Vec::new());
        let aux_results: Mutex<Vec<AuxOutcome>> = Mutex::new(Vec::new());
        let err_out: Mutex<Option<String>> = Mutex::new(None);

        std::thread::scope(|scope| {
            for lane in lane_states.iter_mut().take(active_lanes) {
                scope.spawn(|| {
                    let LaneState {
                        worlds: lane_worlds,
                        cell_cache: lane_cell_cache,
                        cell_cache_order: lane_cell_order,
                    } = lane;

                    loop {
                        if err_out.lock().unwrap().is_some() {
                            break;
                        }
                        let next = {
                            let mut q = queue.lock().unwrap();
                            // Affinity work-stealing: prefer (1) a warm cached-branch
                            // TreeProbe, (2) any job whose sim_seed is already booted
                            // in this lane, else (3) front of queue. Purely transparent
                            // to wave outputs (canonicalized by slot_id at commit).
                            let best_idx = q
                                .iter()
                                .position(|job| match job {
                                    WaveJob::Slot(s) => match &s.operation {
                                        SlotOperation::TreeProbe {
                                            parent_cell,
                                            program_prefix,
                                            ..
                                        } => {
                                            let ph = program_prefix_hash(program_prefix);
                                            lane_cell_cache.contains_key(&(
                                                s.sim_seed,
                                                *parent_cell,
                                                ph,
                                            ))
                                        }
                                        _ => false,
                                    },
                                    WaveJob::Aux(_) => false,
                                })
                                .or_else(|| {
                                    q.iter().position(|job| {
                                        let seed = match job {
                                            WaveJob::Slot(s) => s.sim_seed,
                                            WaveJob::Aux(a) => a.sim_seed,
                                        };
                                        lane_worlds.contains_key(&seed)
                                    })
                                });
                            match best_idx {
                                Some(idx) => q.remove(idx),
                                None => q.pop_front(),
                            }
                        };
                        let Some(job) = next else { break };

                        match job {
                            WaveJob::Slot(slot) => {
                                let res = execute_wave_slot(
                                    factory,
                                    slot,
                                    &stage,
                                    baselines_ref,
                                    boot_flushes_ref,
                                    novelty_ref,
                                    &archive_meta,
                                    &detector,
                                    &active_judging,
                                    config,
                                    horizon,
                                    probe_window,
                                    max_worlds_per_lane,
                                    lane_worlds,
                                    lane_cell_cache,
                                    lane_cell_order,
                                );
                                match res {
                                    Ok(out) => slot_results.lock().unwrap().push(out),
                                    Err(e) => {
                                        let mut slot_err = err_out.lock().unwrap();
                                        if slot_err.is_none() {
                                            *slot_err = Some(e);
                                        }
                                    }
                                }
                            }
                            WaveJob::Aux(aux) => {
                                let res = execute_shrink_aux(
                                    factory,
                                    aux,
                                    horizon,
                                    step_window,
                                    &detector,
                                    &active_judging,
                                    config,
                                    &services,
                                    max_worlds_per_lane,
                                    lane_worlds,
                                    lane_cell_cache,
                                    lane_cell_order,
                                );
                                match res {
                                    Ok(out) => aux_results.lock().unwrap().push(out),
                                    Err(e) => {
                                        let mut slot_err = err_out.lock().unwrap();
                                        if slot_err.is_none() {
                                            *slot_err = Some(e);
                                        }
                                    }
                                }
                            }
                        }
                    }
                });
            }
        });

        if let Some(err) = err_out.into_inner().unwrap() {
            return Err(err);
        }

        let mut outcomes = slot_results.into_inner().unwrap();
        let mut aux_outcomes = aux_results.into_inner().unwrap();
        outcomes.sort_by_key(|o| o.slot_id);
        aux_outcomes.sort_by_key(|a| (a.discovered_round, a.discovered_slot));

        // Update bucket shrink/verify/window metadata from canonical AuxOutcomes.
        for aux in &aux_outcomes {
            if let Some(b) = buckets.get_mut(&aux.bucket_signature) {
                if let Some(ref sf) = aux.shrunk_failure {
                    b.failure = sf.clone();
                }
                if aux.shrunk_inputs.is_some() {
                    b.shrunk_inputs = aux.shrunk_inputs;
                }
                if aux.cold_reproduced.is_some() {
                    b.cold_reproduced = aux.cold_reproduced;
                }
                if aux.trigger_window.is_some() {
                    b.trigger_window = aux.trigger_window.clone();
                }
            }
        }

        // Update emitter tallies & bucket accumulators in canonical slot_id order.
        for out in &outcomes {
            if out.primed_baseline.is_some() || out.previewed_epoch_key.is_some() {
                continue;
            }
            total_probes += 1;
            let es = emitters.entry(out.emitter).or_default();
            es.attempts += 1;
            if out.decided {
                es.decided += 1;
            }
            es.wall_ms += out.wall_ms;
            if let Some(ref f) = out.failure {
                es.failed_attempts += 1;
                let triage = triage_failure(f);
                let tag = format!("{}:s{}", out.emitter.as_str(), out.sim_seed);
                let is_hit = triage.class != FailureClass::ExpectedFailStopOnEio;
                if is_hit && es.first_hit_wave.is_none() {
                    es.first_hit_wave = Some(out.round);
                    es.first_hit_probe = Some(total_probes);
                }
                match buckets.get_mut(&triage.signature) {
                    Some(existing) => {
                        existing.count += 1;
                        existing.found_by.insert(tag);
                    }
                    None => {
                        if is_hit {
                            es.unique_buckets += 1;
                        }
                        buckets.insert(
                            triage.signature.clone(),
                            BucketAccum {
                                triage,
                                discovered_wave: out.round,
                                discovered_slot: out.slot_id,
                                representative_arm: out.emitter,
                                representative_seed: out.sim_seed,
                                failure: f.clone(),
                                count: 1,
                                found_by: BTreeSet::from([tag]),
                                shrunk_inputs: None,
                                cold_reproduced: None,
                                trigger_window: None,
                            },
                        );
                    }
                }
            }
        }

        let summary = planner.commit_wave(outcomes, aux_outcomes);
        for (&e, &cnt) in &summary.emitter_slots {
            let _ = cnt;
            emitters.entry(e).or_default();
        }
        for (&e, &cnt) in &summary.emitter_new_cells {
            emitters.entry(e).or_default().cells_contributed += cnt;
        }
        waves_log.push(summary);
    }

    // Drain any remaining Wave-R AuxJobs deterministically before writing report.
    if planner.has_pending_aux() {
        let trailing_aux = planner.take_pending_aux();
        let lane0 = &mut lane_states[0];
        for aux in trailing_aux {
            let out = execute_shrink_aux(
                factory,
                aux,
                horizon,
                step_window,
                &detector,
                &active_judging,
                config,
                &services,
                1,
                &mut lane0.worlds,
                &mut lane0.cell_cache,
                &mut lane0.cell_cache_order,
            )?;
            if let Some(b) = buckets.get_mut(&out.bucket_signature) {
                if let Some(sf) = out.shrunk_failure {
                    b.failure = sf;
                }
                if out.shrunk_inputs.is_some() {
                    b.shrunk_inputs = out.shrunk_inputs;
                }
                if out.cold_reproduced.is_some() {
                    b.cold_reproduced = out.cold_reproduced;
                }
                if out.trigger_window.is_some() {
                    b.trigger_window = out.trigger_window;
                }
            }
        }
    }

    // Finalize buckets in deterministic order: priority class, then earliest discovery.
    let mut bucket_list: Vec<BucketAccum> = buckets.into_values().collect();
    bucket_list.sort_by(|a, b| {
        a.triage
            .class
            .cmp(&b.triage.class)
            .then_with(|| a.discovered_wave.cmp(&b.discovered_wave))
            .then_with(|| a.discovered_slot.cmp(&b.discovered_slot))
            .then_with(|| a.triage.signature.cmp(&b.triage.signature))
    });

    let mut final_buckets = Vec::with_capacity(bucket_list.len());
    for (idx, acc) in bucket_list.into_iter().enumerate() {
        let bucket_id = idx + 1;
        let mut repro_path_str = None;
        if let Some(dir) = &config.out_dir {
            let repro = Reproducer::from_failure(
                acc.representative_seed,
                factory.torn_writes(),
                &active_judging,
                &services,
                &acc.failure,
            )?;
            let p = dir.join(format!("bucket-{bucket_id:02}.json"));
            repro.write_json(&p)?;
            repro_path_str = Some(p.display().to_string());
        }
        final_buckets.push(FailureBucket {
            bucket_id,
            class: acc.triage.class,
            signature: acc.triage.signature,
            oracle_tag: acc.triage.oracle_tag,
            alert_template: acc.triage.alert_template,
            count: acc.count,
            found_by: acc.found_by.into_iter().collect(),
            representative_arm: acc.representative_arm,
            representative_seed: acc.representative_seed,
            discovered_wave: acc.discovered_wave,
            shrunk_inputs: acc.shrunk_inputs,
            cold_reproduced: acc.cold_reproduced,
            reproducer_path: repro_path_str,
            trigger_window: acc.trigger_window,
            detail: acc.failure.detail,
        });
    }

    let report = HuntReport {
        effort: config.effort,
        waves_planned: config.resolved_max_waves(),
        waves_completed: planner.round,
        stopped_reason,
        prepare_wall_ms,
        total_wall_ms: total_start.elapsed().as_secs_f64() * 1e3,
        lanes,
        total_probes,
        noops_pruned: planner.kb.total_noops_pruned,
        pre_fork_snaps: planner.kb.total_pre_fork_snaps,
        residual_cells_discovered: planner.kb.archive.unique_cells_ever(),
        crash_modes_previewed: planner.kb.total_crash_modes_previewed,
        crash_boots_deduped: planner.kb.total_crash_boots_deduped,
        preflight: preflight_summary,
        emitters,
        waves: waves_log,
        buckets: final_buckets,
    };

    if let Some(dir) = &config.out_dir {
        let json = serde_json::to_string_pretty(&report)
            .map_err(|e| format!("serialize hunt report: {e}"))?;
        fs::write(dir.join("report.json"), json).map_err(|e| format!("write report.json: {e}"))?;
    }

    Ok(report)
}

#[allow(clippy::too_many_arguments, clippy::type_complexity)]
fn ensure_lane_seed<'a, F: HuntWorldFactory>(
    factory: &F,
    sim_seed: u64,
    horizon: Duration,
    step_window: Duration,
    detector: &Detector,
    judging: &Judging,
    coverage: &CoverageConfig,
    max_worlds_per_lane: usize,
    lane_worlds: &'a mut BTreeMap<
        u64,
        (
            F::WorldHandle,
            Vec<Branch<<F::Machine as seedbox_machine::machine::Machine>::Snapshot>>,
            Judging,
        ),
    >,
    lane_cell_cache: &mut BTreeMap<
        (u64, ResidualCellKey, u64),
        Branch<<F::Machine as seedbox_machine::machine::Machine>::Snapshot>,
    >,
    lane_cell_order: &mut std::collections::VecDeque<(u64, ResidualCellKey, u64)>,
) -> Result<
    (
        &'a mut F::WorldHandle,
        &'a Branch<<F::Machine as seedbox_machine::machine::Machine>::Snapshot>,
        &'a [Branch<<F::Machine as seedbox_machine::machine::Machine>::Snapshot>],
        &'a Judging,
        Option<(CleanSpineBaseline, crate::archive::CellRecord)>,
    ),
    String,
> {
    let mut primed_data = None;
    if !lane_worlds.contains_key(&sim_seed) {
        // Bound concurrent live sessions per lane so multi-seed waves never
        // exhaust host hypervisor VM limits (e.g. macOS HVF `HV_NO_RESOURCES`).
        let cap = max_worlds_per_lane.max(1);
        while lane_worlds.len() >= cap {
            let Some(&evict_seed) = lane_worlds.keys().next() else {
                break;
            };
            lane_worlds.remove(&evict_seed);
            lane_cell_cache.retain(|&(s, _, _), _| s != evict_seed);
            lane_cell_order.retain(|&(s, _, _)| s != evict_seed);
        }
        let mut w = factory.open_world(sim_seed)?;
        let run = w.boot()?;
        let primed: PrimedCleanSpine<_> = run_clean_spine(
            run,
            sim_seed,
            horizon,
            step_window,
            detector,
            judging.clone(),
            coverage,
        )
        .map_err(|e| format!("lane prime seed {sim_seed}: {e}"))?;
        primed_data = Some((primed.baseline, primed.root_cell));
        lane_worlds.insert(sim_seed, (w, primed.checkpoints, primed.judging));
    }
    let entry = lane_worlds.get_mut(&sim_seed).unwrap();
    let root = &entry.1[0];
    Ok((&mut entry.0, root, &entry.1, &entry.2, primed_data))
}

/// Transparent per-lane persistent cache of booted worlds, clean checkpoints,
/// and prefix-hashed intermediate branches surviving across wave barriers.
#[allow(clippy::type_complexity)]
struct LaneState<F: HuntWorldFactory> {
    worlds: BTreeMap<
        u64,
        (
            F::WorldHandle,
            Vec<Branch<<F::Machine as seedbox_machine::machine::Machine>::Snapshot>>,
            Judging,
        ),
    >,
    cell_cache: BTreeMap<
        (u64, ResidualCellKey, u64),
        Branch<<F::Machine as seedbox_machine::machine::Machine>::Snapshot>,
    >,
    cell_cache_order: std::collections::VecDeque<(u64, ResidualCellKey, u64)>,
}

impl<F: HuntWorldFactory> LaneState<F> {
    fn new() -> Self {
        Self {
            worlds: BTreeMap::new(),
            cell_cache: BTreeMap::new(),
            cell_cache_order: std::collections::VecDeque::new(),
        }
    }
}

/// Fast deterministic 64-bit hash of a `Program`'s delivered external inputs so
/// cross-wave `Branch` memoization never collides when an archive cell's prefix
/// is replaced by a shorter/better path.
fn program_prefix_hash(program: &seedbox_branch::Program) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    let mix = |h: &mut u64, bytes: &[u8]| {
        for &b in bytes {
            *h ^= u64::from(b);
            *h = h.wrapping_mul(0x100000001b3);
        }
    };
    for input in program.delivered() {
        if crate::is_judge_input(input) {
            continue;
        }
        mix(&mut h, &input.at.as_nanos().to_le_bytes());
        mix(&mut h, input.key.as_str().as_bytes());
        mix(&mut h, &[0xff]);
    }
    h
}

const LANE_CELL_CACHE_CAP: usize = 4;

fn step_window_for_horizon(horizon: Duration) -> Duration {
    if horizon >= Duration::from_millis(1_600) {
        Duration::from_millis(((horizon.as_millis() as u64) / 4).clamp(400, 5_000))
    } else {
        (horizon / 4).max(Duration::from_nanos(1))
    }
}

#[allow(clippy::too_many_arguments, clippy::type_complexity)]
fn execute_wave_slot<F: HuntWorldFactory>(
    factory: &F,
    slot: crate::wave::SlotSpec,
    stage: &crate::effort::WaveStage,
    baselines: &BTreeMap<u64, CleanSpineBaseline>,
    boot_flushes: &BTreeMap<(u64, seedbox_driver::driver::MachineId), u64>,
    novelty_ref: &CounterfactualNovelty,
    archive_meta: &BTreeMap<(u64, ResidualCellKey), (Timestamp, usize, usize, &BTreeSet<u64>)>,
    detector: &Detector,
    judging: &Judging,
    config: &HuntConfig,
    horizon: Duration,
    probe_window: Duration,
    max_worlds_per_lane: usize,
    lane_worlds: &mut BTreeMap<
        u64,
        (
            F::WorldHandle,
            Vec<Branch<<F::Machine as seedbox_machine::machine::Machine>::Snapshot>>,
            Judging,
        ),
    >,
    lane_cell_cache: &mut BTreeMap<
        (u64, ResidualCellKey, u64),
        Branch<<F::Machine as seedbox_machine::machine::Machine>::Snapshot>,
    >,
    lane_cell_order: &mut std::collections::VecDeque<(u64, ResidualCellKey, u64)>,
) -> Result<SlotOutcome, String> {
    let step_window = step_window_for_horizon(horizon);
    match slot.operation {
        SlotOperation::PrimeCleanSeed {
            sim_seed,
            horizon: h,
            step_window: sw,
        } => {
            let started = Instant::now();
            let (_, _, _, _, primed) = ensure_lane_seed(
                factory,
                sim_seed,
                h,
                sw,
                detector,
                judging,
                &config.coverage,
                max_worlds_per_lane,
                lane_worlds,
                lane_cell_cache,
                lane_cell_order,
            )?;
            Ok(SlotOutcome {
                round: slot.round,
                slot_id: slot.slot_id,
                sim_seed,
                emitter: slot.emitter,
                parent_cell: None,
                action_keys: Vec::new(),
                timing_coords: Vec::new(),
                fault_kinds: Vec::new(),
                span_actions: Vec::new(),
                decided: true,
                interaction: Default::default(),
                score: Default::default(),
                child_cell: None,
                failure: None,
                primed_baseline: primed,
                previewed_modes: Vec::new(),
                previewed_count: 0,
                previewed_epoch_key: None,
                calibrated_boot_flushes: None,
                wall_ms: started.elapsed().as_secs_f64() * 1e3,
            })
        }
        SlotOperation::TreeProbe {
            parent_cell,
            program_prefix,
            action_keys,
            timing_coords,
            spans,
            fault_kinds,
            span_actions,
            step_window: sw,
            run_recovery_screen,
            judge_at_end,
            ..
        } => {
            let (world, root_branch, checkpoints, lane_judging, _) = ensure_lane_seed(
                factory,
                slot.sim_seed,
                horizon,
                step_window,
                detector,
                judging,
                &config.coverage,
                max_worlds_per_lane,
                lane_worlds,
                lane_cell_cache,
                lane_cell_order,
            )?;
            let empty_lineage = BTreeSet::new();
            let (p_at, p_depth, p_spans, p_lineage) = archive_meta
                .get(&(slot.sim_seed, parent_cell))
                .copied()
                .unwrap_or((root_branch.at(), 0, 0, &empty_lineage));
            let prefix_hash = program_prefix_hash(&program_prefix);
            let cached = if p_depth > 0 {
                lane_cell_cache
                    .get(&(slot.sim_seed, parent_cell, prefix_hash))
                    .filter(|b| b.at() == p_at)
            } else {
                None
            };
            let (outcome, maybe_child_br) = execute_tree_slot(
                slot.round,
                slot.slot_id,
                slot.sim_seed,
                parent_cell,
                p_at,
                p_depth,
                p_spans,
                p_lineage,
                &program_prefix,
                cached,
                checkpoints,
                world,
                baselines.get(&slot.sim_seed),
                novelty_ref,
                lane_judging,
                &config.coverage,
                detector,
                action_keys,
                timing_coords,
                spans,
                fault_kinds,
                span_actions,
                sw,
                run_recovery_screen,
                judge_at_end,
                probe_window,
                probe_window,
            )
            .map_err(|e| format!("tree slot r{} s{}: {e}", slot.round, slot.slot_id))?;
            if let Some((ck, br)) = maybe_child_br {
                if ck != parent_cell {
                    if let Some(child_rec) = outcome.child_cell.as_ref() {
                        let cache_key = (
                            slot.sim_seed,
                            ck,
                            program_prefix_hash(&child_rec.program_prefix),
                        );
                        if !lane_cell_cache.contains_key(&cache_key) {
                            while lane_cell_cache.len() >= LANE_CELL_CACHE_CAP {
                                if let Some(old_k) = lane_cell_order.pop_front() {
                                    lane_cell_cache.remove(&old_k);
                                } else {
                                    break;
                                }
                            }
                            lane_cell_order.push_back(cache_key);
                            lane_cell_cache.insert(cache_key, br);
                        }
                    }
                }
            }
            Ok(outcome)
        }
        SlotOperation::CrashEpochProbe(task) => {
            let (world, _, checkpoints, lane_judging, _) = ensure_lane_seed(
                factory,
                slot.sim_seed,
                horizon,
                step_window,
                detector,
                judging,
                &config.coverage,
                max_worlds_per_lane,
                lane_worlds,
                lane_cell_cache,
                lane_cell_order,
            )?;
            let target_bf = match &task {
                crate::wave::CrashEpochTask::PreviewEpoch { target, .. } => {
                    boot_flushes.get(&(slot.sim_seed, *target)).copied()
                }
                crate::wave::CrashEpochTask::RunMode(w) => {
                    boot_flushes.get(&(slot.sim_seed, w.target)).copied()
                }
            };
            execute_crash_slot(
                slot.round,
                slot.slot_id,
                slot.sim_seed,
                task,
                checkpoints,
                world,
                lane_judging,
                probe_window,
                Duration::from_millis(40),
                stage.enable_double_crash,
                target_bf,
            )
            .map_err(|e| format!("crash slot r{} s{}: {e}", slot.round, slot.slot_id))
        }
        SlotOperation::PlainProbe {
            fault_at,
            target,
            kind,
            span,
            probe_window: pw,
        } => {
            let (world, _, checkpoints, lane_judging, _) = ensure_lane_seed(
                factory,
                slot.sim_seed,
                horizon,
                step_window,
                detector,
                judging,
                &config.coverage,
                max_worlds_per_lane,
                lane_worlds,
                lane_cell_cache,
                lane_cell_order,
            )?;
            execute_plain_slot(
                slot.round,
                slot.slot_id,
                slot.sim_seed,
                checkpoints,
                world,
                lane_judging,
                fault_at,
                target,
                kind,
                span,
                pw,
            )
            .map_err(|e| format!("plain slot r{} s{}: {e}", slot.round, slot.slot_id))
        }
    }
}

#[allow(clippy::too_many_arguments, clippy::type_complexity)]
fn execute_shrink_aux<F: HuntWorldFactory>(
    factory: &F,
    aux: ShrinkAuxJob,
    horizon: Duration,
    step_window: Duration,
    detector: &Detector,
    judging: &Judging,
    config: &HuntConfig,
    services: &[String],
    max_worlds_per_lane: usize,
    lane_worlds: &mut BTreeMap<
        u64,
        (
            F::WorldHandle,
            Vec<Branch<<F::Machine as seedbox_machine::machine::Machine>::Snapshot>>,
            Judging,
        ),
    >,
    lane_cell_cache: &mut BTreeMap<
        (u64, ResidualCellKey, u64),
        Branch<<F::Machine as seedbox_machine::machine::Machine>::Snapshot>,
    >,
    lane_cell_order: &mut std::collections::VecDeque<(u64, ResidualCellKey, u64)>,
) -> Result<AuxOutcome, String> {
    // Reuse this lane's already-primed world & ready anchor whenever available
    // (avoiding a redundant `open_world` + cold Linux boot for auto-shrink).
    let (world, root_branch, _, lane_judging, _) = ensure_lane_seed(
        factory,
        aux.sim_seed,
        horizon,
        step_window,
        detector,
        judging,
        &config.coverage,
        max_worlds_per_lane,
        lane_worlds,
        lane_cell_cache,
        lane_cell_order,
    )?;
    let mut shrunk_failure = None;
    let mut shrunk_inputs = None;
    let mut retained_keys = BTreeSet::new();

    if config.auto_shrink {
        let scfg = ShrinkConfig {
            observation: aux.failure.observed,
            judging: lane_judging.clone(),
            ..ShrinkConfig::default()
        };
        if let Ok(rep) = shrink(root_branch, &aux.failure, world, &scfg) {
            retained_keys = rep.retained_keys();
            shrunk_inputs = Some(rep.minimized_inputs);
            shrunk_failure = Some(rep.failure);
        }
    }

    let rep_failure = shrunk_failure.as_ref().unwrap_or(&aux.failure);
    let mut cold_reproduced = None;
    let mut trigger_window = None;

    if config.verify_cold || aux.characterize_window {
        if let Ok(repro) = Reproducer::from_failure(
            aux.sim_seed,
            factory.torn_writes(),
            judging,
            services,
            rep_failure,
        ) {
            if let Ok(decoded) = repro.round_trip() {
                if config.verify_cold {
                    if let Ok(res) = replay_in_world(
                        world,
                        &decoded,
                        services,
                        None,
                        crate::runner::Show::default(),
                    ) {
                        cold_reproduced = Some(res.reproduced && res.matched_kind);
                    }
                }
                if aux.characterize_window {
                    let offsets = vec![-50i64, -10, 10, 50];
                    if let Ok(pts) = sweep_in_world(
                        world,
                        &decoded,
                        services,
                        SweepParam::OffsetMs,
                        0,
                        &offsets,
                        Duration::ZERO,
                    ) {
                        let repro_cnt = pts.points.iter().filter(|p| p.failed && p.matched).count();
                        let class = if repro_cnt >= 3 {
                            "wide-structural"
                        } else if repro_cnt >= 1 {
                            "medium-window"
                        } else {
                            "point-race"
                        };
                        trigger_window = Some(TriggerWindowSummary {
                            offsets_ms: offsets,
                            reproduced_count: repro_cnt,
                            total_tested: pts.points.len(),
                            classification: class.to_owned(),
                        });
                    }
                }
            }
        }
    }

    Ok(AuxOutcome {
        bucket_signature: aux.bucket_signature,
        discovered_round: aux.discovered_round,
        discovered_slot: aux.discovered_slot,
        emitter: aux.emitter,
        sim_seed: aux.sim_seed,
        original_span_actions: aux.original_span_actions,
        shrunk_failure,
        shrunk_inputs,
        retained_keys,
        cold_reproduced,
        trigger_window,
    })
}

const CONTROL_MAX_RUN: Duration = Duration::from_secs(60);

pub struct ControlOutcome {
    pub readiness: Readiness,
    pub ready_at: Timestamp,
    pub finished_at: Timestamp,
    pub exit: Option<ExitReason>,
    pub failure: Option<Failure>,
    pub unmeasured: Option<String>,
    pub ready_footprint: WorldFootprint,
    pub footprint: WorldFootprint,
}

pub fn evaluate_control<M: World<Error: std::fmt::Display>>(
    run: &mut Run<M>,
    judging: &Judging,
    ready_timeout: Duration,
    max_run: Duration,
    mut advance_fn: impl FnMut(&mut Run<M>, Timestamp, Timestamp) -> Result<(), String>,
) -> Result<ControlOutcome, String> {
    let mut local_judging = judging.clone();
    local_judging.ready_timeout = ready_timeout;
    let (readiness, ready_mark) = local_judging
        .acquire_ready(run)
        .map_err(|e| format!("control ready: {e}"))?;
    local_judging.ready = ready_mark;
    let ready_at = run.now();
    let ready_footprint = run
        .barrier(|b| b.world_footprint())
        .map_err(|e| format!("control ready footprint: {e}"))?;
    let until = crate::add_duration(ready_at, max_run);
    advance_fn(run, ready_at, until)?;
    let obs = Observation {
        until: run.now(),
        judged: local_judging
            .judge_unfinished(run)
            .map_err(|e| format!("control judge: {e}"))?,
    };
    let (failure, coverage) = local_judging
        .detect_at(run, obs)
        .map_err(|e| format!("control detect: {e}"))?;
    let footprint = run
        .barrier(|b| b.world_footprint())
        .map_err(|e| format!("control footprint: {e}"))?;
    Ok(ControlOutcome {
        readiness,
        ready_at,
        finished_at: run.now(),
        exit: run.finished(),
        failure,
        unmeasured: coverage.gap(),
        ready_footprint,
        footprint,
    })
}

fn run_preflight(
    prepared: &PreparedProject,
    base_inputs: &ProjectInputs,
    config: &HuntConfig,
) -> Result<PreflightSummary, String> {
    let started = Instant::now();
    let primary_seed = config.seeds.primary_seed();
    let (mut session, _lane_dir) = prepared.open_session(primary_seed)?;
    let mut run = boot_run(&session)?;
    let mut quiet_branch = None;
    let clean = evaluate_control(
        &mut run,
        &Judging {
            baseline: None,
            ..config.judging.clone()
        },
        config.judging.ready_timeout,
        CONTROL_MAX_RUN,
        |run, ready_at, until| {
            if config.judging.oracles.needs_quiet_probe() {
                quiet_branch = advance_capturing_quiet_branch(run, ready_at, until, None)
                    .map_err(|e| format!("clean control advance: {e}"))?;
            } else {
                let _ = run
                    .advance(until)
                    .map_err(|e| format!("clean control advance: {e}"))?;
            }
            Ok(())
        },
    )?;
    drop(run);

    let ready_at = clean.ready_at;
    let finished_at = clean.finished_at;
    let exit = clean.exit;
    let active_ns = finished_at.as_nanos().saturating_sub(ready_at.as_nanos());
    let baseline = CleanBaseline::measure(
        &clean.ready_footprint,
        ready_at,
        &clean.footprint,
        finished_at,
    );
    let clean_passed =
        clean.failure.is_none() && matches!(exit, Some(ExitReason::ProgramExit { code: 0 }));

    if let Some(fail) = clean.failure {
        return Err(format!(
            "preflight clean control FAILED ({:?}): {}",
            fail.kind, fail.detail
        ));
    }
    if config.judging.oracles.needs_baseline() && clean.readiness != Readiness::Ready {
        return Err(format!(
            "preflight clean control never reported every service ready ({:?})",
            clean.readiness
        ));
    }
    if !clean_passed {
        return Err(format!(
            "preflight clean control did not reach a clean exit within {}s of simulated time after ready (ended as {exit:?})",
            CONTROL_MAX_RUN.as_secs()
        ));
    }

    let quiet_window = if let Some(branch) = quiet_branch {
        let mut restorer = SessionRestore(&mut session);
        let mut qrun = branch
            .restore(&mut restorer)
            .map_err(|e| format!("preflight quiet restore: {e}"))?;
        let (qreport, qfail) = probe_quiet_window(&mut qrun, &config.judging.oracles)?;
        drop(qrun);
        if let Some(f) = qfail {
            return Err(format!(
                "preflight quiet-window oracle FAILED ({:?}): {}",
                f.kind, f.detail
            ));
        }
        Some(qreport)
    } else {
        None
    };
    if let Some(gap) = quiet_measurement_gap(&config.judging.oracles, quiet_window.as_ref()) {
        return Err(format!("preflight quiet-window check incomplete: {gap}"));
    }

    let active_ms = (active_ns / 1_000_000).clamp(1500, 15_000);
    let auto_horizon_ms = ((active_ms * 85) / 100).clamp(1500, 12_000);
    let auto_probe_window_ms = active_ms.saturating_add(18_000).clamp(15_000, 45_000);

    let damaged_caught = if let Some(dmg_path) = &config.damaged_project {
        let mut dmg_inputs = base_inputs.clone();
        dmg_inputs.project = dmg_path.clone();
        let dmg_prep = PreparedProject::prepare(&dmg_inputs)?;
        let (dmg_session, _dmg_dir) = dmg_prep.open_session(primary_seed)?;
        let mut d_run = boot_run(&dmg_session)?;
        let damaged = evaluate_control(
            &mut d_run,
            &Judging {
                baseline: Some(baseline.clone()),
                ..config.judging.clone()
            },
            config.judging.ready_timeout,
            CONTROL_MAX_RUN,
            |run, _ready_at, until| {
                let _ = run
                    .advance(until)
                    .map_err(|e| format!("damaged control advance: {e}"))?;
                Ok(())
            },
        )?;
        drop(d_run);
        if damaged.failure.is_none() {
            return Err(match damaged.unmeasured {
                Some(gap) => format!(
                    "preflight damaged control DID NOT FAIL, and a check it needed could not be measured: {gap}"
                ),
                None => "preflight damaged control DID NOT FAIL — oracle may be blind".to_owned(),
            });
        }
        Some(true)
    } else {
        None
    };

    Ok(PreflightSummary {
        clean_passed,
        ready_at_ns: ready_at.as_nanos(),
        finished_at_ns: finished_at.as_nanos(),
        clean_wall_ms: started.elapsed().as_secs_f64() * 1e3,
        auto_horizon_ms,
        auto_probe_window_ms,
        damaged_caught,
        baseline,
        quiet_window,
    })
}

/// Run an automated wave-synchronized multi-lane campaign against a real
/// `seedbox.yaml` project.
pub fn run_hunt(base_inputs: &ProjectInputs, config: &HuntConfig) -> Result<HuntReport, String> {
    let campaign_start = Instant::now();
    if config.checkpoint_interval.is_zero() {
        return Err("checkpoint_interval must be positive".into());
    }
    validate_hunt_coverage(&config.arms, &config.coverage)?;
    if let Some(dir) = &config.out_dir {
        fs::create_dir_all(dir).map_err(|e| format!("create out dir: {e}"))?;
    }
    let prepared = PreparedProject::prepare(base_inputs)?;
    let prepare_wall_ms = prepared.prepare_wall.as_secs_f64() * 1e3;

    let (mut check_session, _dir) = prepared.open_session(config.seeds.primary_seed())?;
    config.coverage.enable(&mut check_session)?;
    drop(check_session);

    let preflight = if config.skip_preflight {
        None
    } else {
        Some(run_preflight(&prepared, base_inputs, config)?)
    };
    let judging = Judging {
        baseline: preflight.as_ref().map(|p| p.baseline.clone()),
        ..config.judging.clone()
    };
    let horizon = config.horizon.unwrap_or_else(|| {
        preflight
            .as_ref()
            .map(|p| Duration::from_millis(p.auto_horizon_ms))
            .unwrap_or_else(|| Duration::from_secs(5))
    });
    let probe_window = config.probe_window.unwrap_or_else(|| {
        preflight
            .as_ref()
            .map(|p| Duration::from_millis(p.auto_probe_window_ms))
            .unwrap_or_else(|| Duration::from_secs(25))
    });

    // Display-only wall estimate on stderr (never enters CampaignPlanner!).
    if let (Some(pf), Some(target_waves)) = (&preflight, config.resolved_max_waves()) {
        let est_ms = estimate_campaign_wall_ms(
            pf.clean_wall_ms,
            target_waves,
            config.wave_size,
            config.lanes.max(1),
        );
        eprintln!(
            "seedbox-search hunt: effort={} waves={} lanes={} est_wall={:.1}s (clean={:.1}s)",
            config.effort.map_or("custom", EffortLevel::as_str),
            target_waves,
            config.lanes.max(1),
            est_ms / 1e3,
            pf.clean_wall_ms / 1e3,
        );
    }

    let factory = PvWorldFactory {
        prepared: &prepared,
        coverage: &config.coverage,
        torn_writes: base_inputs.torn_writes,
    };
    let time_budget = config.time_budget;
    run_hunt_in_world(
        &factory,
        config,
        horizon,
        probe_window,
        &judging,
        preflight,
        prepare_wall_ms,
        |_completed_waves| time_budget.is_some_and(|tb| campaign_start.elapsed() >= tb),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_seeds_and_duration_handle_ranges_and_units() {
        assert_eq!(
            parse_seeds("auto", 7).unwrap(),
            SeedPoolSpec::Auto { base_seed: 7 }
        );
        assert_eq!(
            parse_seeds("1..=3,5", 1).unwrap(),
            SeedPoolSpec::Explicit(vec![1, 2, 3, 5])
        );
        assert_eq!(parse_duration("90s").unwrap(), Duration::from_secs(90));
        assert_eq!(parse_duration("10m").unwrap(), Duration::from_secs(600));
        assert_eq!(parse_duration("500ms").unwrap(), Duration::from_millis(500));
        assert!(parse_duration("0s").is_err());
        assert!(parse_duration("10x").is_err());
    }
}
