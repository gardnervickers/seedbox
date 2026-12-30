use clap::{Args, Parser, Subcommand};
use seedbox_oracle::{elle, linearizability};
use seedbox_search::{
    atlas::AtlasConfig,
    bisect::Window,
    chain::ChainConfig,
    coverage::{CoverageConfig, CoverageTracker, Guidance},
    crash_sweep::{mode_label, CrashSweepConfig},
    explore::ExploreConfig,
    faults::FaultKind,
    general_oracles::{
        GeneralOracleConfig, DEFAULT_IDLE_THRESHOLD, DEFAULT_QUIET_DRAIN_GRACE_MS,
        DEFAULT_QUIET_MAX_PACKETS_PER_SEC, DEFAULT_QUIET_WINDOW_MS, DEFAULT_STORM_MULTIPLIER,
    },
    hunt::{
        format_hunt_summary, parse_seeds, run_hunt, validate_hunt_coverage, HuntArm, HuntConfig,
    },
    repro::{Judging, SweepParam},
    runner::{
        bench_rewind, bisect_project_reproducer, check_project_oracles, crash_sweep_project,
        replay_project_reproducer, run_project_atlas, run_project_chain, run_project_explore,
        run_project_plain, run_project_scout, shrink_project_reproducer, sweep_project_reproducer,
        verify_fix_reproducer, ColdReplayResult, FixVerdict, ProjectInputs, Show, SweepPoint,
    },
    scout::{ScoutConfig, ScoutReport},
    shrink::ShrinkReport,
    signals::Detector,
    triage_failure, Failure,
};
use std::{
    io::Write,
    path::{Path, PathBuf},
    process::ExitCode,
    time::Duration,
};

/// Write one result line to stdout, reporting a write error rather than
/// panicking on it.
///
/// `println!` panics when stdout is gone, which a long anomaly or sweep listing
/// piped to a consumer that exits early will do. This CLI returns contextual
/// errors instead.
macro_rules! out {
    ($($arg:tt)*) => {
        writeln!(std::io::stdout().lock(), $($arg)*).map_err(|e| format!("write stdout: {e}"))?
    };
}

#[derive(Parser)]
#[command(
    name = "seedbox-search",
    about = "Plain, Scout-and-Rewind, Reallocation, Depth-2 Chain, Multiverse Explore, Replay, Shrink, Sweep, and Parallel Hunt over Seedbox PV worlds"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Args)]
struct CommonArgs {
    /// Project directory or seedbox.yaml file.
    project: PathBuf,
    /// Path to the signed seedbox binary (PV worker).
    #[arg(long)]
    engine: PathBuf,
    /// Path to driver-runtime.tar.gz.
    #[arg(long)]
    runtime: PathBuf,
    /// Content store cache directory [default: user cache directory].
    #[arg(long, env = "SEEDBOX_SEARCH_CACHE")]
    cache: Option<PathBuf>,
    /// Simulation seed.
    #[arg(long, default_value_t = 1)]
    seed: u64,
    /// Snapshot store memory limit per worker in MiB.
    #[arg(long, default_value_t = 512)]
    snapshot_limit_mib: u64,
    /// Verify full RAM on every snapshot and rewind.
    #[arg(long)]
    verify_snapshots: bool,
    /// Enable torn-write crash disk loss on service volumes.
    #[arg(long)]
    torn_writes: bool,
}

impl CommonArgs {
    fn inputs(&self) -> Result<ProjectInputs, String> {
        Ok(ProjectInputs {
            project: self.project.clone(),
            engine: self.engine.clone(),
            runtime_archive: self.runtime.clone(),
            cache_dir: cache_directory(
                self.cache.clone(),
                std::env::var_os("XDG_CACHE_HOME").map(PathBuf::from),
                std::env::var_os("HOME").map(PathBuf::from),
            )?,
            seed: self.seed,
            snapshot_limit_bytes: self.snapshot_limit_mib.saturating_mul(1 << 20),
            verify_snapshots: self.verify_snapshots,
            torn_writes: self.torn_writes,
        })
    }
}

/// Where exported OCI layers are cached between runs.
///
/// A fixed path under `/tmp` is shared by every user and every concurrent
/// campaign on the host, so the location is the flag, then
/// `SEEDBOX_SEARCH_CACHE`, then the user's own cache directory. Taking the
/// lookups as arguments keeps the choice testable and keeps the environment
/// selecting only paths, never anything that changes a result.
fn cache_directory(
    explicit: Option<PathBuf>,
    xdg_cache_home: Option<PathBuf>,
    home: Option<PathBuf>,
) -> Result<PathBuf, String> {
    // An empty or relative XDG/HOME value names a directory in whatever the
    // working directory happens to be, which is not a cache location; only an
    // explicit --cache is taken as given.
    let absolute = |p: PathBuf| p.is_absolute().then_some(p);
    explicit
        .or_else(|| {
            xdg_cache_home
                .and_then(absolute)
                .map(|p| p.join("seedbox-search"))
        })
        .or_else(|| {
            home.and_then(absolute)
                .map(|p| p.join(".cache/seedbox-search"))
        })
        .ok_or_else(|| {
            "no cache location: pass --cache, or set SEEDBOX_SEARCH_CACHE, XDG_CACHE_HOME or HOME to an absolute path"
                .to_owned()
        })
}

#[derive(Args, Clone, Debug)]
struct OracleArgs {
    /// Enable all three general-purpose runtime oracles (service health, idle/busy-spin, network storms).
    #[arg(long)]
    check_all_oracles: bool,
    /// Fail if any non-oracle service exits non-zero unexpectedly or logs a fatal panic/assert.
    #[arg(long)]
    check_service_health: bool,
    /// Fail if a live service stays busy through a quiet window, or far longer than the clean control.
    #[arg(long)]
    check_idle: bool,
    /// Fraction of a quiet window a service may stay busy before it fails, in (0, 1] [default: 0.50].
    #[arg(long)]
    idle_threshold: Option<f64>,
    /// Drain grace period (ms) after pausing the oracle before measuring busy time / quiet packets [default: 500].
    #[arg(long)]
    quiet_drain_ms: Option<u64>,
    /// Quiet window duration (ms) for idle/storm checks; must be positive [default: 500].
    #[arg(long)]
    quiet_window_ms: Option<u64>,
    /// Fail if a run exhibits excessive packet amplification or a quiet-window packet storm.
    #[arg(long)]
    check_storms: bool,
    /// Packet amplification multiplier over the clean control, greater than 0 [default: 5.0].
    #[arg(long)]
    storm_multiplier: Option<f64>,
    /// Maximum allowed packet rate per service during a quiet window (pkt/s) [default: 200].
    #[arg(long)]
    quiet_max_pps: Option<f64>,
}

/// Whether the invocation these oracle flags were given to measures the clean
/// control run the busy and storm comparisons need.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ControlRun {
    /// It measures one.
    Measured,
    /// It would, but preflight was skipped.
    Skipped,
    /// This subcommand never measures one.
    Never,
}

/// What the invocation these oracle flags were given to can actually do with
/// them. Accepting a flag and then checking nothing is the bug this prevents.
struct OracleSupport {
    /// Subcommand name, for the error messages.
    command: &'static str,
    control: ControlRun,
    /// Whether the run-wide comparisons against the clean control apply, as
    /// opposed to only the quiet-window ceilings.
    run_wide: bool,
    /// Enable every oracle when none was asked for.
    default_all: bool,
}

impl OracleArgs {
    /// Resolve these flags against what `support` can honour, after defaults,
    /// and refuse anything that cannot take effect or is out of its domain.
    ///
    /// This runs before any preparation: a campaign that cannot run the check
    /// it was asked for should say so, not export OCI layers first.
    fn resolve(&self, support: OracleSupport) -> Result<GeneralOracleConfig, String> {
        let command = support.command;
        let mut cfg = if self.check_all_oracles {
            GeneralOracleConfig::all()
        } else {
            GeneralOracleConfig::default()
        };
        if self.check_service_health {
            cfg.check_service_health = true;
        }
        if self.check_idle || self.idle_threshold.is_some() {
            cfg.idle_threshold = Some(self.idle_threshold.unwrap_or(DEFAULT_IDLE_THRESHOLD));
        }
        if self.check_storms || self.storm_multiplier.is_some() {
            cfg.storm_multiplier = Some(self.storm_multiplier.unwrap_or(DEFAULT_STORM_MULTIPLIER));
        }
        if support.default_all && !cfg.any_enabled() {
            cfg = GeneralOracleConfig::all();
        }
        // Explicit tuning always wins over the defaults the set above brought
        // with it, whichever way the set was chosen.
        if let Some(threshold) = self.idle_threshold {
            cfg.idle_threshold = Some(threshold);
        }
        if let Some(mult) = self.storm_multiplier {
            cfg.storm_multiplier = Some(mult);
        }
        cfg.quiet_drain_grace =
            Duration::from_millis(self.quiet_drain_ms.unwrap_or(DEFAULT_QUIET_DRAIN_GRACE_MS));
        cfg.quiet_window =
            Duration::from_millis(self.quiet_window_ms.unwrap_or(DEFAULT_QUIET_WINDOW_MS));
        cfg.quiet_max_packets_per_sec = self
            .quiet_max_pps
            .unwrap_or(DEFAULT_QUIET_MAX_PACKETS_PER_SEC);

        if cfg.needs_baseline() {
            match support.control {
                ControlRun::Measured => {}
                ControlRun::Skipped => {
                    return Err(format!(
                        "`{command} --skip-preflight` cannot run the busy-spin or network-storm \
                         oracles: both compare against the clean control run the preflight \
                         measures. Drop --skip-preflight, or drop \
                         --check-idle/--check-storms/--check-all-oracles"
                    ))
                }
                ControlRun::Never => {
                    return Err(format!(
                        "`{command}` cannot run the busy-spin or network-storm oracles: both \
                         compare against a clean control run, which only `hunt` (via its \
                         preflight) and `check-oracles` measure. Drop \
                         --check-idle/--check-storms/--check-all-oracles here \
                         (--check-service-health works), or run `hunt` or `check-oracles` instead"
                    ))
                }
            }
        }

        // Tuning that cannot reach an enabled check.
        if !cfg.needs_quiet_probe() {
            for (flag, given) in [
                ("--quiet-drain-ms", self.quiet_drain_ms.is_some()),
                ("--quiet-window-ms", self.quiet_window_ms.is_some()),
            ] {
                if given {
                    return Err(format!(
                        "`{command} {flag}` tunes the quiet-window probe, which no enabled check \
                         takes: add --check-idle or --check-storms, or drop {flag}"
                    ));
                }
            }
        }
        if self.quiet_max_pps.is_some() && cfg.storm_multiplier.is_none() {
            // The quiet packet ceiling is the storm check's; the busy check
            // never reads it.
            return Err(format!(
                "`{command} --quiet-max-pps` is the quiet-window packet ceiling the storm check \
                 applies: add --check-storms, or drop --quiet-max-pps"
            ));
        }
        if self.storm_multiplier.is_some() && !support.run_wide {
            return Err(format!(
                "`{command} --storm-multiplier` scales a run's packets against the clean \
                 control's, which `{command}` does not compare: it applies the absolute \
                 quiet-window ceiling instead, so use --quiet-max-pps here, or run `hunt`"
            ));
        }

        // Domains. A threshold outside its range, or a window of zero, silently
        // disables the check it was meant to tighten.
        if let Some(threshold) = cfg.idle_threshold {
            if !threshold.is_finite() || threshold <= 0.0 || threshold > 1.0 {
                return Err(format!(
                    "--idle-threshold {threshold} is not a fraction of a window in (0, 1]"
                ));
            }
        }
        if let Some(mult) = cfg.storm_multiplier {
            if !mult.is_finite() || mult <= 0.0 {
                return Err(format!(
                    "--storm-multiplier {mult} is not a positive, finite multiple of the clean \
                     control's packets"
                ));
            }
        }
        if !cfg.quiet_max_packets_per_sec.is_finite() || cfg.quiet_max_packets_per_sec < 0.0 {
            return Err(format!(
                "--quiet-max-pps {} is not a packet rate",
                cfg.quiet_max_packets_per_sec
            ));
        }
        if cfg.quiet_window.is_zero() {
            return Err("--quiet-window-ms must be at least 1ms to measure anything".to_owned());
        }
        Ok(cfg)
    }

