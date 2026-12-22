use clap::{Args, Parser, Subcommand};
use seedbox_search::{
    bisect::Window,
    oracles::{elle, linearizability},
    repro::SweepParam,
    runner::{
        bench_rewind, bisect_project_reproducer, replay_project_reproducer,
        shrink_project_reproducer, sweep_project_reproducer, verify_fix_reproducer,
        ColdReplayResult, FixVerdict, ProjectInputs, SweepPoint,
    },
    shrink::ShrinkReport,
    triage_failure, Failure,
};
use std::{io::Write, path::PathBuf, process::ExitCode, time::Duration};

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
#[command(name = "seedbox-search")]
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
        Command::Replay {
            common,
            repro,
            dump_logs,
            until_ms,
        } => replay_project_reproducer(&common.inputs()?, &repro, dump_logs.as_deref(), until_ms)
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
        } => bisect_project_reproducer(
            &common.inputs()?,
            &repro,
            Duration::from_millis(resolution_ms),
            Duration::from_millis(checkpoint_interval_ms),
            max_steps,
        )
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
}
