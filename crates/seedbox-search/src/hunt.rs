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
    causal_tree::{execute_tree_slot, run_clean_spine, run_preflight_and_prime, PrimedCleanSpine},
    coverage::CoverageConfig,
    crash_sweep::execute_crash_slot,
    effort::{
        estimate_campaign_wall_ms, CurriculumConfig, EffortLevel, FaultMenuSpec, SeedPoolSpec,
    },
    general_oracles::{
        probe_quiet_window, quiet_measurement_gap, CleanBaseline, QuietWindowReport,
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
    /// Known triage signatures to ignore/avoid (e.g. from `--ignore-signature`
    /// or `--known-buckets`). Ignored signatures are excluded from new buckets,
    /// shrinking, and first-hit stops while steering search away from their
    /// triggering regions.
    pub ignored_signatures: BTreeSet<String>,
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
            ignored_signatures: BTreeSet::new(),
            judging: Judging::default(),
        }
    }
}

/// Load known failure signatures from a prior `seedbox-search hunt`
/// `report.json` file (for `--known-buckets`).
pub fn load_known_bucket_signatures(path: &std::path::Path) -> Result<BTreeSet<String>, String> {
    #[derive(Deserialize)]
    struct KnownBucketsFile {
        buckets: Vec<KnownBucketEntry>,
    }
    #[derive(Deserialize)]
    struct KnownBucketEntry {
        signature: String,
    }

    let text = fs::read_to_string(path)
        .map_err(|e| format!("read known buckets `{}`: {e}", path.display()))?;
    let parsed: KnownBucketsFile = serde_json::from_str(&text)
        .map_err(|e| format!("parse known buckets `{}`: {e}", path.display()))?;
    Ok(parsed
        .buckets
        .into_iter()
        .map(|b| b.signature)
        .filter(|s| !s.is_empty())
        .collect())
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
    type Machine: World<Error: std::fmt::Display, Snapshot: Send + Sync>;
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
    /// Optionally export a retained branch once into a lock-free detached branch
    /// so parallel lanes can restore independent workers concurrently without
    /// re-running the full clean spine or contending on the source worker.
    fn detach_branch(
        &self,
        _branch: &Branch<<Self::Machine as seedbox_machine::machine::Machine>::Snapshot>,
    ) -> Result<
        Option<Branch<<Self::Machine as seedbox_machine::machine::Machine>::Snapshot>>,
        String,
    > {
        Ok(None)
    }
    /// Minimum priming wall time (ms) before detaching clean checkpoints for
    /// cross-lane sharing.
    fn detach_min_prime_wall_ms(&self) -> f64 {
        DETACH_MIN_PRIME_WALL_MS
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

    fn detach_branch(
        &self,
        branch: &Branch<seedbox_driver_execution::driver_world::branch::Snapshot>,
    ) -> Result<Option<Branch<seedbox_driver_execution::driver_world::branch::Snapshot>>, String>
    {
        let dir = self.prepared.detach_dir();
        branch
            .try_map_snapshots_parallel(|snap| snap.detach(dir))
            .map(Some)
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

/// Pre-primed primary-seed world and clean spine handed from fused preflight
/// directly into `run_hunt_in_world_inner` to eliminate a duplicate clean rollout.
struct PrePrimedPrimary<F: HuntWorldFactory> {
    world: F::WorldHandle,
    primed: PrimedCleanSpine<<F::Machine as seedbox_machine::machine::Machine>::Snapshot>,
    prime_wall_ms: f64,
}

/// Minimum clean-spine wall time before detaching clean checkpoints for
/// cross-lane sharing (avoids disk export overhead on fast sub-2s targets).
const DETACH_MIN_PRIME_WALL_MS: f64 = 2_000.0;

fn maybe_detach_checkpoints<F: HuntWorldFactory>(
    factory: &F,
    checkpoints: &[Branch<<F::Machine as seedbox_machine::machine::Machine>::Snapshot>],
    prime_wall_ms: f64,
    lanes: usize,
    profile: bool,
) -> Option<Vec<Branch<<F::Machine as seedbox_machine::machine::Machine>::Snapshot>>> {
    if lanes <= 1 || prime_wall_ms < factory.detach_min_prime_wall_ms() || checkpoints.is_empty() {
        return None;
    }
    // Select at most 4 strategic checkpoints to keep export fast (~3-5s) and
    // disk footprint small (~2-3 GiB on 8 GiB JVM clusters) while still
    // skipping cold boot/warmup and long clean prefixes on every lane:
    //   1. `ready_at` (idx 0 — tiny, needed for early faults & shrinking)
    //   2. post-warmup (~2.1s after ready — skips cold JVM/runtime startup)
    //   3. mid-horizon (~55%)
    //   4. late-horizon (~80%)
    let ready_ns = checkpoints[0].at().as_nanos();
    let last_ns = checkpoints.last().unwrap().at().as_nanos();
    let span_ns = last_ns.saturating_sub(ready_ns);
    let targets = [
        ready_ns,
        ready_ns.saturating_add(2_000_000_000).min(last_ns),
        ready_ns.saturating_add(span_ns * 55 / 100),
        ready_ns.saturating_add(span_ns * 80 / 100),
    ];
    let mut indices: Vec<usize> = Vec::new();
    for target in targets {
        let idx = checkpoints
            .iter()
            .rposition(|cp| cp.at().as_nanos() <= target)
            .unwrap_or(0);
        if !indices.contains(&idx) {
            indices.push(idx);
        }
    }
    indices.sort_unstable();

    let mut detached = Vec::with_capacity(indices.len());
    for idx in indices {
        let cp = &checkpoints[idx];
        match factory.detach_branch(cp) {
            Ok(Some(d)) => detached.push(d),
            Ok(None) => return None,
            Err(e) => {
                if profile {
                    eprintln!(
                        "[profile] detach_branch idx={idx} at={}ms failed: {e}",
                        cp.at().as_nanos() / 1_000_000
                    );
                }
            }
        }
    }
    if detached.is_empty() {
        None
    } else {
        Some(detached)
    }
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
    run_hunt_in_world_inner(
        factory,
        config,
        horizon,
        probe_window,
        judging,
        preflight_summary,
        prepare_wall_ms,
        None,
        stop_after_wave,
    )
}

#[allow(clippy::too_many_arguments)]
fn run_hunt_in_world_inner<F: HuntWorldFactory>(
    factory: &F,
    config: &HuntConfig,
    horizon: Duration,
    probe_window: Duration,
    judging: &Judging,
    preflight_summary: Option<PreflightSummary>,
    prepare_wall_ms: f64,
    pre_primed: Option<PrePrimedPrimary<F>>,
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
    )
    .with_ignored_signatures(config.ignored_signatures.iter().cloned());

    // Reuse preflight's already-primed primary world + checkpoints when
    // available; otherwise prime `primary_seed` once before Wave 0.
    let (primary_world, primed0, primary_prime_wall_ms) = match pre_primed {
        Some(pre) => (pre.world, pre.primed, pre.prime_wall_ms),
        None => {
            let prime_started = Instant::now();
            let mut w = factory.open_world(primary_seed)?;
            let run = w.boot()?;
            let primed = run_clean_spine(
                run,
                primary_seed,
                horizon,
                step_window,
                config.checkpoint_interval,
                &detector,
                judging.clone(),
                &config.coverage,
            )
            .map_err(|e| format!("clean spine seed {primary_seed}: {e}"))?;
            (w, primed, prime_started.elapsed().as_secs_f64() * 1e3)
        }
    };
    let services = factory.service_names(&primary_world);
    let active_judging = primed0.judging.clone();

    let mut buckets: BTreeMap<String, BucketAccum> = BTreeMap::new();
    let mut emitters: BTreeMap<EmitterKind, EmitterSummary> = BTreeMap::new();
    for &e in &config.arms {
        emitters.insert(e, EmitterSummary::default());
    }

    if let Some(bf) = primed0.baseline_failure {
        let triage = triage_failure(&bf);
        if !config.ignored_signatures.contains(&triage.signature) {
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
    }

    planner.seed_preflight(primed0.baseline, primed0.root_cell);

    let lanes = config.lanes.max(1);
    let profile = std::env::var_os("SEEDBOX_SEARCH_PROFILE").is_some();
    let mut shared_detached: BTreeMap<
        u64,
        Vec<Branch<<F::Machine as seedbox_machine::machine::Machine>::Snapshot>>,
    > = BTreeMap::new();
    let detach_t0 = Instant::now();
    if let Some(detached) = maybe_detach_checkpoints(
        factory,
        &primed0.checkpoints,
        primary_prime_wall_ms,
        lanes,
        profile,
    ) {
        if profile {
            eprintln!(
                "[profile] detached seed={primary_seed} cps={} wall={:.1}ms",
                detached.len(),
                detach_t0.elapsed().as_secs_f64() * 1e3
            );
        }
        shared_detached.insert(primary_seed, detached);
    }

    let mut lane_states: Vec<LaneState<F>> = (0..lanes).map(LaneState::new).collect();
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
        let wave_slots_n = jobs.len();
        let active_lanes = lanes.min(wave_slots_n.max(1));
        let max_worlds_per_lane = factory.max_cached_worlds_per_lane().max(1);

        let shared_detached_ref = &shared_detached;
        let queue = Mutex::new(std::collections::VecDeque::from(jobs));
        let slot_results: Mutex<Vec<SlotOutcome>> = Mutex::new(Vec::new());
        type DetachedList<F> = Vec<(
            u64,
            Vec<Branch<<<F as HuntWorldFactory>::Machine as seedbox_machine::machine::Machine>::Snapshot>>,
        )>;
        let new_detached: Mutex<DetachedList<F>> = Mutex::new(Vec::new());
        let aux_results: Mutex<Vec<AuxOutcome>> = Mutex::new(Vec::new());
        let err_out: Mutex<Option<String>> = Mutex::new(None);

        // Deterministic LPT (longest-processing-time-first) cost estimate to
        // pack heavy probes at the start of each wave and shrink barrier tail
        // idle time. Purely transparent to canonical `slot_id` commit order.
        let job_cost = |job: &WaveJob| -> u64 {
            match job {
                WaveJob::Aux(_) => 1_000_000,
                WaveJob::Slot(s) => match &s.operation {
                    SlotOperation::PrimeCleanSeed { .. } => 950_000,
                    SlotOperation::CrashEpochProbe(crate::wave::CrashEpochTask::RunMode(_)) => {
                        700_000
                    }
                    SlotOperation::TreeProbe {
                        parent_cell, spans, ..
                    } => {
                        let depth = archive_meta
                            .get(&(s.sim_seed, *parent_cell))
                            .map_or(0, |m| m.1);
                        let earliest_ms = spans
                            .iter()
                            .map(|sp| sp.start.at.as_nanos() / 1_000_000)
                            .min()
                            .unwrap_or(0)
                            .min(20_000);
                        500_000 + (depth as u64).min(4) * 25_000 + (20_000 - earliest_ms)
                    }
                    SlotOperation::PlainProbe { fault_at, .. } => {
                        let ms = (fault_at.as_nanos() / 1_000_000).min(20_000);
                        300_000 + (20_000 - ms)
                    }
                    SlotOperation::CrashEpochProbe(crate::wave::CrashEpochTask::PreviewEpoch {
                        ..
                    }) => 100_000,
                },
            }
        };

        let wave_t0 = Instant::now();
        let wave_round = plan.round;
        std::thread::scope(|scope| {
            for lane in lane_states.iter_mut().take(active_lanes) {
                scope.spawn(|| {
                    let lane_idx = lane.lane_id;
                    let LaneState {
                        lane_id: _,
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
                            // Affinity + LPT work-stealing: pick the heaviest
                            // job among (3) warm cached-branch TreeProbes,
                            // (2) jobs whose seed & desired checkpoint are
                            // already covered locally without a detached jump,
                            // (1) jobs whose sim_seed is loaded in this lane,
                            // else (0) heaviest remaining job. Purely
                            // transparent to wave outputs (canonicalized by
                            // slot_id at commit).
                            let best_idx = q
                                .iter()
                                .enumerate()
                                .max_by_key(|(_, job)| {
                                    let cache_hit = match job {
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
                                    };
                                    let (seed, desired_at) = match job {
                                        WaveJob::Slot(s) => {
                                            let at = match &s.operation {
                                                SlotOperation::TreeProbe {
                                                    parent_cell,
                                                    program_prefix,
                                                    spans,
                                                    ..
                                                } => match archive_meta
                                                    .get(&(s.sim_seed, *parent_cell))
                                                    .copied()
                                                {
                                                    Some((p_at, p_depth, _, _)) if p_depth > 0 => {
                                                        program_prefix
                                                            .delivered()
                                                            .iter()
                                                            .chain(program_prefix.pending().iter())
                                                            .filter(|i| !crate::is_judge_input(i))
                                                            .map(|i| i.at)
                                                            .min()
                                                            .unwrap_or(p_at)
                                                            .min(p_at)
                                                    }
                                                    _ => spans
                                                        .iter()
                                                        .map(|sp| sp.start.at)
                                                        .min()
                                                        .unwrap_or(Timestamp::from_nanos(0)),
                                                },
                                                SlotOperation::CrashEpochProbe(
                                                    crate::wave::CrashEpochTask::PreviewEpoch {
                                                        checkpoint_at_ns,
                                                        ..
                                                    },
                                                ) => Timestamp::from_nanos(*checkpoint_at_ns),
                                                SlotOperation::CrashEpochProbe(
                                                    crate::wave::CrashEpochTask::RunMode(w),
                                                ) => Timestamp::from_nanos(w.checkpoint_at_ns),
                                                SlotOperation::PlainProbe { fault_at, .. } => {
                                                    *fault_at
                                                }
                                                SlotOperation::PrimeCleanSeed { .. } => {
                                                    Timestamp::from_nanos(0)
                                                }
                                            };
                                            (s.sim_seed, at)
                                        }
                                        WaveJob::Aux(a) => (a.sim_seed, Timestamp::from_nanos(0)),
                                    };
                                    let anchor_warm = lane_worlds.get(&seed).is_some_and(
                                        |(_, local_cps, _)| {
                                            let shared = shared_detached_ref.get(&seed);
                                            !needs_detached_jump(local_cps, shared, desired_at)
                                        },
                                    );
                                    let seed_warm = lane_worlds.contains_key(&seed);
                                    let tier = if cache_hit {
                                        3u8
                                    } else if anchor_warm {
                                        2u8
                                    } else if seed_warm {
                                        1u8
                                    } else {
                                        0u8
                                    };
                                    (tier, job_cost(job))
                                })
                                .map(|(idx, _)| idx);
                            match best_idx {
                                Some(idx) => q.remove(idx),
                                None => q.pop_front(),
                            }
                        };
                        let Some(job) = next else { break };

                        match job {
                            WaveJob::Slot(slot) => {
                                let slot_t0 = Instant::now();
                                let slot_desc = match &slot.operation {
                                    SlotOperation::PrimeCleanSeed { sim_seed, .. } => {
                                        format!("prime(s{sim_seed})")
                                    }
                                    SlotOperation::TreeProbe {
                                        parent_cell,
                                        spans,
                                        ..
                                    } => {
                                        let depth = archive_meta
                                            .get(&(slot.sim_seed, *parent_cell))
                                            .map_or(0, |m| m.1);
                                        let t0_ms = spans
                                            .iter()
                                            .map(|s| s.start.at.as_nanos() / 1_000_000)
                                            .min()
                                            .unwrap_or(0);
                                        format!("tree(d{depth},@{t0_ms}ms)")
                                    }
                                    SlotOperation::CrashEpochProbe(
                                        crate::wave::CrashEpochTask::PreviewEpoch {
                                            checkpoint_at_ns,
                                            ..
                                        },
                                    ) => format!("cs-preview(@{}ms)", checkpoint_at_ns / 1_000_000),
                                    SlotOperation::CrashEpochProbe(
                                        crate::wave::CrashEpochTask::RunMode(w),
                                    ) => format!(
                                        "cs-run(@{}ms,{:?})",
                                        w.checkpoint_at_ns / 1_000_000,
                                        w.mode
                                    ),
                                    SlotOperation::PlainProbe { fault_at, .. } => {
                                        format!("plain(@{}ms)", fault_at.as_nanos() / 1_000_000)
                                    }
                                };
                                let slot_id_log = slot.slot_id;
                                let res = execute_wave_slot(
                                    factory,
                                    slot,
                                    &stage,
                                    baselines_ref,
                                    boot_flushes_ref,
                                    novelty_ref,
                                    &archive_meta,
                                    shared_detached_ref,
                                    &detector,
                                    &active_judging,
                                    config,
                                    horizon,
                                    probe_window,
                                    lanes,
                                    max_worlds_per_lane,
                                    lane_worlds,
                                    lane_cell_cache,
                                    lane_cell_order,
                                );
                                match res {
                                    Ok((out, maybe_detached)) => {
                                        if profile {
                                            let total_ms = slot_t0.elapsed().as_secs_f64() * 1e3;
                                            let anchor_ms = (total_ms - out.wall_ms).max(0.0);
                                            eprintln!(
                                                "[profile] w{wave_round} s{slot_id_log} lane={lane_idx} {slot_desc} anchor={anchor_ms:.0}ms exec={:.0}ms total={total_ms:.0}ms",
                                                out.wall_ms
                                            );
                                        }
                                        if let Some((seed, detached_cps)) = maybe_detached {
                                            new_detached.lock().unwrap().push((seed, detached_cps));
                                        }
                                        slot_results.lock().unwrap().push(out);
                                    }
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
                                    shared_detached_ref,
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

        if profile {
            eprintln!(
                "[profile] wave={wave_round} slots={wave_slots_n} wave_wall={:.1}ms",
                wave_t0.elapsed().as_secs_f64() * 1e3
            );
        }
        if let Some(err) = err_out.into_inner().unwrap() {
            return Err(err);
        }
        for (seed, detached_cps) in new_detached.into_inner().unwrap() {
            shared_detached.entry(seed).or_insert(detached_cps);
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
            let mut counted_failed_attempt = false;
            for f in &out.failures {
                let triage = triage_failure(f);
                if config.ignored_signatures.contains(&triage.signature) {
                    continue;
                }
                if !counted_failed_attempt {
                    es.failed_attempts += 1;
                    counted_failed_attempt = true;
                }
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
                &shared_detached,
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

/// Ensure `lane_worlds` holds a live worker & clean checkpoint at or shortly
/// before `desired_at` for `sim_seed`.
///
/// When `shared_detached` holds pre-exported clean checkpoints for `sim_seed`
/// (heavy targets where priming takes >= 2s), non-priming lanes bootstrap from
/// the closest detached checkpoint `<= desired_at` in ~1–2s instead of
/// re-running the entire clean spine from `t = 0` (~35–45s on Kafka), and then
/// reuse that local checkpoint via ~100ms in-place rewinds.
/// Whether a lane with `local_cps` should replace its worker by restoring from
/// `shared_cps` (detached export) for `desired_at`, instead of rewinding in
/// place and advancing locally.
fn should_jump_ns(local_ns: &[u64], shared_ns: &[u64], desired_ns: u64) -> bool {
    if shared_ns.is_empty() {
        return false;
    }
    let best_shared = shared_ns
        .iter()
        .rev()
        .copied()
        .find(|&at| at <= desired_ns)
        .unwrap_or(shared_ns[0]);
    let best_local = local_ns.iter().rev().copied().find(|&at| at <= desired_ns);
    let Some(local_cp) = best_local else {
        return true;
    };
    if best_shared <= local_cp {
        return false;
    }
    let ready_ns = shared_ns[0];
    let warmup_end_ns = ready_ns.saturating_add(2_000_000_000);
    let crosses_warmup = local_cp < warmup_end_ns && best_shared >= warmup_end_ns;
    let gap_ns = best_shared.saturating_sub(local_cp);
    crosses_warmup || gap_ns >= 4_500_000_000
}

fn needs_detached_jump<S>(
    local_cps: &[Branch<S>],
    shared_cps: Option<&Vec<Branch<S>>>,
    desired_at: Timestamp,
) -> bool {
    let Some(shared) = shared_cps.filter(|v| !v.is_empty()) else {
        return false;
    };
    let local_ns: Vec<u64> = local_cps.iter().map(|c| c.at().as_nanos()).collect();
    let shared_ns: Vec<u64> = shared.iter().map(|c| c.at().as_nanos()).collect();
    should_jump_ns(&local_ns, &shared_ns, desired_at.as_nanos())
}

fn insert_local_clean_cp<S>(local_cps: &mut Vec<Branch<S>>, cp: Branch<S>) {
    if local_cps.len() >= 8 {
        return;
    }
    let at = cp.at();
    if local_cps.iter().any(|existing| existing.at() == at) {
        return;
    }
    let pos = local_cps.partition_point(|existing| existing.at() < at);
    local_cps.insert(pos, cp);
}

#[allow(clippy::too_many_arguments, clippy::type_complexity)]
fn ensure_lane_anchor<'a, F: HuntWorldFactory>(
    factory: &F,
    sim_seed: u64,
    desired_at: Timestamp,
    horizon: Duration,
    step_window: Duration,
    checkpoint_interval: Duration,
    shared_detached: &BTreeMap<
        u64,
        Vec<Branch<<F::Machine as seedbox_machine::machine::Machine>::Snapshot>>,
    >,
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
    if let Some(shared_cps) = shared_detached.get(&sim_seed).filter(|v| !v.is_empty()) {
        let best_shared = shared_cps
            .iter()
            .rev()
            .find(|cp| cp.at() <= desired_at)
            .unwrap_or(&shared_cps[0]);
        let need_jump = match lane_worlds.get(&sim_seed) {
            None => true,
            Some((_, local_cps, _)) => needs_detached_jump(local_cps, Some(shared_cps), desired_at),
        };
        if need_jump {
            // Drop this lane's old checkpoints & cell-cache branches for the
            // replaced worker FIRST so parked PV workers exit before spawning
            // the new worker (keeps live HVF VMs bounded by lanes * machines).
            if let Some((_, local_cps, _)) = lane_worlds.get_mut(&sim_seed) {
                local_cps.clear();
            }
            lane_cell_cache.retain(|&(s, _, _), _| s != sim_seed);
            lane_cell_order.retain(|&(s, _, _)| s != sim_seed);
            if !lane_worlds.contains_key(&sim_seed) {
                let cap = max_worlds_per_lane.max(1);
                while lane_worlds.len() >= cap {
                    let Some(&evict_seed) = lane_worlds.keys().next() else {
                        break;
                    };
                    lane_worlds.remove(&evict_seed);
                    lane_cell_cache.retain(|&(s, _, _), _| s != evict_seed);
                    lane_cell_order.retain(|&(s, _, _)| s != evict_seed);
                }
                let w = factory.open_world(sim_seed)?;
                lane_worlds.insert(sim_seed, (w, Vec::new(), judging.clone()));
            }
            let entry = lane_worlds.get_mut(&sim_seed).unwrap();
            let mut run = best_shared
                .restore(&mut entry.0)
                .map_err(|e| format!("detached restore seed {sim_seed}: {e}"))?;
            let local_cp = run
                .save()
                .map_err(|e| format!("detached local save seed {sim_seed}: {e}"))?;
            drop(run);
            entry.1.push(local_cp);
            entry.2 = judging.clone();
        }
        let entry = lane_worlds.get_mut(&sim_seed).unwrap();
        let root = &entry.1[0];
        return Ok((&mut entry.0, root, &entry.1, &entry.2, None));
    }

    ensure_lane_seed(
        factory,
        sim_seed,
        horizon,
        step_window,
        checkpoint_interval,
        detector,
        judging,
        coverage,
        max_worlds_per_lane,
        lane_worlds,
        lane_cell_cache,
        lane_cell_order,
    )
}

#[allow(clippy::too_many_arguments, clippy::type_complexity)]
fn ensure_lane_seed<'a, F: HuntWorldFactory>(
    factory: &F,
    sim_seed: u64,
    horizon: Duration,
    step_window: Duration,
    checkpoint_interval: Duration,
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
            checkpoint_interval,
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
    lane_id: usize,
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
    fn new(lane_id: usize) -> Self {
        Self {
            lane_id,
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

const LANE_CELL_CACHE_CAP: usize = 12;

fn cache_insert_lru<S>(
    cache: &mut BTreeMap<(u64, ResidualCellKey, u64), Branch<S>>,
    order: &mut std::collections::VecDeque<(u64, ResidualCellKey, u64)>,
    key: (u64, ResidualCellKey, u64),
    branch: Branch<S>,
) {
    if cache.contains_key(&key) {
        order.retain(|k| *k != key);
    } else {
        while cache.len() >= LANE_CELL_CACHE_CAP {
            if let Some(old_k) = order.pop_front() {
                cache.remove(&old_k);
            } else {
                break;
            }
        }
    }
    order.push_back(key);
    cache.insert(key, branch);
}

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
    shared_detached: &BTreeMap<
        u64,
        Vec<Branch<<F::Machine as seedbox_machine::machine::Machine>::Snapshot>>,
    >,
    detector: &Detector,
    judging: &Judging,
    config: &HuntConfig,
    horizon: Duration,
    probe_window: Duration,
    lanes: usize,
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
) -> Result<
    (
        SlotOutcome,
        Option<(
            u64,
            Vec<Branch<<F::Machine as seedbox_machine::machine::Machine>::Snapshot>>,
        )>,
    ),
    String,
> {
    let step_window = step_window_for_horizon(horizon);
    match slot.operation {
        SlotOperation::PrimeCleanSeed {
            sim_seed,
            horizon: h,
            step_window: sw,
        } => {
            let started = Instant::now();
            let (_, _, checkpoints, _, primed) = ensure_lane_seed(
                factory,
                sim_seed,
                h,
                sw,
                config.checkpoint_interval,
                detector,
                judging,
                &config.coverage,
                max_worlds_per_lane,
                lane_worlds,
                lane_cell_cache,
                lane_cell_order,
            )?;
            let wall_ms = started.elapsed().as_secs_f64() * 1e3;
            let detached = if !shared_detached.contains_key(&sim_seed) {
                maybe_detach_checkpoints(factory, checkpoints, wall_ms, lanes, false)
                    .map(|cps| (sim_seed, cps))
            } else {
                None
            };
            Ok((
                SlotOutcome {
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
                    failures: Vec::new(),
                    primed_baseline: primed,
                    previewed_modes: Vec::new(),
                    previewed_count: 0,
                    previewed_epoch_key: None,
                    calibrated_boot_flushes: None,
                    wall_ms,
                },
                detached,
            ))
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
            let empty_lineage = BTreeSet::new();
            let meta = archive_meta.get(&(slot.sim_seed, parent_cell)).copied();
            let prefix_hash = program_prefix_hash(&program_prefix);
            let parent_cache_key = (slot.sim_seed, parent_cell, prefix_hash);
            // Check local cell cache BEFORE calling `ensure_lane_anchor` so a
            // warm Depth >= 1 hit rewinds in-place (~100ms) without replacing
            // this lane's worker.
            let cached_owned = if let Some((p_at, p_depth, _, _)) = meta {
                if p_depth > 0 && lane_worlds.contains_key(&slot.sim_seed) {
                    if lane_cell_cache
                        .get(&parent_cache_key)
                        .is_some_and(|b| b.at() == p_at)
                    {
                        lane_cell_order.retain(|k| *k != parent_cache_key);
                        lane_cell_cache.remove(&parent_cache_key)
                    } else {
                        None
                    }
                } else {
                    None
                }
            } else {
                None
            };

            let (world, root_at, checkpoints, lane_judging) = if cached_owned.is_some() {
                let entry = lane_worlds.get_mut(&slot.sim_seed).unwrap();
                let root_at = entry.1[0].at();
                (&mut entry.0, root_at, entry.1.as_slice(), &entry.2)
            } else {
                let desired_at = match meta {
                    Some((p_at, p_depth, _, _)) if p_depth > 0 => program_prefix
                        .delivered()
                        .iter()
                        .chain(program_prefix.pending().iter())
                        .filter(|i| !crate::is_judge_input(i))
                        .map(|i| i.at)
                        .min()
                        .unwrap_or(p_at)
                        .min(p_at),
                    _ => spans
                        .iter()
                        .map(|s| s.start.at)
                        .min()
                        .unwrap_or(Timestamp::from_nanos(0)),
                };
                let (w, root_br, cps, lj, _) = ensure_lane_anchor(
                    factory,
                    slot.sim_seed,
                    desired_at,
                    horizon,
                    step_window,
                    config.checkpoint_interval,
                    shared_detached,
                    detector,
                    judging,
                    &config.coverage,
                    max_worlds_per_lane,
                    lane_worlds,
                    lane_cell_cache,
                    lane_cell_order,
                )?;
                (w, root_br.at(), cps, lj)
            };

            let (p_at, p_depth, p_spans, p_lineage) =
                meta.unwrap_or((root_at, 0, 0, &empty_lineage));
            let mut evict_one = || {
                while let Some(old_k) = lane_cell_order.pop_front() {
                    if lane_cell_cache.remove(&old_k).is_some() {
                        return true;
                    }
                }
                false
            };
            let (outcome, saved_branches) = execute_tree_slot(
                slot.round,
                slot.slot_id,
                slot.sim_seed,
                parent_cell,
                p_at,
                p_depth,
                p_spans,
                p_lineage,
                &program_prefix,
                cached_owned.as_ref(),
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
                &config.ignored_signatures,
                &mut evict_one,
            )
            .map_err(|e| format!("tree slot r{} s{}: {e}", slot.round, slot.slot_id))?;

            if let Some(clean_cp) = saved_branches.clean_advance_cp {
                if let Some((_, local_cps, _)) = lane_worlds.get_mut(&slot.sim_seed) {
                    insert_local_clean_cp(local_cps, clean_cp);
                }
            }
            if let Some(pbr) = cached_owned.or(saved_branches.replayed_parent) {
                if p_depth > 0 {
                    cache_insert_lru(lane_cell_cache, lane_cell_order, parent_cache_key, pbr);
                }
            }
            if let Some((ck, br)) = saved_branches.child {
                if ck != parent_cell {
                    if let Some(child_rec) = outcome.child_cell.as_ref() {
                        let cache_key = (
                            slot.sim_seed,
                            ck,
                            program_prefix_hash(&child_rec.program_prefix),
                        );
                        cache_insert_lru(lane_cell_cache, lane_cell_order, cache_key, br);
                    }
                }
            }
            Ok((outcome, None))
        }
        SlotOperation::CrashEpochProbe(task) => {
            let desired_at = match &task {
                crate::wave::CrashEpochTask::PreviewEpoch {
                    checkpoint_at_ns, ..
                } => Timestamp::from_nanos(*checkpoint_at_ns),
                crate::wave::CrashEpochTask::RunMode(w) => {
                    Timestamp::from_nanos(w.checkpoint_at_ns)
                }
            };
            let (world, _, checkpoints, lane_judging, _) = ensure_lane_anchor(
                factory,
                slot.sim_seed,
                desired_at,
                horizon,
                step_window,
                config.checkpoint_interval,
                shared_detached,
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
            let out = execute_crash_slot(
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
            .map_err(|e| format!("crash slot r{} s{}: {e}", slot.round, slot.slot_id))?;
            Ok((out, None))
        }
        SlotOperation::PlainProbe {
            fault_at,
            target,
            kind,
            span,
            probe_window: pw,
        } => {
            let (world, _, checkpoints, lane_judging, _) = ensure_lane_anchor(
                factory,
                slot.sim_seed,
                fault_at,
                horizon,
                step_window,
                config.checkpoint_interval,
                shared_detached,
                detector,
                judging,
                &config.coverage,
                max_worlds_per_lane,
                lane_worlds,
                lane_cell_cache,
                lane_cell_order,
            )?;
            let (out, clean_cp) = execute_plain_slot(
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
            .map_err(|e| format!("plain slot r{} s{}: {e}", slot.round, slot.slot_id))?;
            if let Some(cp) = clean_cp {
                if let Some((_, local_cps, _)) = lane_worlds.get_mut(&slot.sim_seed) {
                    insert_local_clean_cp(local_cps, cp);
                }
            }
            Ok((out, None))
        }
    }
}

#[allow(clippy::too_many_arguments, clippy::type_complexity)]
fn execute_shrink_aux<F: HuntWorldFactory>(
    factory: &F,
    aux: ShrinkAuxJob,
    horizon: Duration,
    step_window: Duration,
    shared_detached: &BTreeMap<
        u64,
        Vec<Branch<<F::Machine as seedbox_machine::machine::Machine>::Snapshot>>,
    >,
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
    let (world, root_branch, _, lane_judging, _) = ensure_lane_anchor(
        factory,
        aux.sim_seed,
        Timestamp::from_nanos(0),
        horizon,
        step_window,
        config.checkpoint_interval,
        shared_detached,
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

fn run_preflight_fused<'a>(
    prepared: &'a PreparedProject,
    base_inputs: &ProjectInputs,
    config: &HuntConfig,
) -> Result<(PreflightSummary, PrePrimedPrimary<PvWorldFactory<'a>>), String> {
    let started = Instant::now();
    let primary_seed = config.seeds.primary_seed();
    let (mut session, lane_dir) = prepared.open_session(primary_seed)?;
    config.coverage.enable(&mut session)?;
    let mut detector = Detector::default();
    if let Some(kws) = &config.keywords {
        detector.keywords = kws.clone();
    }
    let run = boot_run(&session)?;
    let fused = run_preflight_and_prime(
        run,
        primary_seed,
        config.horizon,
        config.checkpoint_interval,
        CONTROL_MAX_RUN,
        config.judging.oracles.needs_quiet_probe(),
        &detector,
        config.judging.clone(),
        &config.coverage,
    )
    .map_err(|e| format!("preflight clean spine: {e}"))?;

    let ready_at = fused.ready_at;
    let finished_at = fused.finished_at;
    let exit = fused.exit;
    let baseline = fused.clean_baseline;
    let clean_passed =
        fused.failure.is_none() && matches!(exit, Some(ExitReason::ProgramExit { code: 0 }));

    if let Some(fail) = fused.failure {
        return Err(format!(
            "preflight clean control FAILED ({:?}): {}",
            fail.kind, fail.detail
        ));
    }
    if config.judging.oracles.needs_baseline() && fused.readiness != Readiness::Ready {
        return Err(format!(
            "preflight clean control never reported every service ready ({:?})",
            fused.readiness
        ));
    }
    if !clean_passed {
        return Err(format!(
            "preflight clean control did not reach a clean exit within {}s of simulated time after ready (ended as {exit:?})",
            CONTROL_MAX_RUN.as_secs()
        ));
    }

    let quiet_window = if config.judging.oracles.needs_quiet_probe() {
        let qbranch = fused.quiet_branch.as_ref().or_else(|| {
            fused
                .primed
                .checkpoints
                .last()
                .filter(|cp| cp.at() < finished_at)
        });
        if let Some(branch) = qbranch {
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
        }
    } else {
        None
    };
    drop(fused.quiet_branch);
    if let Some(gap) = quiet_measurement_gap(&config.judging.oracles, quiet_window.as_ref()) {
        return Err(format!("preflight quiet-window check incomplete: {gap}"));
    }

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

    let clean_wall_ms = started.elapsed().as_secs_f64() * 1e3;
    let summary = PreflightSummary {
        clean_passed,
        ready_at_ns: ready_at.as_nanos(),
        finished_at_ns: finished_at.as_nanos(),
        clean_wall_ms,
        auto_horizon_ms: fused.auto_horizon_ms,
        auto_probe_window_ms: fused.auto_probe_window_ms,
        damaged_caught,
        baseline,
        quiet_window,
    };
    let pre_primed = PrePrimedPrimary {
        world: HuntSessionWorld {
            session,
            _dir: lane_dir,
        },
        primed: fused.primed,
        prime_wall_ms: clean_wall_ms,
    };
    Ok((summary, pre_primed))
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

    let (preflight, pre_primed) = if config.skip_preflight {
        let (mut check_session, _dir) = prepared.open_session(config.seeds.primary_seed())?;
        config.coverage.enable(&mut check_session)?;
        drop(check_session);
        (None, None)
    } else {
        let (pf, pre) = run_preflight_fused(&prepared, base_inputs, config)?;
        (Some(pf), Some(pre))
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
    run_hunt_in_world_inner(
        &factory,
        config,
        horizon,
        probe_window,
        &judging,
        preflight,
        prepare_wall_ms,
        pre_primed,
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

    #[test]
    fn detached_jump_decision_skips_warmup_and_avoids_churn_for_small_gaps() {
        let ready = 100_000_000u64;
        let shared = [
            ready,
            ready + 2_000_000_000,
            ready + 5_000_000_000,
            ready + 8_000_000_000,
        ];
        // Empty local checkpoints -> must jump.
        assert!(should_jump_ns(&[], &shared, ready + 2_500_000_000));
        // Local at ready (0.1s), target after warmup (2.5s) -> jump over warmup.
        assert!(should_jump_ns(&[ready], &shared, ready + 2_500_000_000));
        // Local at 2.1s, target at 5.2s (gap 3.0s < 4.5s) -> keep local worker & cache.
        assert!(!should_jump_ns(
            &[ready + 2_000_000_000],
            &shared,
            ready + 5_200_000_000
        ));
        // Local at 2.1s, target at 8.2s (gap 6.0s >= 4.5s) -> jump beats forward advance.
        assert!(should_jump_ns(
            &[ready + 2_000_000_000],
            &shared,
            ready + 8_200_000_000
        ));
        // Target earlier than earliest local checkpoint -> must jump back.
        assert!(should_jump_ns(
            &[ready + 2_000_000_000],
            &shared,
            ready + 500_000_000
        ));
    }
}