    /// The oracle configuration for a subcommand that never measures a clean
    /// control run.
    fn config_without_baseline(
        &self,
        command: &'static str,
    ) -> Result<GeneralOracleConfig, String> {
        self.resolve(OracleSupport {
            command,
            control: ControlRun::Never,
            run_wide: false,
            default_all: false,
        })
    }
}

#[derive(Args)]
struct ProbeArgs {
    #[command(flatten)]
    common: CommonArgs,
    #[command(flatten)]
    oracles: OracleArgs,
    /// Ready timeout in seconds of simulated time.
    #[arg(long, default_value_t = 15)]
    ready_timeout_s: u64,
    /// Simulated scout/fault span in seconds.
    #[arg(long, default_value_t = 10)]
    horizon_s: u64,
    /// Simulated milliseconds between scout checkpoints.
    #[arg(long, default_value_t = 1000)]
    checkpoint_interval_ms: u64,
    /// Look-back lead time before each detected event, in milliseconds.
    #[arg(long, default_value_t = 50)]
    lead_ms: u64,
    /// Fault hold duration in milliseconds.
    #[arg(long, default_value_t = 500)]
    fault_duration_ms: u64,
    /// Maximum number of probes to execute.
    #[arg(long, default_value_t = 12)]
    max_probes: usize,
    /// Simulated milliseconds to run after injecting a fault.
    #[arg(long, default_value_t = 15000)]
    probe_window_ms: u64,
    /// Comma-separated fault kinds (or "standard" / "clean" / "all").
    #[arg(long, default_value = "standard")]
    faults: String,
    /// Comma-separated log keywords to trigger look-back events (overrides default).
    #[arg(long)]
    keywords: Option<String>,
    /// Continue probing even after the first failure.
    #[arg(long)]
    keep_going: bool,
    /// Disable automatic delta-debugging shrinkage of discovered failures.
    #[arg(long)]
    no_auto_shrink: bool,
    /// Confirm the (shrunk) failure reproduces from a cold boot at time 0.
    #[arg(long)]
    verify_cold: bool,
    #[arg(long)]
    finish_break: Option<String>,
    /// Simulated settle time given to the --finish-break judge.
    #[arg(long, default_value_t = 200)]
    judge_settle_ms: u64,
    /// Simulated time the --finish-break judge waits for a verdict.
    #[arg(long, default_value_t = 5_000)]
    judge_patience_ms: u64,
    #[arg(long)]
    reproducer: Option<PathBuf>,
    /// Also aim at moments when one service runs this many new blocks of code
    /// within a checkpoint interval (0 = never).
    #[arg(long, default_value_t = 0)]
    pc_triggers: usize,
    #[command(flatten)]
    coverage: CoverageArgs,
    /// Write the application code the search ran as JSON.
    #[arg(long)]
    coverage_out: Option<PathBuf>,
}

/// How application code guides a search. Only ARM64 hosts can record it.
#[derive(Args, Debug, Clone)]
struct CoverageArgs {
    /// What counts as new behaviour: log+wire (log lines, metrics and network
    /// frames), pc (application code), log+pc or all.
    #[arg(long, default_value = "log+wire", value_parser = Guidance::parse)]
    guidance: Guidance,
    /// Also guide by messages: what one service said, then what the service it
    /// told said next, counts as new behaviour, and scout and reallocate aim at
    /// messages too.
    #[arg(long)]
    links: bool,
    /// Comma-separated services whose code counts (default: all of them).
    #[arg(long, value_delimiter = ',')]
    cov_machines: Vec<String>,
}

impl CoverageArgs {
    fn config(
        self,
        burst_threshold: usize,
        bandit: bool,
        dump: bool,
    ) -> Result<CoverageConfig, String> {
        let config = CoverageConfig {
            guidance: self.guidance,
            links: self.links,
            machines: self.cov_machines,
            burst_threshold,
            bandit,
            dump,
        };
        config.check()?;
        Ok(config)
    }
}

fn require_positive_checkpoint_interval(checkpoint_interval_ms: u64) -> Result<Duration, String> {
    if checkpoint_interval_ms == 0 {
        return Err("--checkpoint-interval-ms must be at least 1ms".to_owned());
    }
    Ok(Duration::from_millis(checkpoint_interval_ms))
}

impl ProbeArgs {
    fn to_config(&self, arm: &'static str, reallocate: bool) -> Result<ScoutConfig, String> {
        let faults = FaultKind::parse_list(&self.faults)?;
        let general_oracles = self.oracles.config_without_baseline(arm)?;
        let checkpoint_interval =
            require_positive_checkpoint_interval(self.checkpoint_interval_ms)?;
        let mut detector = Detector::default();
        if let Some(kw) = &self.keywords {
            detector.keywords = kw
                .split(',')
                .map(|s| s.trim().to_ascii_lowercase())
                .filter(|s| !s.is_empty())
                .collect();
        }
        if arm == "plain" && self.pc_triggers > 0 {
            return Err("`plain` aims at no moments, so --pc-triggers does nothing there".into());
        }
        let coverage =
            (self.coverage.clone()).config(self.pc_triggers, false, self.coverage_out.is_some())?;
        Ok(ScoutConfig {
            seed: self.common.seed,
            horizon: Duration::from_secs(self.horizon_s),
            checkpoint_interval,
            lead_time: Duration::from_millis(self.lead_ms),
            fault_duration: Duration::from_millis(self.fault_duration_ms),
            probe_window: Duration::from_millis(self.probe_window_ms),
            max_probes: self.max_probes,
            faults,
            detector,
            stop_on_first_failure: !self.keep_going,
            auto_shrink: !self.no_auto_shrink,
            reallocate,
            coverage,
            judging: Judging {
                ready_timeout: Duration::from_secs(self.ready_timeout_s),
                finish_break: self.finish_break.clone(),
                settle: Duration::from_millis(self.judge_settle_ms),
                patience: Duration::from_millis(self.judge_patience_ms),
                oracles: general_oracles,
                ..Judging::default()
            },
        })
    }
}

#[derive(Subcommand)]
enum Command {
    /// Measure boot, retained snapshot save, and in-place rewind latency on a real project.
    BenchRewind {
        #[command(flatten)]
        common: CommonArgs,
        #[arg(long, default_value_t = 15)]
        ready_timeout_s: u64,
        #[arg(long, default_value_t = 500)]
        step_ms: u64,
        #[arg(long, default_value_t = 5)]
        cycles: usize,
    },
    /// Run an informed plain baseline (uniform fault placement from post-boot checkpoint).
    Plain(ProbeArgs),
    /// Run Scout-and-Rewind look-back exploration on a real project.
    Scout(ProbeArgs),
    /// Run two-phase Reallocation (explore shuffled look-back cells, then focus on winners).
    Reallocate(ProbeArgs),
    /// Run Depth-2+ Look-Back Tree Search (screen healthy depth-1 roots, then look back into recovery events).
    Chain {
        #[command(flatten)]
        args: ProbeArgs,
        /// Number of depth-1 candidates to screen for Stage-2 promotion.
        #[arg(long, default_value_t = 6)]
        stage1_candidates: usize,
        /// Maximum healthy depth-1 roots kept for Stage 2.
        #[arg(long, default_value_t = 4)]
        max_stage1_roots: usize,
        /// Post-fault recovery window in milliseconds to scout for Stage-2 events.
        #[arg(long, default_value_t = 3000)]
        recovery_window_ms: u64,
    },
    /// Run unified Atlas causal state-abstracted branching search on a real project.
    Atlas {
        #[command(flatten)]
        args: ProbeArgs,
        /// Maximum causal fault depth (1 = depth-1 only, 3 = up to 3-fault cascades).
        #[arg(long, default_value_t = 3)]
        max_depth: usize,
        /// Maximum co-resident CoW trajectories (including the clean spine).
        #[arg(long, default_value_t = 8)]
        max_trajectories: usize,
    },
    /// Run novelty-guided multiverse tree search on a real project.
    Explore {
        #[command(flatten)]
        common: CommonArgs,
        #[command(flatten)]
        oracles: OracleArgs,
        #[arg(long, default_value_t = 15)]
        ready_timeout_s: u64,
        #[arg(long, default_value_t = 16)]
        budget: usize,
        #[arg(long, default_value_t = 4)]
        max_depth: usize,
        #[arg(long, default_value_t = 8)]
        max_frontier: usize,
        #[arg(long, default_value_t = 1500)]
        step_ms: u64,
        #[arg(long, default_value_t = 200)]
        fault_min_ms: u64,
        #[arg(long, default_value_t = 1200)]
        fault_max_ms: u64,
        #[arg(long, default_value_t = 2)]
        max_faults_per_step: usize,
        /// Comma-separated fault kinds (or "standard" / "clean" / "all").
        #[arg(long, default_value = "standard")]
        faults: String,
        #[arg(long)]
        keep_going: bool,
        #[arg(long)]
        no_auto_shrink: bool,
        #[arg(long)]
        verify_cold: bool,
        #[arg(long, default_value_t = 3)]
        judge_every: usize,
        /// Simulated time the --finish-break judge waits for a verdict, and the
        /// extra window a judged step advances when there is no breakpoint to
        /// judge at.
        #[arg(long, default_value_t = 20000)]
        judge_patience_ms: u64,
        /// Simulated settle time given to the --finish-break judge.
        #[arg(long, default_value_t = 200)]
        judge_settle_ms: u64,
        #[arg(long)]
        finish_break: Option<String>,
        #[arg(long)]
        reproducer: Option<PathBuf>,
        #[command(flatten)]
        coverage: CoverageArgs,
        /// Choose faults with a bandit that rewards new code and failures.
        #[arg(long)]
        pc_bandit: bool,
        /// Write the application code the search ran as JSON.
        #[arg(long)]
        coverage_out: Option<PathBuf>,
    },
    /// Automated multi-lane portfolio campaign with preflight, deduplication, auto-triage, and cold verification.
    Hunt {
        #[command(flatten)]
        common: CommonArgs,
        /// Comma-separated arms (plain,scout,reallocate,chain,explore,explore-pc-bandit,atlas,atlas-shared,crash-sweep) or "portfolio" / "atlas-portfolio".
        #[arg(long, default_value = "portfolio")]
        arms: String,
        /// Comma-separated seeds or range (e.g. "1,2,3" or "1..=3").
        #[arg(long, default_value = "1..=2")]
        seeds: String,
        /// Number of parallel worker lanes (threads).
        #[arg(long, default_value_t = 2)]
        lanes: usize,
        /// Comma-separated fault kinds (or "standard" / "clean" / "all" / "none").
        #[arg(long, default_value = "clean")]
        faults: String,
        #[arg(long)]
        keywords: Option<String>,
        #[arg(long, default_value_t = 15)]
        ready_timeout_s: u64,
        /// Explicit horizon in seconds (omit to auto-size from preflight).
        #[arg(long)]
        horizon_s: Option<u64>,
        /// Explicit probe window in ms (omit to auto-size from preflight).
        #[arg(long)]
        probe_window_ms: Option<u64>,
        #[arg(long, default_value_t = 500)]
        checkpoint_interval_ms: u64,
        #[arg(long, default_value_t = 30)]
        lead_ms: u64,
        #[arg(long, default_value_t = 600)]
        fault_duration_ms: u64,
        #[arg(long, default_value_t = 16)]
        probes_per_task: usize,
        #[arg(long)]
        finish_break: Option<String>,
        /// Simulated settle time given to the --finish-break judge.
        #[arg(long, default_value_t = 200)]
        judge_settle_ms: u64,
        /// Simulated time the --finish-break judge waits for a verdict.
        #[arg(long, default_value_t = 5_000)]
        judge_patience_ms: u64,
        #[arg(long)]
        skip_preflight: bool,
        /// Optional damaged-control project YAML to confirm the oracle catches injected faults.
        #[arg(long)]
        damaged_project: Option<PathBuf>,
        /// Skip cold-boot verification of bucket representatives.
        #[arg(long)]
        no_verify_cold: bool,
        /// Directory to write report.json, bucket-*.json reproducers and a
        /// probes-*.jsonl log of each task's attempts.
        #[arg(long)]
        out_dir: Option<PathBuf>,
        #[command(flatten)]
        coverage: CoverageArgs,
        /// Also aim at moments when one service runs this many new blocks of
        /// code within a checkpoint interval (0 = never).
        #[arg(long, default_value_t = 0)]
        pc_triggers: usize,
        /// In `explore`, choose faults with a bandit that rewards new code and
        /// failures.
        #[arg(long)]
        pc_bandit: bool,
        /// Write the application code each task ran to cov-ARM-sSEED.json in
        /// --out-dir. Several MB a task on a large application.
        #[arg(long, requires = "out_dir")]
        coverage_dumps: bool,
        /// Maximum faults injected per step in `explore`-family arms.
        #[arg(long, default_value_t = 2)]
        max_faults_per_step: usize,
        /// Stop each task on its first failure, other than a service stopping on
        /// an injected I/O error.
        #[arg(long)]
        stop_on_first_failure: bool,
        /// Disable automatic delta-debugging shrinkage inside each task.
        #[arg(long)]
        no_auto_shrink: bool,
        /// Probes per deterministic synchronization epoch for `atlas-shared` lanes.
        #[arg(long, default_value_t = 4)]
        sync_epoch_probes: usize,
        #[command(flatten)]
        oracles: OracleArgs,
    },
    /// Cold-boot replay a saved reproducer JSON file from time 0.
    Replay {
        #[command(flatten)]
        common: CommonArgs,
        /// Path to saved reproducer JSON.
        #[arg(long)]
        repro: PathBuf,
        /// Optional machine name (e.g. "n2", "m2", "oracle", or "all") whose logs to dump.
        #[arg(long)]
        dump_logs: Option<String>,
        /// Also print each HTTP/1 request and response the machines sent, with
        /// when it was sent and when it arrived.
        #[arg(long)]
        messages: bool,
        /// Override replay horizon in simulated milliseconds.
        #[arg(long)]
        until_ms: Option<u64>,
    },
    /// Re-shrink a saved reproducer JSON file offline via in-place rewind.
    Shrink {
        #[command(flatten)]
        common: CommonArgs,
        /// Path to input reproducer JSON.
        #[arg(long)]
        repro: PathBuf,
        /// Path to write the minimized reproducer JSON.
        #[arg(long)]
        out: Option<PathBuf>,
        /// Minimum fault duration in milliseconds during tightening.
        #[arg(long, default_value_t = 10)]
        min_ms: u64,
        /// Maximum shrink candidate evaluations.
        #[arg(long, default_value_t = 64)]
        max_evals: usize,
        #[arg(long)]
        verify_cold: bool,
    },
    /// Sweep one parameter (offset, duration, or latency) across a pinned reproducer via in-place rewind.
    Sweep {
        #[command(flatten)]
        common: CommonArgs,
        /// Path to pinned reproducer JSON.
        #[arg(long)]
        repro: PathBuf,
        /// Parameter to sweep: offset, duration, or latency.
        #[arg(long)]
        param: String,
        /// Zero-based index of the fault input to mutate.
        #[arg(long, default_value_t = 0)]
        fault_idx: usize,
        /// Minimum sweep value in milliseconds (signed for offset).
        #[arg(long, allow_hyphen_values = true)]
        min: i64,
        /// Maximum sweep value in milliseconds (signed for offset).
        #[arg(long, allow_hyphen_values = true)]
        max: i64,
        /// Step size in milliseconds.
        #[arg(long)]
        step: i64,
    },
    /// Reverse-time binary search to isolate the exact point of no return `[safe_at, broken_at]` of a saved reproducer.
    Bisect {
        #[command(flatten)]
        common: CommonArgs,
        /// Path to failing reproducer JSON.
        #[arg(long)]
        repro: PathBuf,
        /// Stop binary search once `broken_at - safe_at <= resolution_ms`.
        #[arg(long, default_value_t = 25)]
        resolution_ms: u64,
        /// Checkpoint spacing in simulated milliseconds during initial replay.
        #[arg(long, default_value_t = 500)]
        checkpoint_interval_ms: u64,
        /// Maximum binary-search rewind probes.
        #[arg(long, default_value_t = 16)]
        max_steps: usize,
    },
    /// Verify a candidate/patched project fixes a saved reproducer without merely shifting its timing window.
    VerifyFix {
        #[command(flatten)]
        common: CommonArgs,
        /// Candidate (patched) seedbox.yaml or project directory to test.
        #[arg(long)]
        candidate: PathBuf,
        /// Path to pinned failing reproducer JSON.
        #[arg(long)]
        repro: PathBuf,
        /// Fault index to shift across the offset neighborhood.
        #[arg(long, default_value_t = 0)]
        fault_idx: usize,
        /// Offset neighborhood +/- N ms around the pinned trigger to sweep on candidate.
        #[arg(long, default_value_t = 100)]
        offset_range_ms: i64,
        /// Sweep step size in ms.
        #[arg(long, default_value_t = 25)]
        step_ms: i64,
        /// Skip re-confirming the baseline project fails. The verdict then
        /// rests on a confirmation you made yourself: nothing here establishes
        /// that the saved finding was still reproducible before the candidate.
        #[arg(long)]
        skip_baseline: bool,
    },
    /// Systematic CoW crash-disk fork sweep across structured power-loss modes (Prefix/Suffix/DropWindow/Tear4k/Double-Crash).
    CrashSweep {
        #[command(flatten)]
        common: CommonArgs,
        #[arg(long, default_value_t = 15)]
        ready_timeout_s: u64,
        #[arg(long, default_value_t = 12)]
        horizon_s: u64,
        #[arg(long, default_value_t = 20_000)]
        probe_window_ms: u64,
        #[arg(long, default_value_t = 500)]
        checkpoint_interval_ms: u64,
        /// Number of crash timestamps to sample across the active write window.
        #[arg(long, default_value_t = 4)]
        crash_points: usize,
        /// Crash downtime in ms before reboot.
        #[arg(long, default_value_t = 40)]
        crash_duration_ms: u64,
        /// Disable crash-during-recovery double-crash variants.
        #[arg(long)]
        no_double_crash: bool,
        #[arg(long)]
        finish_break: Option<String>,
        /// Simulated settle time given to the --finish-break judge.
        #[arg(long, default_value_t = 200)]
        judge_settle_ms: u64,
        /// Simulated time the --finish-break judge waits for a verdict.
        #[arg(long, default_value_t = 5_000)]
        judge_patience_ms: u64,
        /// Optional directory to write replayable crash-sweep-*.json reproducers.
        #[arg(long)]
        out_dir: Option<PathBuf>,
        #[command(flatten)]
        oracles: OracleArgs,
    },
    /// Run a clean workload pass + quiet-window probe to evaluate general-purpose runtime oracles and inspect per-service busy time and packet counts.
    CheckOracles {
        #[command(flatten)]
        common: CommonArgs,
        #[command(flatten)]
        oracles: OracleArgs,
        #[arg(long, default_value_t = 15)]
        ready_timeout_s: u64,
        /// Optional offset after `ready` (ms) at which to fork the quiet-window probe (default: automatic late-workload checkpoint).
        #[arg(long)]
        quiet_at_ms: Option<u64>,
        #[arg(long, default_value_t = 45)]
        max_run_s: u64,
        /// Write the application code the run covered as JSON.
        #[arg(long)]
        coverage_out: Option<PathBuf>,
    },
    /// Verify a recorded JSON history with the formal Porcupine linearizability or Elle list-append isolation checker.
    #[command(
        long_about = "Verify a recorded JSON history with the formal Porcupine \
         linearizability or Elle list-append isolation checker.\n\n\
         Exit codes:\n  \
         0  the history satisfies the model\n  \
         1  the history violates it: a linearizability violation, or Elle anomalies\n  \
         2  bad invocation, or an unreadable or unparseable history\n  \
         3  inconclusive: nothing to check, no determinate operation, or the \
         search budget ran out before deciding"
    )]
    CheckHistory {
        /// Checker mode: `linearizability` or `elle`.
        #[arg(long)]
        mode: String,
        /// For `elle`: target isolation level (`read-committed`, `snapshot`, `serializable`).
        #[arg(long, default_value = "serializable")]
        isolation: String,
        /// Path to JSON file containing either `[HistoryOp, ...]` or `[Txn, ...]`.
        history: PathBuf,
    },
}

fn print_failure(label: &str, f: &Failure) -> Result<(), String> {
    let triage = triage_failure(f);
    out!(
        "  {label} [{:?}] {:?} at {:.3}s: {}",
        triage.class,
        f.kind,
        f.at.as_nanos() as f64 / 1e9,
        f.detail
    );
    let inputs: Vec<_> = f
        .program
        .delivered()
        .iter()
        .chain(f.program.pending())
        .collect();
    if !inputs.is_empty() {
        out!("    inputs ({}):", inputs.len());
        for inp in &inputs {
            out!(
                "      @{:.3}s key={} {:?}",
                inp.at.as_nanos() as f64 / 1e9,
                inp.key.as_str(),
                inp.what
            );
        }
    }
    if !f.oracle_tail.is_empty() {
        out!("    oracle_tail:");
        for line in &f.oracle_tail {
            out!("      {line}");
        }
    }
    if !f.service_alerts.is_empty() {
        out!("    service_alerts:");
        for line in &f.service_alerts {
            out!("      {line}");
        }
    }
    Ok(())
}

fn print_shrunk(s: &ShrinkReport) -> Result<(), String> {
    out!(
        "  SHRUNK: {} -> {} inputs in {} evals ({:.1}ms): {}",
        s.original_inputs,
        s.minimized_inputs,
        s.evaluations,
        s.elapsed.as_secs_f64() * 1e3,
        s.failure.detail,
    );
    print_failure("MINIMAL", &s.failure)
}

/// What a replay could not measure, for the line under its result. A finding a
/// runtime oracle made cannot recur where that oracle had nothing to measure, so
/// `reproduced=false` alone would read as the finding being gone.
fn unmeasured_line(reproduced: bool, unmeasured: Option<&str>) -> Option<String> {
    let gap = unmeasured?;
    Some(if reproduced {
        format!("  unmeasured: {gap}")
    } else {
        format!("  unmeasured: {gap}; this does not show the finding is gone")
    })
}

fn print_cold(cold: Option<&ColdReplayResult>) -> Result<(), String> {
    if let Some(c) = cold {
        out!(
            "  COLD_REPLAY: reproduced={} matched_kind={} elapsed={:.1}ms",
            c.reproduced,
            c.matched_kind,
            c.elapsed.as_secs_f64() * 1e3
        );
        if let Some(line) = unmeasured_line(c.reproduced, c.unmeasured.as_deref()) {
            out!("{line}");
        }
        if let Some(f) = &c.failure {
            for line in f.oracle_tail.iter().rev().take(5).rev() {
                out!("    cold_oracle: {line}");
            }
        }
    }
    Ok(())
}

/// What a report line adds when a run recorded coverage.
fn coverage_fields(config: &CoverageConfig, coverage: &CoverageTracker) -> String {
    if !config.records() {
        return String::new();
    }
    format!(
        " guidance={} pc_boot={} pc_total={}",
        config.guidance.as_str(),
        coverage.boot_blocks,
        coverage.blocks()
    )
}

/// Write `--coverage-out`, after the results it must not cost anyone.
fn write_coverage(out: Option<&Path>, coverage: &CoverageTracker) -> Result<(), String> {
    out.map_or(Ok(()), |path| coverage.write_json(path))
}

fn print_scout_report(
    arm: &str,
    config: &ScoutConfig,
    r: &ScoutReport,
    cold: Option<&ColdReplayResult>,
    prep: Duration,
) -> Result<(), String> {
    out!(
        "arm={arm} prepare={:.1}ms scout={:.1}ms probes_wall={:.1}ms checkpoints={} events={} probes={} decided={} features={} failures={} shrunk={}{}",
        prep.as_secs_f64() * 1e3,
        r.scout_wall.as_secs_f64() * 1e3,
        r.probes_wall.as_secs_f64() * 1e3,
        r.checkpoints_taken,
        r.events_detected,
        r.outcome.probes.len(),
        r.outcome.decided(),
        r.outcome.unique_features,
        r.outcome.failures.len(),
        r.outcome.shrunk.len(),
        coverage_fields(&config.coverage, &r.outcome.coverage),
    );
    for (i, p) in r.outcome.probes.iter().enumerate() {
        out!(
            "  probe #{:02}: @{:.3}s ({}) {} decided={} failed={} new_feat={} wall={:.1}ms",
            i + 1,
            p.rewind_to.as_nanos() as f64 / 1e9,
            p.event.reason,
            p.fault_label,
            p.verdict.decided,
            p.failed(),
            p.verdict.brand_new,
            p.verdict.elapsed.as_secs_f64() * 1e3,
        );
    }
    for f in r.outcome.failures.iter().take(3) {
        print_failure("FAILURE", f)?;
    }
    for s in &r.outcome.shrunk {
        print_shrunk(s)?;
    }
    print_cold(cold)
}

/// Build the depth-2 chain configuration from the shared probe arguments.
fn chain_config(
    scout: ScoutConfig,
    stage1_candidates: usize,
    max_stage1_roots: usize,
    recovery_window: Duration,
) -> ChainConfig {
    ChainConfig {
        seed: scout.seed,
        horizon: scout.horizon,
        checkpoint_interval: scout.checkpoint_interval,
        lead_time: scout.lead_time,
        fault_duration: scout.fault_duration,
        recovery_window,
        probe_window: scout.probe_window,
        stage1_candidates,
        max_stage1_roots,
        stage2_probes: scout.max_probes,
        faults: scout.faults,
        detector: scout.detector,
        stop_on_first_failure: scout.stop_on_first_failure,
        auto_shrink: scout.auto_shrink,
        coverage: scout.coverage,
        judging: scout.judging,
    }
}

/// Build the unified `Atlas` configuration from the shared probe arguments.
fn atlas_config(
    scout: ScoutConfig,
    max_depth: usize,
    max_trajectories: usize,
) -> Result<AtlasConfig, String> {
    if max_depth == 0 {
        return Err("--max-depth must be at least 1".to_owned());
    }
    if max_trajectories == 0 {
        return Err("--max-trajectories must be at least 1".to_owned());
    }
    Ok(AtlasConfig {
        seed: scout.seed,
        horizon: scout.horizon,
        checkpoint_interval: scout.checkpoint_interval,
        lead_time: scout.lead_time,
        fault_duration: scout.fault_duration,
        probe_window: scout.probe_window,
        max_probes: scout.max_probes,
        max_depth,
        max_trajectories,
        faults: scout.faults,
        detector: scout.detector,
        stop_on_first_failure: scout.stop_on_first_failure,
        auto_shrink: scout.auto_shrink,
        coverage: scout.coverage,
        judging: scout.judging,
        ..AtlasConfig::default()
    })
}

/// How one swept point came out. A point that never reached a verdict has not
/// passed: calling it `PASS` is how an undecided candidate reads as a fix.
fn point_status(point: &SweepPoint) -> &'static str {
    if point.failed && point.matched {
        "FAIL"
    } else if point.failed {
        // Something failed here, but not the finding this reproducer is about.
        "FAIL_OTHER"
    } else if point.unmeasured.is_some() {
        // A check this finding needs could not be measured here, so nothing was
        // established either way.
        "UNMEASURED"
    } else if point.decided {
        "PASS"
    } else {
        "UNDECIDED"
    }
}

/// Exit codes. These tools are scripted against, so a model violation, an
/// inconclusive check and a bad invocation have to be told apart. Documented
/// in `check-history --help`.
const EXIT_OK: u8 = 0;
const EXIT_VIOLATION: u8 = 1;
const EXIT_USAGE: u8 = 2;
const EXIT_INDETERMINATE: u8 = 3;

/// Print a linearizability verdict, with the counts behind it, and return its
/// exit code. The counts matter: `ops=0 verdict=OK` used to be how a crashed
/// oracle looked.
fn report_linearizability(ops: usize, verdict: &linearizability::Verdict) -> Result<u8, String> {
    match verdict {
        linearizability::Verdict::Linearizable { keys, definite_ops } => {
            out!(
                "check-history mode=linearizability ops={ops} definite_ops={definite_ops} \
                 keys={keys} verdict=LINEARIZABLE"
            );
            Ok(EXIT_OK)
        }
        linearizability::Verdict::Violation(v) => {
            out!(
                "check-history mode=linearizability ops={ops} key={} verdict=VIOLATION",
                v.key
            );
            out!("  {}", v.detail);
            Ok(EXIT_VIOLATION)
        }
        linearizability::Verdict::Indeterminate { detail } => {
            out!("check-history mode=linearizability ops={ops} verdict=INDETERMINATE");
            out!("  {detail}");
            Ok(EXIT_INDETERMINATE)
        }
    }
}

/// Print an Elle verdict and return its exit code. The anomaly list is the
/// result, so it goes to stdout with the verdict.
fn report_elle(txns: &[elle::Txn], level: elle::IsolationLevel) -> Result<u8, String> {
    let committed = txns
        .iter()
        .filter(|t| t.committed && !t.indeterminate)
        .count();
    if let Some(detail) = elle::nothing_checked(txns) {
        out!(
            "check-history mode=elle isolation={level:?} txns={} committed={committed} \
             verdict=INDETERMINATE",
            txns.len()
        );
        out!("  {detail}");
        return Ok(EXIT_INDETERMINATE);
    }
    let anomalies = elle::check_list_append(txns, level);
    if anomalies.is_empty() {
        out!(
            "check-history mode=elle isolation={level:?} txns={} committed={committed} \
             verdict=CLEAN",
            txns.len()
        );
        return Ok(EXIT_OK);
    }
    out!(
        "check-history mode=elle isolation={level:?} txns={} committed={committed} \
         anomalies={} verdict=VIOLATION",
        txns.len(),
        anomalies.len()
    );
    for a in &anomalies {
        out!("  ANOMALY {}: {} cycle={:?}", a.kind, a.detail, a.cycle);
    }
    Ok(EXIT_VIOLATION)
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let mut exit = EXIT_OK;
    match run(cli.command, &mut exit) {
        Ok(()) => ExitCode::from(exit),
        Err(err) => {
            eprintln!("error: {err}");
            ExitCode::from(EXIT_USAGE)
        }
    }
}

/// Run one subcommand, printing its results to stdout. `exit` carries a verdict
/// code back to `main`; everything else returns a contextual error.
fn run(command: Command, exit: &mut u8) -> Result<(), String> {
    match command {
        Command::BenchRewind {
            common,
            ready_timeout_s,
            step_ms,
            cycles,
        } => bench_rewind(
            &common.inputs()?,
            Duration::from_secs(ready_timeout_s),
            Duration::from_millis(step_ms),
            cycles,
        )
        .and_then(|report| {
            out!(
                "prepare={:.1}ms boot={:.1}ms save={:.1}ms ready_sim={:.3}s services={:?}",
                report.prepare_wall.as_secs_f64() * 1e3,
                report.boot_wall.as_secs_f64() * 1e3,
                report.save_wall.as_secs_f64() * 1e3,
                report.ready_at_ns as f64 / 1e9,
                report.services,
            );
            for (i, c) in report.cycles.iter().enumerate() {
                out!(
                    "  cycle {}: rewind={:.2}ms advance={:.2}ms rewound={} exported={} loaded={} pages={}",
                    i + 1,
                    c.rewind_wall.as_secs_f64() * 1e3,
                    c.advance_wall.as_secs_f64() * 1e3,
                    c.restore.rewound,
                    c.restore.exported,
                    c.restore.loaded,
                    c.restore.pages_rewritten,
                );
            }
                Ok(())
            }),
        Command::Plain(args) => args.to_config("plain", false).and_then(|cfg| {
            run_project_plain(
                &args.common.inputs()?,
                &cfg,
                args.verify_cold,
                args.reproducer.as_deref(),
            )
            .and_then(|(r, cold, prep)| {
                print_scout_report("plain", &cfg, &r, cold.as_ref(), prep)?;
                write_coverage(args.coverage_out.as_deref(), &r.outcome.coverage)
            })
        }),
        Command::Scout(args) => args.to_config("scout", false).and_then(|cfg| {
            run_project_scout(
                &args.common.inputs()?,
                &cfg,
                args.verify_cold,
                args.reproducer.as_deref(),
            )
            .and_then(|(r, cold, prep)| {
                print_scout_report("scout", &cfg, &r, cold.as_ref(), prep)?;
                write_coverage(args.coverage_out.as_deref(), &r.outcome.coverage)
            })
        }),
        Command::Reallocate(args) => args.to_config("reallocate", true).and_then(|cfg| {
            run_project_scout(
                &args.common.inputs()?,
                &cfg,
                args.verify_cold,
                args.reproducer.as_deref(),
            )
            .and_then(|(r, cold, prep)| {
                print_scout_report("reallocate", &cfg, &r, cold.as_ref(), prep)?;
                write_coverage(args.coverage_out.as_deref(), &r.outcome.coverage)
            })
        }),
        Command::Chain {
            args,
            stage1_candidates,
            max_stage1_roots,
            recovery_window_ms,
        } => args.to_config("chain", false).and_then(|scout_cfg| {
            let cfg = chain_config(
                scout_cfg,
                stage1_candidates,
                max_stage1_roots,
                Duration::from_millis(recovery_window_ms),
            );
            run_project_chain(
                &args.common.inputs()?,
                &cfg,
                args.verify_cold,
                args.reproducer.as_deref(),
            )
            .and_then(|(r, cold, prep)| {
                out!(
                    "arm=chain prepare={:.1}ms wall={:.1}ms stage0_events={} stage1_screened={} stage1_promoted={} stage2_probes={} decided={} features={} failures={} shrunk={}{}",
                    prep.as_secs_f64() * 1e3,
                    r.total_wall.as_secs_f64() * 1e3,
                    r.stage0_events,
                    r.stage1_screened,
                    r.stage1_promoted,
                    r.stage2_probes,
                    r.outcome.decided(),
                    r.outcome.unique_features,
                    r.outcome.failures.len(),
                    r.outcome.shrunk.len(),
                    coverage_fields(&cfg.coverage, &r.outcome.coverage),
                );
                for (i, p) in r.outcome.probes.iter().enumerate() {
                    out!(
                        "  probe #{:02} [d{}]: @{:.3}s ({}) {} decided={} failed={} wall={:.1}ms",
                        i + 1,
                        p.depth,
                        p.rewind_to.as_nanos() as f64 / 1e9,
                        p.event.reason,
                        p.fault_label,
                        p.verdict.decided,
                        p.failed(),
                        p.verdict.elapsed.as_secs_f64() * 1e3,
                    );
                }
                for f in r.outcome.failures.iter().take(3) {
                    print_failure("FAILURE", f)?;
                }
                for s in &r.outcome.shrunk {
                    print_shrunk(s)?;
                }
                print_cold(cold.as_ref())?;
                write_coverage(args.coverage_out.as_deref(), &r.outcome.coverage)
            })
        }),
        Command::Atlas {
            args,
            max_depth,
            max_trajectories,
        } => args.to_config("atlas", false).and_then(|scout_cfg| {
            let cfg = atlas_config(scout_cfg, max_depth, max_trajectories)?;
            run_project_atlas(
                &args.common.inputs()?,
                &cfg,
                args.verify_cold,
                args.reproducer.as_deref(),
            )
            .and_then(|(r, cold, prep)| {
                out!(
                    "arm=atlas prepare={:.1}ms scout={:.1}ms search={:.1}ms checkpoints={} triggers={} promoted={} evicted={} states={} disk_deduped={} probes={} decided={} features={} failures={} shrunk={}{}",
                    prep.as_secs_f64() * 1e3,
                    r.scout_wall.as_secs_f64() * 1e3,
                    r.search_wall.as_secs_f64() * 1e3,
                    r.checkpoints_taken,
                    r.triggers_extracted,
                    r.trajectories_promoted,
                    r.trajectories_evicted,
                    r.abstract_states_seen,
                    r.crash_modes_deduped,
                    r.outcome.probes.len(),
                    r.outcome.decided(),
                    r.outcome.unique_features,
                    r.outcome.failures.len(),
                    r.outcome.shrunk.len(),
                    coverage_fields(&cfg.coverage, &r.outcome.coverage),
                );
                for (i, p) in r.outcome.probes.iter().enumerate() {
                    out!(
                        "  probe #{:02} [d{}]: @{:.3}s ({}) {} decided={} failed={} new_feat={} wall={:.1}ms",
                        i + 1,
                        p.depth,
                        p.rewind_to.as_nanos() as f64 / 1e9,
                        p.event.reason,
                        p.fault_label,
                        p.verdict.decided,
                        p.failed(),
                        p.verdict.brand_new,
                        p.verdict.elapsed.as_secs_f64() * 1e3,
                    );
                }
                for f in r.outcome.failures.iter().take(3) {
                    print_failure("FAILURE", f)?;
                }
                for s in &r.outcome.shrunk {
                    print_shrunk(s)?;
                }
                print_cold(cold.as_ref())?;
                write_coverage(args.coverage_out.as_deref(), &r.outcome.coverage)?;
                r.error.map_or(Ok(()), |e| Err(format!("atlas stopped early: {e}")))
            })
        }),
        Command::Explore {
            common,
            oracles,
            ready_timeout_s,
            budget,
            max_depth,
            max_frontier,
            step_ms,
            fault_min_ms,
            fault_max_ms,
            max_faults_per_step,
            faults,
            keep_going,
            no_auto_shrink,
            verify_cold,
            judge_every,
            judge_patience_ms,
            judge_settle_ms,
            finish_break,
            reproducer,
            coverage,
            pc_bandit,
            coverage_out,
        } => FaultKind::parse_list(&faults).and_then(|fault_kinds| {
            let coverage = coverage.config(0, pc_bandit, coverage_out.is_some())?;
            let general_oracles = oracles.config_without_baseline("explore")?;
            let cfg = ExploreConfig {
                seed: common.seed,
                budget,
                max_depth,
                max_frontier,
                step_window: Duration::from_millis(step_ms),
                fault_duration_min: Duration::from_millis(fault_min_ms),
                fault_duration_max: Duration::from_millis(fault_max_ms),
                max_faults_per_step,
                faults: fault_kinds,
                stop_on_first_failure: !keep_going,
                auto_shrink: !no_auto_shrink,
                judge_every,
                no_break_window: Duration::from_millis(judge_patience_ms),
                coverage,
                judging: Judging {
                    ready_timeout: Duration::from_secs(ready_timeout_s),
                    finish_break,
                    settle: Duration::from_millis(judge_settle_ms),
                    patience: Duration::from_millis(judge_patience_ms),
                    oracles: general_oracles,
                    ..Judging::default()
                },
            };
            run_project_explore(&common.inputs()?, &cfg, verify_cold, reproducer.as_deref())
                .and_then(|(r, cold, prep)| {
                    out!(
                        "arm=explore prepare={:.1}ms boot={:.1}ms search={:.1}ms steps={} decided={} saved={} evicted={} features={} max_depth={} failures={} shrunk={}{}",
                        prep.as_secs_f64() * 1e3,
                        r.boot_wall.as_secs_f64() * 1e3,
                        r.search_wall.as_secs_f64() * 1e3,
                        r.outcome.probes.len(),
                        r.outcome.decided(),
                        r.branches_saved,
                        r.branches_evicted,
                        r.outcome.unique_features,
                        r.max_depth_reached,
                        r.outcome.failures.len(),
                        r.outcome.shrunk.len(),
                        coverage_fields(&cfg.coverage, &r.outcome.coverage),
                    );
                    for f in r.outcome.failures.iter().take(3) {
                        print_failure("FAILURE", f)?;
                    }
                    for s in &r.outcome.shrunk {
                        print_shrunk(s)?;
                    }
                    print_cold(cold.as_ref())?;
                    write_coverage(coverage_out.as_deref(), &r.outcome.coverage)
                })
        }),
        Command::Hunt {
            common,
            arms,
            seeds,
            lanes,
            faults,
            keywords,
            ready_timeout_s,
            horizon_s,
            probe_window_ms,
            checkpoint_interval_ms,
            lead_ms,
            fault_duration_ms,
            probes_per_task,
            finish_break,
            judge_settle_ms,
            judge_patience_ms,
            skip_preflight,
            damaged_project,
            no_verify_cold,
            out_dir,
            coverage,
            pc_triggers,
            pc_bandit,
            coverage_dumps,
            max_faults_per_step,
            stop_on_first_failure,
            no_auto_shrink,
            sync_epoch_probes,
            oracles,
        } => HuntArm::parse_list(&arms)
            .and_then(|arm_list| {
                let seed_list = parse_seeds(&seeds)?;
                let fault_list = FaultKind::parse_list(&faults)?;
                let checkpoint_interval =
                    require_positive_checkpoint_interval(checkpoint_interval_ms)?;
                if max_faults_per_step == 0 {
                    return Err("--max-faults-per-step must be at least 1; use `--faults none` \
                                for a campaign without faults"
                        .to_owned());
                }
                if sync_epoch_probes == 0 {
                    return Err("--sync-epoch-probes must be at least 1".to_owned());
                }
                let uses = |arms: &[HuntArm]| arm_list.iter().any(|arm| arms.contains(arm));
                if pc_bandit && !uses(&[HuntArm::Explore]) {
                    return Err("--pc-bandit does nothing without the `explore` arm".into());
                }
                if pc_triggers > 0
                    && !uses(&[
                        HuntArm::Scout,
                        HuntArm::Reallocate,
                        HuntArm::Chain,
                        HuntArm::Atlas,
                        HuntArm::AtlasShared,
                    ])
                {
                    return Err(
                        "--pc-triggers does nothing without `scout`, `reallocate`, `chain`, `atlas` or `atlas-shared`"
                            .into(),
                    );
                }
                let coverage = CoverageConfig {
                    guidance: coverage.guidance,
                    links: coverage.links,
                    machines: coverage.cov_machines,
                    burst_threshold: pc_triggers,
                    bandit: pc_bandit,
                    dump: coverage_dumps,
                };
                validate_hunt_coverage(&arm_list, &coverage)?;
                let kw = keywords.map(|k| {
                    k.split(',')
                        .map(|s| s.trim().to_ascii_lowercase())
                        .filter(|s| !s.is_empty())
                        .collect()
                });
                if skip_preflight && damaged_project.is_some() {
                    // The damaged control is part of the preflight, so there is
                    // nowhere for it to run.
                    return Err("`hunt --skip-preflight --damaged-project` cannot check the \
                                damaged control: it is the preflight that runs it. Drop one of \
                                the two"
                        .to_owned());
                }
                // A campaign with no preflight has no clean control, so the
                // checks that compare against one are refused here rather than
                // accepted and then skipped for every lane.
                let general_oracles = oracles.resolve(OracleSupport {
                    command: "hunt",
                    control: if skip_preflight {
                        ControlRun::Skipped
                    } else {
                        ControlRun::Measured
                    },
                    run_wide: true,
                    default_all: false,
                })?;
                let cfg = HuntConfig {
                    arms: arm_list,
                    seeds: seed_list,
                    lanes,
                    faults: fault_list,
                    keywords: kw,
                    horizon: horizon_s.map(Duration::from_secs),
                    probe_window: probe_window_ms.map(Duration::from_millis),
                    checkpoint_interval,
                    lead_time: Duration::from_millis(lead_ms),
                    fault_duration: Duration::from_millis(fault_duration_ms),
                    probes_per_task,
                    skip_preflight,
                    damaged_project,
                    verify_cold: !no_verify_cold,
                    out_dir,
                    coverage,
                    max_faults_per_step,
                    stop_on_first_failure,
                    auto_shrink: !no_auto_shrink,
                    sync_epoch_probes,
                    judging: Judging {
                        ready_timeout: Duration::from_secs(ready_timeout_s),
                        finish_break,
                        settle: Duration::from_millis(judge_settle_ms),
                        patience: Duration::from_millis(judge_patience_ms),
                        oracles: general_oracles,
                        ..Judging::default()
                    },
                };
                run_hunt(&common.inputs()?, &cfg)
            })
            .and_then(|report| {
                out!("{}", format_hunt_summary(&report).trim_end());
                Ok(())
            }),
        Command::Replay {
            common,
            repro,
            dump_logs,
            messages,
            until_ms,
        } => replay_project_reproducer(
            &common.inputs()?,
            &repro,
            Show {
                logs: dump_logs.as_deref(),
                messages,
            },
            until_ms,
        )
            .and_then(|r| {
                out!(
                    "replay prepare={:.1}ms replay={:.1}ms reproduced={} matched_kind={}",
                    r.prepare_wall.as_secs_f64() * 1e3,
                    r.replay_wall.as_secs_f64() * 1e3,
                    r.reproduced,
                    r.matched_kind,
                );
                if let Some(line) = unmeasured_line(r.reproduced, r.unmeasured.as_deref()) {
                    out!("{line}");
                }
                if let Some(f) = &r.failure {
                    print_failure("REPLAYED", f)?;
                }
                if messages {
                    out!("  messages ({}):", r.messages.len());
                    for line in &r.messages {
                        out!("    {line}");
                    }
                }
                if !r.dumped_logs.is_empty() {
                    out!("  dumped_logs ({}):", r.dumped_logs.len());
                    for line in &r.dumped_logs {
                        out!("    {line}");
                    }
                }
                Ok(())
            }),
        Command::Shrink {
            common,
            repro,
            out,
            min_ms,
            max_evals,
            verify_cold,
        } => shrink_project_reproducer(
            &common.inputs()?,
            &repro,
            out.as_deref(),
            Duration::from_millis(min_ms),
            max_evals,
            verify_cold,
        )
        .and_then(|(s, cold, prep)| {
            out!("shrink prepare={:.1}ms", prep.as_secs_f64() * 1e3);
            print_shrunk(&s)?;
            print_cold(cold.as_ref())?;
                Ok(())
            }),
        Command::Sweep {
            common,
            repro,
            param,
            fault_idx,
            min,
            max,
            step,
        } => SweepParam::parse(&param).and_then(|p| {
            sweep_project_reproducer(&common.inputs()?, &repro, p, fault_idx, min, max, step)
                .and_then(|r| {
                    let hits = r.points.iter().filter(|pt| pt.failed).count();
                    let decided = r.points.iter().filter(|pt| pt.decided).count();
                    out!(
                        "sweep param={:?} prepare={:.1}ms anchor={:.1}ms (@{:.3}s) points={} decided={} hits={}",
                        r.param,
                        r.prepare_wall.as_secs_f64() * 1e3,
                        r.anchor_wall.as_secs_f64() * 1e3,
                        r.anchor_at_ns as f64 / 1e9,
                        r.points.len(),
                        decided,
                        hits,
                    );
                    for pt in &r.points {
                        out!(
                            "  {:>6}ms : {:9} decided={:<5} class={:<28} tag={:<22} wall={:.1}ms",
                            pt.value_ms,
                            point_status(pt),
                            pt.decided,
                            pt.class
                                .map(|c| format!("{c:?}"))
                                .unwrap_or_else(|| "-".into()),
                            pt.oracle_tag.as_deref().unwrap_or("-"),
                            pt.elapsed.as_secs_f64() * 1e3,
                        );
                    }
                    Ok(())
                })
        }),
        Command::Bisect {
            common,
            repro,
            resolution_ms,
            checkpoint_interval_ms,
            max_steps,
        } => {
            let checkpoint_interval =
                require_positive_checkpoint_interval(checkpoint_interval_ms)?;
            bisect_project_reproducer(
                &common.inputs()?,
                &repro,
                Duration::from_millis(resolution_ms),
                checkpoint_interval,
                max_steps,
            )
        }
        .and_then(|(r, prep)| {
            let width_ms =
                r.broken_at.as_nanos().saturating_sub(r.safe_at.as_nanos()) as f64 / 1e6;
            let window = match r.window {
                Window::Measured => format!(
                    "point_of_no_return=[{:.3}s, {:.3}s] (width={width_ms:.1}ms)",
                    r.safe_at.as_nanos() as f64 / 1e9,
                    r.broken_at.as_nanos() as f64 / 1e9,
                ),
                Window::NoSafeLowerBound => {
                    // Healing everything at the earliest cut still failed, which
                    // is a conclusion about the program, not a missing verdict —
                    // but only about *this* finding when that cut failed with it.
                    *exit = EXIT_INDETERMINATE;
                    if r.steps.first().is_some_and(|st| st.matched) {
                        "point_of_no_return=NO_SAFE_LOWER_BOUND (healing every fault at the \
                         earliest cut still produced this finding, so it does not depend on \
                         anything after it)"
                            .to_owned()
                    } else {
                        "point_of_no_return=NO_SAFE_LOWER_BOUND (healing every fault at the \
                         earliest cut still failed, but with another failure, so nothing was \
                         established about the saved finding)"
                            .to_owned()
                    }
                }
                Window::Undecided => {
                    // A cut that neither failed nor completed bounds nothing, so
                    // there is no measured window to report.
                    *exit = EXIT_INDETERMINATE;
                    "point_of_no_return=INDETERMINATE (a bounding recovery check never reached a \
                     verdict; give the reproducer a longer horizon)"
                        .to_owned()
                }
            };
            out!(
                "bisect prepare={:.1}ms wall={:.1}ms checkpoints={} steps={} {window}",
                prep.as_secs_f64() * 1e3,
                r.total_wall.as_secs_f64() * 1e3,
                r.checkpoints_taken,
                r.steps.len(),
            );
            for (i, st) in r.steps.iter().enumerate() {
                let verdict = if st.unmeasured.is_some() {
                    "UNMEASURED"
                } else if st.undecided {
                    "UNDECIDED"
                } else if st.recoverable {
                    "SAFE"
                } else if st.matched {
                    "BROKEN"
                } else {
                    // Still broken, but not with the finding being bisected.
                    "BROKEN_OTHER"
                };
                out!(
                    "  step {:02}: cut=@{:.3}s -> {:<13} ran_to={:.3}s wall={:.1}ms",
                    i,
                    st.cut_at.as_nanos() as f64 / 1e9,
                    verdict,
                    st.ran_to.as_nanos() as f64 / 1e9,
                    st.elapsed.as_secs_f64() * 1e3,
                );
                if let Some(why) = &st.unmeasured {
                    out!("      {why}");
                }
            }
            if !r.window_inputs.is_empty() {
                out!("  window_inputs ({}):", r.window_inputs.len());
                for line in &r.window_inputs {
                    out!("    {line}");
                }
            }
            if !r.window_logs.is_empty() {
                out!("  window_logs ({}):", r.window_logs.len());
                for line in &r.window_logs {
                    out!("    {line}");
                }
            }
                Ok(())
            }),
        Command::VerifyFix {
            common,
            candidate,
            repro,
            fault_idx,
            offset_range_ms,
            step_ms,
            skip_baseline,
        } => verify_fix_reproducer(
            &common.inputs()?,
            &candidate,
            &repro,
            fault_idx,
            offset_range_ms,
            step_ms,
            skip_baseline,
        )
        .and_then(|r| {
            let verdict = match r.verdict {
                FixVerdict::Fixed => "FIXED",
                FixVerdict::NotFixed => {
                    *exit = EXIT_VIOLATION;
                    "NOT_FIXED"
                }
                FixVerdict::Indeterminate => {
                    *exit = EXIT_INDETERMINATE;
                    "INDETERMINATE"
                }
            };
            out!(
                "verify-fix baseline_reproduced={} ({:.1}ms) candidate_points={} candidate_hits={} matching_hits={} verdict={verdict}",
                r.baseline_reproduced,
                r.baseline_wall.as_secs_f64() * 1e3,
                r.candidate_sweep.points.len(),
                r.candidate_hits,
                r.matching_hits,
            );
            if skip_baseline {
                out!(
                    "  --skip-baseline: the baseline was not re-confirmed here, so FIXED rests on a confirmation made elsewhere"
                );
            }
            if !r.offset_sweep_applies {
                out!(
                    "  no offset sweep applies: the reproducer has no fault inputs to shift, so only the unchanged program was evaluated"
                );
            }
            if !r.candidate_sweep.shared_anchor {
                out!(
                    "  every candidate point ran from boot: this project is still starting up at the anchor, so no checkpoint could be shared"
                );
            }
            for pt in &r.candidate_sweep.points {
                out!(
                    "  offset {:>+6}ms : {:10} decided={:<5} tag={:<22} ran_to={:.3}s wall={:.1}ms",
                    pt.value_ms,
                    point_status(pt),
                    pt.decided,
                    pt.oracle_tag.as_deref().unwrap_or("-"),
                    pt.ran_to_ns as f64 / 1e9,
                    pt.elapsed.as_secs_f64() * 1e3,
                );
                if let Some(why) = &pt.undecided_because {
                    out!("      {why}");
                }
            }
            for missing in &r.unmeasured {
                out!("  unmeasured: {missing}");
            }
                Ok(())
            }),
        Command::CrashSweep {
            common,
            ready_timeout_s,
            horizon_s,
            probe_window_ms,
            checkpoint_interval_ms,
            crash_points,
            crash_duration_ms,
            no_double_crash,
            finish_break,
            judge_settle_ms,
            judge_patience_ms,
            out_dir,
            oracles,
        } => oracles.config_without_baseline("crash-sweep").and_then(|general_oracles| {
            let checkpoint_interval =
                require_positive_checkpoint_interval(checkpoint_interval_ms)?;
            let cfg = CrashSweepConfig {
                horizon: Duration::from_secs(horizon_s),
                probe_window: Duration::from_millis(probe_window_ms),
                checkpoint_interval,
                crash_points,
                crash_duration: Duration::from_millis(crash_duration_ms),
                double_crash: !no_double_crash,
                judging: Judging {
                    ready_timeout: Duration::from_secs(ready_timeout_s),
                    finish_break,
                    settle: Duration::from_millis(judge_settle_ms),
                    patience: Duration::from_millis(judge_patience_ms),
                    oracles: general_oracles,
                    ..Judging::default()
                },
                ..CrashSweepConfig::default()
            };
            crash_sweep_project(&common.inputs()?, &cfg, out_dir.as_deref())
                .and_then(|(r, saved, prep)| {
                    out!(
                        "crash-sweep prepare={:.1}ms scout={:.1}ms total_wall={:.1}ms checkpoints={} probes={} decided={} unique_hits={}",
                        prep.as_secs_f64() * 1e3,
                        r.scout_wall.as_secs_f64() * 1e3,
                        r.total_wall.as_secs_f64() * 1e3,
                        r.checkpoints_taken,
                        r.probes_run,
                        r.decided,
                        r.unique_hits.len(),
                    );
                    if !r.hits_by_mode.is_empty() {
                        out!("  hits_by_mode:");
                        for (mode, count) in &r.hits_by_mode {
                            out!("    {mode:<24} : {count}");
                        }
                    }
                    for (i, hit) in r.unique_hits.iter().enumerate() {
                        let m = if hit.double_crash {
                            format!("{}+double", mode_label(hit.mode))
                        } else {
                            mode_label(hit.mode)
                        };
                        out!(
                            "  hit {:02}: target=m{} at={:.3}s mode={} class={:?} sig={} wall={:.1}ms",
                            i + 1,
                            hit.target.index(),
                            hit.at.as_nanos() as f64 / 1e9,
                            m,
                            hit.triage.class,
                            hit.triage.signature,
                            hit.wall.as_secs_f64() * 1e3,
                        );
                        if let Some(p) = saved.get(i) {
                            out!("    saved: {}", p.display());
                        }
                    }
                    Ok(())
                })
        }),
        Command::CheckOracles {
            common,
            oracles,
            ready_timeout_s,
            quiet_at_ms,
            max_run_s,
            coverage_out,
        } => {
            // check-oracles measures the control itself, so the run-wide
            // comparisons have nothing to compare against here; its quiet
            // window does the measuring.
            let ocfg = oracles.resolve(OracleSupport {
                command: "check-oracles",
                control: ControlRun::Measured,
                run_wide: false,
                default_all: true,
            })?;
            if quiet_at_ms.is_some() && !ocfg.needs_quiet_probe() {
                return Err("`check-oracles --quiet-at-ms` places the quiet-window probe, which \
                            no enabled check takes: add --check-idle or --check-storms, or drop \
                            --quiet-at-ms"
                    .to_owned());
            }
            let coverage = CoverageConfig {
                dump: coverage_out.is_some(),
                ..Default::default()
            };
            coverage.check()?;
            check_project_oracles(
                &common.inputs()?,
                &ocfg,
                Duration::from_secs(ready_timeout_s),
                quiet_at_ms,
                Duration::from_secs(max_run_s),
                &coverage,
            )
            .and_then(|r| {
                let dur_s = r.baseline.duration_ns as f64 / 1e9;
                out!(
                    "check-oracles prepare={:.1}ms wall={:.1}ms ready={:.3}s finish={:.3}s active={:.3}s total_svc_pkts={}{}",
                    r.prepare_wall.as_secs_f64() * 1e3,
                    r.run_wall.as_secs_f64() * 1e3,
                    r.ready_at.as_nanos() as f64 / 1e9,
                    r.finished_at.as_nanos() as f64 / 1e9,
                    dur_s,
                    r.baseline.total_service_sent,
                    coverage_fields(&coverage, &r.coverage),
                );
                out!("  active workload baseline (since ready):");
                for (i, name) in r.baseline.per_machine_names.iter().enumerate() {
                    if i == 0 {
                        continue;
                    }
                    let busy_ns = r.baseline.busy_ns_since_ready(i);
                    let pkts = r.baseline.sent_since_ready(i);
                    let pct = r.baseline.busy_fraction(i) * 100.0;
                    out!(
                        "    {name:<12} busy={pct:5.1}% ({:.1}ms) sent_pkts={pkts}",
                        busy_ns as f64 / 1e6
                    );
                }
                if let Some(q) = &r.quiet_window {
                    let qms = q
                        .measured_end_ns
                        .saturating_sub(q.measured_start_ns)
                        / 1_000_000;
                    out!(
                        "  quiet window (paused_oracle=@{:.3}s measured={qms}ms):",
                        q.paused_at_ns as f64 / 1e9
                    );
                    for s in &q.services {
                        out!(
                            "    {:<12} busy={:5.1}% ({:.1}ms) saturations={} pkts={} ({:.1} pkt/s) exited={}",
                            s.machine,
                            s.busy_fraction * 100.0,
                            s.busy_ns as f64 / 1e6,
                            s.saturations,
                            s.sent_packets,
                            s.packets_per_sec,
                            s.exited
                        );
                    }
                }
                if let Some(f) = &r.failure {
                    out!("  verdict=VIOLATION");
                    print_failure("ORACLE_VIOLATION", f)?;
                    *exit = EXIT_VIOLATION;
                } else if let Some(why) = &r.indeterminate {
                    // Measuring nothing is not a pass.
                    out!("  verdict=INDETERMINATE");
                    out!("    {why}");
                    *exit = EXIT_INDETERMINATE;
                } else {
                    out!("  verdict=PASS");
                }
                write_coverage(coverage_out.as_deref(), &r.coverage)
            })
        }
        Command::CheckHistory {
            mode,
            isolation,
            history,
        } => {
            let raw = std::fs::read_to_string(&history)
                .map_err(|e| format!("read {}: {e}", history.display()));
            raw.and_then(|text| match mode.to_ascii_lowercase().as_str() {
                "linearizability" | "lin" | "porcupine" => {
                    let ops: Vec<linearizability::HistoryOp> = serde_json::from_str(&text)
                        .map_err(|e| format!("parse HistoryOp JSON: {e}"))?;
                    *exit =
                        report_linearizability(ops.len(), &linearizability::check_history(&ops))?;
                    Ok(())
                }
                "elle" | "isolation" => {
                    let level = match isolation.to_ascii_lowercase().as_str() {
                        "rc" | "read-committed" | "read_committed" => elle::IsolationLevel::ReadCommitted,
                        "si" | "snapshot" | "snapshot-isolation" | "repeatable-read" => {
                            elle::IsolationLevel::SnapshotIsolation
                        }
                        "ser" | "serializable" | "ssi" => elle::IsolationLevel::Serializable,
                        other => return Err(format!("unknown isolation level `{other}`")),
                    };
                    let txns: Vec<elle::Txn> = serde_json::from_str(&text)
                        .map_err(|e| format!("parse Elle Txn JSON: {e}"))?;
                    *exit = report_elle(&txns, level)?;
                    Ok(())
                }
                other => Err(format!("unknown check-history mode `{other}` (use linearizability or elle)")),
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn probe_args(extra: &[&str]) -> ProbeArgs {
        let mut argv = vec![
            "seedbox-search",
            "plain",
            "project",
            "--engine",
            "engine",
            "--runtime",
            "runtime.tar.gz",
            "--cache",
            "cache",
        ];
        argv.extend_from_slice(extra);
        match Cli::try_parse_from(argv).expect("arguments parse").command {
            Command::Plain(args) => args,
            _ => panic!("expected the plain subcommand"),
        }
    }

    #[test]
    fn oracles_needing_a_clean_control_are_refused_where_none_is_measured() {
        for flag in ["--check-idle", "--check-storms", "--check-all-oracles"] {
            let err = probe_args(&[flag])
                .to_config("plain", false)
                .expect_err(flag);
            assert!(err.contains("clean control run"), "{flag}: {err}");
        }
        // A threshold on its own enables the same check, so it is refused too.
        let err = probe_args(&["--idle-threshold", "0.9"])
            .to_config("plain", false)
            .expect_err("threshold");
        assert!(err.contains("clean control run"), "{err}");

        // The service-health oracle needs no control run and must take effect.
        let cfg = probe_args(&["--check-service-health"])
            .to_config("plain", false)
            .expect("accepted");
        assert!(cfg.judging.oracles.check_service_health);
        assert!(!cfg.judging.oracles.needs_baseline());
    }

    fn oracle_args(extra: &[&str]) -> OracleArgs {
        probe_args(extra).oracles
    }

    #[test]
    fn oracle_tuning_that_cannot_reach_a_check_is_refused() {
        let hunt_support = |skip_preflight: bool| OracleSupport {
            command: "hunt",
            control: if skip_preflight {
                ControlRun::Skipped
            } else {
                ControlRun::Measured
            },
            run_wide: true,
            default_all: false,
        };
        let check_oracles = || OracleSupport {
            command: "check-oracles",
            control: ControlRun::Measured,
            run_wide: false,
            default_all: true,
        };

        // A campaign with no clean control cannot run the checks that compare
        // against one.
        let err = oracle_args(&["--check-idle"])
            .resolve(hunt_support(true))
            .expect_err("skipped preflight");
        assert!(err.contains("--skip-preflight"), "{err}");
        assert!(oracle_args(&["--check-idle"])
            .resolve(hunt_support(false))
            .is_ok());

        // Quiet-window tuning with no quiet check enabled.
        for flag in [["--quiet-window-ms", "2000"], ["--quiet-drain-ms", "100"]] {
            let err = oracle_args(&flag)
                .resolve(hunt_support(false))
                .expect_err(flag[0]);
            assert!(err.contains(flag[0]), "{err}");
        }
        let tuned = oracle_args(&[
            "--check-idle",
            "--quiet-window-ms",
            "2000",
            "--quiet-drain-ms",
            "100",
        ])
        .resolve(hunt_support(false))
        .expect("accepted with a quiet check");
        assert_eq!(tuned.quiet_window, Duration::from_millis(2_000));
        assert_eq!(tuned.quiet_drain_grace, Duration::from_millis(100));

        // The packet ceiling belongs to the storm check; the busy check never
        // reads it, so idle alone does not make it effective.
        let err = oracle_args(&["--check-idle", "--quiet-max-pps", "10"])
            .resolve(hunt_support(false))
            .expect_err("packet ceiling with no storm check");
        assert!(err.contains("--check-storms"), "{err}");
        let stormy = oracle_args(&["--check-storms", "--quiet-max-pps", "10"])
            .resolve(hunt_support(false))
            .expect("accepted with the storm check");
        assert_eq!(stormy.quiet_max_packets_per_sec, 10.0);
        assert_eq!(stormy.storm_multiplier, Some(DEFAULT_STORM_MULTIPLIER));
        assert_eq!(stormy.idle_threshold, None);

        // check-oracles applies the absolute ceiling, not the multiplier.
        let err = oracle_args(&["--storm-multiplier", "2"])
            .resolve(check_oracles())
            .expect_err("multiplier on check-oracles");
        assert!(err.contains("--quiet-max-pps"), "{err}");

        // Enabling the default set keeps an explicitly requested window.
        let cfg = oracle_args(&["--quiet-window-ms", "2000"])
            .resolve(check_oracles())
            .expect("default set with explicit tuning");
        assert_eq!(cfg.quiet_window, Duration::from_millis(2_000));
        assert_eq!(cfg.idle_threshold, Some(DEFAULT_IDLE_THRESHOLD));
        let cfg = oracle_args(&["--check-all-oracles", "--idle-threshold", "0.8"])
            .resolve(hunt_support(false))
            .expect("explicit threshold with the whole set");
        assert_eq!(cfg.idle_threshold, Some(0.8));
    }

    #[test]
    fn oracle_thresholds_outside_their_domain_are_refused() {
        let support = || OracleSupport {
            command: "hunt",
            control: ControlRun::Measured,
            run_wide: true,
            default_all: false,
        };
        // A negative value is a clap usage error before it gets here.
        for value in ["NaN", "inf", "0", "2"] {
            let err = oracle_args(&["--idle-threshold", value])
                .resolve(support())
                .expect_err(value);
            assert!(err.contains("--idle-threshold"), "{value}: {err}");
        }
        for value in ["NaN", "inf", "0"] {
            let err = oracle_args(&["--storm-multiplier", value])
                .resolve(support())
                .expect_err(value);
            assert!(err.contains("--storm-multiplier"), "{value}: {err}");
        }
        let err = oracle_args(&["--check-storms", "--quiet-max-pps", "NaN"])
            .resolve(support())
            .expect_err("NaN rate");
        assert!(err.contains("--quiet-max-pps"), "{err}");
        let err = oracle_args(&["--check-idle", "--quiet-window-ms", "0"])
            .resolve(support())
            .expect_err("empty window");
        assert!(err.contains("--quiet-window-ms"), "{err}");

        // The values that are in their domain still pass.
        let cfg = oracle_args(&[
            "--idle-threshold",
            "1",
            "--storm-multiplier",
            "0.5",
            "--quiet-max-pps",
            "0",
            "--quiet-window-ms",
            "1",
        ])
        .resolve(support())
        .expect("accepted");
        assert_eq!(cfg.idle_threshold, Some(1.0));
        assert_eq!(cfg.storm_multiplier, Some(0.5));
    }

    #[test]
    fn chain_carries_every_probe_argument_including_the_oracles() {
        let scout = probe_args(&["--check-service-health", "--finish-break", "done"])
            .to_config("chain", false)
            .expect("accepted");
        let cfg = chain_config(scout.clone(), 6, 4, Duration::from_millis(3_000));
        assert_eq!(cfg.judging, scout.judging);
        assert!(cfg.judging.oracles.check_service_health);
        assert_eq!(cfg.judging.finish_break.as_deref(), Some("done"));
        assert_eq!(cfg.stage2_probes, scout.max_probes);
        assert_eq!(cfg.recovery_window, Duration::from_millis(3_000));
    }

    #[test]
    fn a_replay_that_could_not_measure_says_so() {
        assert_eq!(unmeasured_line(false, None), None);
        let line = unmeasured_line(false, Some("m2 never reported ready")).unwrap();
        assert!(line.contains("m2 never reported ready"), "{line}");
        assert!(line.contains("does not show the finding is gone"), "{line}");
        let line = unmeasured_line(true, Some("m2 never reported ready")).unwrap();
        assert!(!line.contains("does not show"), "{line}");
    }

    #[test]
    fn check_history_verdicts_get_distinct_exit_codes() {
        let op = |id: usize, call_ns: u64, ret_ns: u64, op: linearizability::RegOp| {
            linearizability::HistoryOp {
                id,
                client: 1,
                key: "k".into(),
                call_ns,
                ret_ns,
                op,
            }
        };
        let clean = vec![
            op(
                1,
                0,
                10,
                linearizability::RegOp::Write {
                    value: "1".into(),
                    indeterminate: false,
                },
            ),
            op(
                2,
                11,
                20,
                linearizability::RegOp::Read {
                    observed: Some("1".into()),
                },
            ),
        ];
        assert_eq!(
            report_linearizability(clean.len(), &linearizability::check_history(&clean)).unwrap(),
            EXIT_OK
        );

        let stale = vec![
            op(
                1,
                0,
                10,
                linearizability::RegOp::Write {
                    value: "1".into(),
                    indeterminate: false,
                },
            ),
            op(2, 11, 20, linearizability::RegOp::Read { observed: None }),
        ];
        assert_eq!(
            report_linearizability(stale.len(), &linearizability::check_history(&stale)).unwrap(),
            EXIT_VIOLATION
        );

        // An empty history is "nothing checked", never a pass.
        assert_eq!(
            report_linearizability(0, &linearizability::check_history(&[])).unwrap(),
            EXIT_INDETERMINATE
        );
        // Neither is a search that ran out of budget.
        assert_eq!(
            report_linearizability(
                12,
                &linearizability::Verdict::Indeterminate {
                    detail: "search budget exhausted".into()
                }
            )
            .unwrap(),
            EXIT_INDETERMINATE
        );
    }

    #[test]
    fn elle_verdicts_get_distinct_exit_codes() {
        let level = elle::IsolationLevel::Serializable;
        assert_eq!(report_elle(&[], level).unwrap(), EXIT_INDETERMINATE);

        let clean = vec![
            elle::Txn {
                id: 1,
                committed: true,
                indeterminate: false,
                ops: vec![elle::ListOp::Append {
                    key: "x".into(),
                    value: 1,
                }],
            },
            elle::Txn {
                id: 2,
                committed: true,
                indeterminate: false,
                ops: vec![elle::ListOp::Read {
                    key: "x".into(),
                    values: vec![1],
                }],
            },
        ];
        assert_eq!(report_elle(&clean, level).unwrap(), EXIT_OK);

        let aborted_read = vec![
            elle::Txn {
                id: 1,
                committed: false,
                indeterminate: false,
                ops: vec![elle::ListOp::Append {
                    key: "x".into(),
                    value: 1,
                }],
            },
            elle::Txn {
                id: 2,
                committed: true,
                indeterminate: false,
                ops: vec![elle::ListOp::Read {
                    key: "x".into(),
                    values: vec![1],
                }],
            },
        ];
        assert_eq!(report_elle(&aborted_read, level).unwrap(), EXIT_VIOLATION);
    }
    #[test]
    fn the_cache_location_is_explicit_and_never_a_shared_tmp_path() {
        let explicit = cache_directory(
            Some(PathBuf::from("/w/cache")),
            Some(PathBuf::from("/x")),
            Some(PathBuf::from("/h")),
        )
        .unwrap();
        assert_eq!(explicit, PathBuf::from("/w/cache"));
        assert_eq!(
            cache_directory(None, Some(PathBuf::from("/x")), Some(PathBuf::from("/h"))).unwrap(),
            PathBuf::from("/x/seedbox-search")
        );
        assert_eq!(
            cache_directory(None, None, Some(PathBuf::from("/h"))).unwrap(),
            PathBuf::from("/h/.cache/seedbox-search")
        );
        let err = cache_directory(None, None, None).unwrap_err();
        assert!(err.contains("--cache"), "{err}");

        // An empty or relative XDG value names a directory under whatever the
        // working directory happens to be, so it is not a cache location.
        assert_eq!(
            cache_directory(None, Some(PathBuf::from("")), Some(PathBuf::from("/h"))).unwrap(),
            PathBuf::from("/h/.cache/seedbox-search")
        );
        assert_eq!(
            cache_directory(
                None,
                Some(PathBuf::from("relative/cache")),
                Some(PathBuf::from("/h"))
            )
            .unwrap(),
            PathBuf::from("/h/.cache/seedbox-search")
        );
        let err = cache_directory(None, Some(PathBuf::from("")), Some(PathBuf::from("home")))
            .unwrap_err();
        assert!(err.contains("absolute"), "{err}");
        // An explicit --cache is the user's own choice, relative or not.
        assert_eq!(
            cache_directory(Some(PathBuf::from("cache")), None, None).unwrap(),
            PathBuf::from("cache")
        );
    }

    #[test]
    fn hunt_ablation_cli_flags_parse_with_expected_defaults_and_overrides() {
        let default_hunt = Cli::try_parse_from([
            "seedbox-search",
            "hunt",
            "proj",
            "--engine",
            "bin",
            "--runtime",
            "rt.tar.gz",
        ])
        .unwrap();
        match default_hunt.command {
            Command::Hunt {
                max_faults_per_step,
                stop_on_first_failure,
                no_auto_shrink,
                sync_epoch_probes,
                ..
            } => {
                assert_eq!(max_faults_per_step, 2);
                assert!(!stop_on_first_failure);
                assert!(!no_auto_shrink);
                assert_eq!(sync_epoch_probes, 4);
            }
            _ => panic!("expected Command::Hunt"),
        }

        let ablation_hunt = Cli::try_parse_from([
            "seedbox-search",
            "hunt",
            "proj",
            "--engine",
            "bin",
            "--runtime",
            "rt.tar.gz",
            "--arms",
            "explore,explore-pc-bandit",
            "--faults",
            "none",
            "--seeds",
            "1..4",
            "--max-faults-per-step",
            "1",
            "--stop-on-first-failure",
            "--no-auto-shrink",
        ])
        .unwrap();
        match ablation_hunt.command {
            Command::Hunt {
                arms,
                faults,
                max_faults_per_step,
                stop_on_first_failure,
                no_auto_shrink,
                ..
            } => {
                assert_eq!(
                    HuntArm::parse_list(&arms).unwrap(),
                    vec![HuntArm::Explore, HuntArm::ExplorePcBandit]
                );
                assert_eq!(FaultKind::parse_list(&faults).unwrap(), Vec::new());
                assert_eq!(max_faults_per_step, 1);
                assert!(stop_on_first_failure);
                assert!(no_auto_shrink);
            }
            _ => panic!("expected Command::Hunt"),
        }
    }

    #[test]
    fn zero_checkpoint_interval_is_refused_before_preparation() {
        for subcmd in [
            "plain",
            "scout",
            "reallocate",
            "chain",
            "atlas",
            "hunt",
            "crash-sweep",
        ] {
            let cli = Cli::try_parse_from([
                "seedbox-search",
                subcmd,
                "nonexistent-project",
                "--engine",
                "engine",
                "--runtime",
                "runtime.tar.gz",
                "--cache",
                "cache",
                "--checkpoint-interval-ms",
                "0",
            ])
            .unwrap();
            let mut exit = EXIT_OK;
            let err = run(cli.command, &mut exit).expect_err(subcmd);
            assert!(
                err.contains("--checkpoint-interval-ms"),
                "{subcmd}: unexpected error: {err}"
            );
        }

        let bisect_cli = Cli::try_parse_from([
            "seedbox-search",
            "bisect",
            "nonexistent-project",
            "--engine",
            "engine",
            "--runtime",
            "runtime.tar.gz",
            "--cache",
            "cache",
            "--repro",
            "nonexistent-repro.json",
            "--checkpoint-interval-ms",
            "0",
        ])
        .unwrap();
        let mut exit = EXIT_OK;
        let err = run(bisect_cli.command, &mut exit).expect_err("bisect");
        assert!(
            err.contains("--checkpoint-interval-ms"),
            "bisect: unexpected error: {err}"
        );
    }

    #[test]
    fn atlas_cli_flags_parse_with_defaults_and_validate_bounds() {
        let cli = Cli::try_parse_from([
            "seedbox-search",
            "atlas",
            "proj",
            "--engine",
            "bin",
            "--runtime",
            "rt.tar.gz",
            "--cache",
            "cache",
        ])
        .unwrap();
        match cli.command {
            Command::Atlas {
                args,
                max_depth,
                max_trajectories,
            } => {
                assert_eq!(max_depth, 3);
                assert_eq!(max_trajectories, 8);
                let scout = args.to_config("atlas", false).unwrap();
                let cfg = atlas_config(scout.clone(), max_depth, max_trajectories).unwrap();
                assert_eq!(cfg.max_depth, 3);
                assert_eq!(cfg.max_trajectories, 8);
                assert_eq!(cfg.judging, scout.judging);
                assert!(atlas_config(scout.clone(), 0, 8).is_err());
                assert!(atlas_config(scout, 3, 0).is_err());
            }
            _ => panic!("expected Command::Atlas"),
        }

        let bad_sync = Cli::try_parse_from([
            "seedbox-search",
            "hunt",
            "nonexistent-project",
            "--engine",
            "bin",
            "--runtime",
            "rt.tar.gz",
            "--cache",
            "cache",
            "--arms",
            "atlas-portfolio",
            "--sync-epoch-probes",
            "0",
        ])
        .unwrap();
        let mut exit = EXIT_OK;
        let err = run(bad_sync.command, &mut exit).expect_err("sync_epoch_probes=0");
        assert!(err.contains("--sync-epoch-probes"), "{err}");
    }
}
