//! General-purpose opt-in Seedbox runtime oracles.
//!
//! Unlike application-specific oracles (linearizability, Elle isolation, or
//! domain checks inside the oracle binary), these checks operate purely on
//! deterministic Driver/Trace observations and work across any target system:
//!
//! 1. **Silent Service Health (`check_service_health`)**: catches non-oracle
//!    services exiting non-zero without a requested shutdown, or emitting
//!    high-signal panic/assertion/sanitizer lines — even when a quorum masks
//!    the crash and the application oracle still exits 0.
//! 2. **Idle / Busy-Spin (`idle_threshold`)**: looks for a service that keeps
//!    running when it should be parked, during a post-drain quiet window
//!    (pausing the oracle so client load stops) and run-wide against the clean
//!    preflight control. Legitimately heavily loaded servers pass because they
//!    park once client traffic pauses.
//! 3. **Network Storm (`storm_multiplier` / `quiet_max_packets_per_sec`)**:
//!    catches packet amplification storms relative to the clean preflight
//!    baseline and sustained packet floods during quiet windows.
//!
//! # What "busy" measures
//!
//! The busy signal is the Driver's per-machine `active_cpu_ns`, which is the
//! **machine (simulated) time a run advanced** that machine, with only the sleep
//! gap of a run blocked on its timed inbox excluded. It is not a CPU
//! utilization measurement: a guest blocked on a non-timed wakeup still has its
//! whole idle window counted. That is why every busy verdict also requires
//! slice saturations (`per_machine_boundary_hits`), which only accumulate when
//! a machine actually used up an execution slice, and why the reported figure
//! is named `busy_pct` rather than a CPU percentage.
//!
//! Both halves of each comparison are taken over the post-`ready` window. Each
//! side subtracts its **own** `ready` mark: a [`CleanBaseline`] records the
//! control's counters at `ready` and at the end of its run and contributes only
//! the rates to compare against, while the run being judged carries its own
//! [`ReadyMark`] and is measured from there.

use crate::{add_duration, collect_diagnostics, Failure, FailureKind, Observation, World};
use seedbox_branch::{Branch, Entry, Input, Run, Stop};
use seedbox_driver::driver::{Action, InputKey, MachineId, Target, Transition, WorldFootprint};
use seedbox_machine::machine::Timestamp;
use serde::{Deserialize, Serialize};
use std::{collections::BTreeSet, time::Duration};

/// Default drain grace period after pausing the oracle before measuring quiet
/// CPU and packet rates (gives heavily loaded servers / storage flushes time
/// to finish in-flight work and park).
pub const DEFAULT_QUIET_DRAIN_GRACE_MS: u64 = 500;
/// Default quiet measurement window after `quiet_drain_grace`.
pub const DEFAULT_QUIET_WINDOW_MS: u64 = 500;
/// Default maximum fraction of a quiet window a service may stay busy.
pub const DEFAULT_IDLE_THRESHOLD: f64 = 0.50;
/// Slice saturations per second of quiet window required before the
/// quiet-window check calls a service busy. Without this a machine that merely
/// had its clock advanced (see the module docs) would look like a spinner.
pub const QUIET_MIN_SATURATIONS_PER_SEC: u64 = 40;
/// Minimum slice saturations since `ready` before the run-wide check applies.
pub const RUN_MIN_SATURATIONS: u64 = 20;
/// Minimum busy time since `ready` before the run-wide check applies.
pub const RUN_MIN_BUSY_NS: u64 = 500_000_000;
/// Minimum measurable window since `ready` for the run-wide check.
pub const RUN_MIN_WINDOW_NS: u64 = 100_000_000;
/// How many times its clean busy fraction a service has to exceed before the
/// run-wide check calls it a blowup.
pub const RUN_BUSY_BLOWUP_FACTOR: f64 = 5.0;
/// Clean busy fraction at or above which the run-wide check cannot fire at all:
/// `RUN_BUSY_BLOWUP_FACTOR` times it is a whole window, so a service that is
/// already that busy when nothing is wrong has no headroom for a blowup to
/// stand out. Its idle behaviour is checked by the quiet window instead.
pub const RUN_MAX_CLEAN_BUSY_FRACTION: f64 = 1.0 / RUN_BUSY_BLOWUP_FACTOR;
/// Default packet amplification multiplier over clean preflight baseline.
pub const DEFAULT_STORM_MULTIPLIER: f64 = 5.0;
/// Default maximum allowed packet rate per service during a quiet window (pkt/s).
pub const DEFAULT_QUIET_MAX_PACKETS_PER_SEC: f64 = 200.0;

/// Configuration for optional general-purpose Seedbox runtime oracles.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct GeneralOracleConfig {
    /// Fail if any non-oracle service exits non-zero without a requested
    /// shutdown or logs a panic/assertion/sanitizer error.
    #[serde(default)]
    pub check_service_health: bool,
    /// If `Some(frac)` (in `(0.0, 1.0]`), fail if any live non-oracle service
    /// stays busy for `frac` or more of a quiet window, or blows up run-wide
    /// from a low clean baseline. See the module docs for what "busy" measures.
    #[serde(default)]
    pub idle_threshold: Option<f64>,
    /// Grace window after pausing the oracle before measuring idle CPU / quiet
    /// network traffic.
    #[serde(default = "default_drain_grace")]
    pub quiet_drain_grace: Duration,
    /// Duration of the quiet measurement window.
    #[serde(default = "default_quiet_window")]
    pub quiet_window: Duration,
    /// If `Some(mult)`, fail if total or per-service packets exceed `mult×` the
    /// clean preflight baseline (with floors) or if a service exceeds
    /// `quiet_max_packets_per_sec` during a quiet window.
    #[serde(default)]
    pub storm_multiplier: Option<f64>,
    /// Maximum allowed packet rate per service machine during a quiet window.
    #[serde(default = "default_quiet_max_pps")]
    pub quiet_max_packets_per_sec: f64,
}

fn default_drain_grace() -> Duration {
    Duration::from_millis(DEFAULT_QUIET_DRAIN_GRACE_MS)
}

fn default_quiet_window() -> Duration {
    Duration::from_millis(DEFAULT_QUIET_WINDOW_MS)
}

fn default_quiet_max_pps() -> f64 {
    DEFAULT_QUIET_MAX_PACKETS_PER_SEC
}

impl Default for GeneralOracleConfig {
    fn default() -> Self {
        Self {
            check_service_health: false,
            idle_threshold: None,
            quiet_drain_grace: default_drain_grace(),
            quiet_window: default_quiet_window(),
            storm_multiplier: None,
            quiet_max_packets_per_sec: default_quiet_max_pps(),
        }
    }
}

impl GeneralOracleConfig {
    /// Enable all three general-purpose oracles with calibrated defaults.
    pub fn all() -> Self {
        Self {
            check_service_health: true,
            idle_threshold: Some(DEFAULT_IDLE_THRESHOLD),
            quiet_drain_grace: default_drain_grace(),
            quiet_window: default_quiet_window(),
            storm_multiplier: Some(DEFAULT_STORM_MULTIPLIER),
            quiet_max_packets_per_sec: default_quiet_max_pps(),
        }
    }

    pub fn any_enabled(&self) -> bool {
        self.check_service_health || self.needs_baseline()
    }

    /// Whether the quiet-window busy comparison is enabled.
    pub fn checks_quiet_busy(&self) -> bool {
        self.idle_threshold.is_some()
    }

    /// Whether the quiet-window packet ceiling is enabled. It belongs to the
    /// storm check: the busy check never reads `quiet_max_packets_per_sec`.
    pub fn checks_quiet_packets(&self) -> bool {
        self.storm_multiplier.is_some()
    }

    /// Whether the run-wide busy comparison against the clean control is
    /// enabled.
    pub fn checks_run_wide_busy(&self) -> bool {
        self.idle_threshold.is_some()
    }

    /// Whether the run-wide packet comparison against the clean control is
    /// enabled.
    pub fn checks_run_wide_storm(&self) -> bool {
        self.storm_multiplier.is_some()
    }

    /// Whether an enabled check needs a quiet window measured for it.
    ///
    /// Each of the two tunable checks has a quiet half and a run-wide half, so
    /// this and [`Self::needs_baseline`] currently come out the same; they are
    /// written as what they each ask because they answer different questions,
    /// and a check with only one half would separate them.
    pub fn needs_quiet_probe(&self) -> bool {
        self.checks_quiet_busy() || self.checks_quiet_packets()
    }

    /// Whether an enabled check compares against a clean control run. Such a
    /// check can only run where a [`CleanBaseline`] is measured (`hunt`'s
    /// preflight or `check-oracles`).
    pub fn needs_baseline(&self) -> bool {
        self.checks_run_wide_busy() || self.checks_run_wide_storm()
    }
}

/// Per-machine Driver counters read from one [`WorldFootprint`]. All three are
/// cumulative since boot, so a post-`ready` measurement subtracts an earlier
/// mark from a later one.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MachineCounters {
    pub sent: Vec<u64>,
    /// Driver `active_cpu_ns`: machine time advanced (see the module docs).
    pub busy_ns: Vec<u64>,
    /// Execution slices the machine used up.
    pub saturations: Vec<u64>,
}

impl MachineCounters {
    pub fn from_footprint(fp: &WorldFootprint) -> Self {
        Self {
            sent: fp.per_machine_sent.clone(),
            busy_ns: fp.per_machine_active_cpu_ns.clone(),
            saturations: fp.per_machine_boundary_hits.clone(),
        }
    }

    fn get(values: &[u64], idx: usize) -> u64 {
        values.get(idx).copied().unwrap_or(0)
    }
}

/// One evaluated run's own `ready` mark: when its services were all ready, and
/// its Driver counters at that moment.
///
/// Every post-`ready` measurement subtracts the mark of the run being measured.
/// Subtracting the clean control's instead charged one run's boot to another: a
/// service that was busy during its own boot looked like it had spun for the
/// whole window, and a slower boot could satisfy the saturation requirement on
/// its own.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadyMark {
    pub at_ns: u64,
    pub counters: MachineCounters,
}

impl ReadyMark {
    pub fn from_footprint(fp: &WorldFootprint, at: Timestamp) -> Self {
        Self {
            at_ns: at.as_nanos(),
            counters: MachineCounters::from_footprint(fp),
        }
    }

    /// Take the mark of `run` where it stands.
    pub fn capture<M: World>(run: &mut Run<M>) -> Result<Self, seedbox_branch::Error<M::Error>> {
        let at = run.now();
        let fp = run.barrier(|b| b.world_footprint())?;
        Ok(Self::from_footprint(&fp, at))
    }
}

/// Resource footprint measured during a clean 0-fault preflight control run,
/// used to calibrate storm and busy-blowup thresholds without false positives
/// on legitimately heavily loaded applications.
///
/// Counters are kept both at `ready` and at the end of the control run so every
/// comparison is over the post-`ready` window on both sides.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CleanBaseline {
    /// Absolute simulated time the clean control reached `ready`.
    pub ready_at_ns: u64,
    /// Simulated time from `ready` to the end of the clean control run.
    pub duration_ns: u64,
    /// Packets the service machines sent after `ready`.
    pub total_service_sent: u64,
    pub per_machine_names: Vec<String>,
    pub at_ready: MachineCounters,
    pub at_finish: MachineCounters,
}

impl CleanBaseline {
    /// Build a baseline from the footprints taken at `ready` and at the end of
    /// a clean control run.
    pub fn measure(
        ready: &WorldFootprint,
        ready_at: Timestamp,
        finish: &WorldFootprint,
        finished_at: Timestamp,
    ) -> Self {
        let at_ready = MachineCounters::from_footprint(ready);
        let at_finish = MachineCounters::from_footprint(finish);
        let total_service_sent: u64 = (0..at_finish.sent.len())
            .filter(|&idx| idx != MachineId::ORACLE.index())
            .fold(0u64, |acc, idx| {
                acc.saturating_add(
                    MachineCounters::get(&at_finish.sent, idx)
                        .saturating_sub(MachineCounters::get(&at_ready.sent, idx)),
                )
            });
        Self {
            ready_at_ns: ready_at.as_nanos(),
            duration_ns: finished_at
                .as_nanos()
                .saturating_sub(ready_at.as_nanos())
                .max(1),
            total_service_sent,
            per_machine_names: finish.per_machine_names.clone(),
            at_ready,
            at_finish,
        }
    }

    /// The index this control knew `name` by, if it knew it at all.
    ///
    /// Comparisons resolve by name: a candidate project can list its services
    /// in another order, or add one, and comparing position for position then
    /// charges a spinning database the clean fraction of an API server.
    pub fn index_of(&self, name: &str) -> Option<usize> {
        self.per_machine_names.iter().position(|n| n == name)
    }

    /// Machine `idx`'s busy time after `ready` during the clean control run.
    pub fn busy_ns_since_ready(&self, idx: usize) -> u64 {
        MachineCounters::get(&self.at_finish.busy_ns, idx)
            .saturating_sub(MachineCounters::get(&self.at_ready.busy_ns, idx))
    }

    /// Fraction of the clean control's post-`ready` window machine `idx` was busy.
    pub fn busy_fraction(&self, idx: usize) -> f64 {
        self.busy_ns_since_ready(idx) as f64 / self.duration_ns.max(1) as f64
    }

    /// Packets machine `idx` sent after `ready` during the clean control run.
    pub fn sent_since_ready(&self, idx: usize) -> u64 {
        MachineCounters::get(&self.at_finish.sent, idx)
            .saturating_sub(MachineCounters::get(&self.at_ready.sent, idx))
    }
}

/// Per-service observational measurements captured during a quiet window.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ServiceQuietStats {
    pub machine: String,
    /// Machine time the service advanced during the window.
    pub busy_ns: u64,
    /// `busy_ns` as a fraction of the window.
    pub busy_fraction: f64,
    /// Execution slices the service used up during the window.
    pub saturations: u64,
    pub sent_packets: u64,
    pub packets_per_sec: f64,
    pub exited: bool,
}

/// Summary of a quiet-window quiescence probe.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct QuietWindowReport {
    pub paused_at_ns: u64,
    pub measured_start_ns: u64,
    pub measured_end_ns: u64,
    pub services: Vec<ServiceQuietStats>,
    pub failure_detail: Option<String>,
}

fn machine_label(fp: &WorldFootprint, idx: usize) -> String {
    fp.per_machine_names
        .get(idx)
        .filter(|s| !s.is_empty())
        .cloned()
        .unwrap_or_else(|| format!("m{idx}"))
}

/// High-signal crash/panic markers in service stdout/stderr. Deliberately
/// excludes routine `ERROR`/`WARN` lines (like transient connection refused)
/// so healthy services under partitions/crashes never false-positive.
pub fn is_fatal_service_log(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    lower.contains("panicked at")
        || lower.contains("panic: ")
        || lower.contains("fatal runtime error")
        || lower.contains("fatal error: runtime")
        || lower.contains("assertion failed")
        || lower.contains("assertion `")
        || lower.contains("addresssanitizer")
        || lower.contains("undefinedbehaviorsanitizer")
        || lower.contains("threadsanitizer")
        || lower.contains("segmentation fault")
        || lower.contains("sigsegv")
        || lower.contains("sigabrt")
        || lower.contains("double free")
        || lower.contains("abort trap")
}

/// Why a service that logged fatal `line` is unhealthy. The line is kept
/// whole: findings are compared with its numbers normalized away, and cutting
/// it first would cut two runs' lines at different words.
pub(crate) fn fatal_log_reason(line: &str) -> String {
    format!("fatal log: {line}")
}

/// Check a run's [`Trace`](seedbox_branch::Trace) for silent non-oracle service
/// failures: unexpected non-zero exits (without a requested shutdown) or fatal
/// panic/assertion/sanitizer output.
pub fn check_service_health<M: World>(run: &mut Run<M>) -> Option<Failure> {
    check_all_service_health(run).into_iter().next()
}

/// Like [`check_service_health`], collecting all distinct silent service
/// failures across non-oracle machines, deduplicated by triage signature.
pub fn check_all_service_health<M: World>(run: &mut Run<M>) -> Vec<Failure> {
    let mut shutdown_requested: BTreeSet<(usize, u64)> = BTreeSet::new();
    let names: Vec<String> = run
        .barrier(|b| b.world_footprint())
        .map(|fp| fp.per_machine_names)
        .unwrap_or_default();

    let name_of = |m: MachineId| -> String {
        names
            .get(m.index())
            .filter(|s| !s.is_empty())
            .cloned()
            .unwrap_or_else(|| format!("m{}", m.index()))
    };

    let mut out = Vec::new();
    let mut seen_sigs: BTreeSet<String> = BTreeSet::new();
    let mut cached_diag: Option<crate::Diagnostics> = None;

    for record in run.trace().records() {
        let Some(machine) = record.machine else {
            continue;
        };
        if machine == MachineId::ORACLE {
            continue;
        }
        match &record.entry {
            Entry::Transition {
                change: Transition::ShutdownRequested,
                ..
            } => {
                shutdown_requested.insert((machine.index(), record.boot));
            }
            Entry::Exit { code } if *code != 0 => {
                if shutdown_requested.contains(&(machine.index(), record.boot)) {
                    continue;
                }
                let mname = name_of(machine);
                let diagnostics =
                    cached_diag.get_or_insert_with(|| collect_diagnostics(run.trace()));
                let reason = format!(
                    "unexpected exit code {code} on boot {} without requested shutdown",
                    record.boot
                );
                let failure = Failure {
                    at: record.at,
                    kind: FailureKind::ServiceUnhealthy {
                        machine: mname.clone(),
                        reason: reason.clone(),
                    },
                    program: run.program().clone(),
                    detail: format!("service `{mname}` unhealthy: {reason}"),
                    oracle_tail: diagnostics.oracle_tail.clone(),
                    service_alerts: diagnostics.service_alerts.clone(),
                    oracle_class: diagnostics.oracle_class.clone(),
                    observed: Observation::at(run.now()),
                };
                let sig = crate::triage_failure(&failure).signature;
                if seen_sigs.insert(sig) {
                    out.push(failure);
                }
            }
            Entry::Line { text, .. } => {
                let trimmed = text.trim();
                if !trimmed.is_empty() && is_fatal_service_log(trimmed) {
                    let mname = name_of(machine);
                    let diagnostics =
                        cached_diag.get_or_insert_with(|| collect_diagnostics(run.trace()));
                    let reason = fatal_log_reason(trimmed);
                    let snippet: String = reason.chars().take(170).collect();
                    let failure = Failure {
                        at: record.at,
                        kind: FailureKind::ServiceUnhealthy {
                            machine: mname.clone(),
                            reason,
                        },
                        program: run.program().clone(),
                        detail: format!("service `{mname}` unhealthy: {snippet}"),
                        oracle_tail: diagnostics.oracle_tail.clone(),
                        service_alerts: diagnostics.service_alerts.clone(),
                        oracle_class: diagnostics.oracle_class.clone(),
                        observed: Observation::at(run.now()),
                    };
                    let sig = crate::triage_failure(&failure).signature;
                    if seen_sigs.insert(sig) {
                        out.push(failure);
                    }
                }
            }
            _ => {}
        }
    }
    out
}

/// Evaluate all enabled run-wide general-purpose oracles on a completed (or
/// post-probe) [`Run`]. Zero extra simulation cost.
pub fn check_run_general_oracles<M: World>(
    run: &mut Run<M>,
    config: &GeneralOracleConfig,
    baseline: Option<&CleanBaseline>,
    ready: Option<&ReadyMark>,
) -> Result<(Option<Failure>, Coverage), seedbox_branch::Error<M::Error>> {
    let mut coverage = Coverage::default();
    if !config.any_enabled() {
        return Ok((None, coverage));
    }

    if config.check_service_health {
        if let Some(failure) = check_service_health(run) {
            return Ok((Some(failure), coverage));
        }
    }
    // A Driver that cannot answer is not a run that passed: swallowing this
    // made a broken world indistinguishable from a clean verdict. Every
    // enabled configuration asks, including one with no run-wide check.
    let fp = run.barrier(|b| b.world_footprint())?;
    if !config.needs_baseline() {
        return Ok((None, coverage));
    }
    let (Some(base), Some(ready)) = (baseline, ready) else {
        // Both remaining checks compare a run against a clean control over the
        // run's own post-`ready` window. Without either there is nothing to
        // compare, and nothing to compare it from — which is not the same as
        // nothing being wrong.
        coverage.missing = Some(if baseline.is_none() {
            "no clean control was measured, so the busy and storm checks had nothing to compare \
             against"
                .to_owned()
        } else {
            "this run never reported every service ready, so its post-ready window could not be \
             measured"
                .to_owned()
        });
        return Ok((None, coverage));
    };
    let verdict = run_wide_verdict(&fp, ready, base, run.now(), config);
    coverage.uncompared = verdict.uncompared;
    let Some((kind, detail)) = verdict.finding else {
        return Ok((None, coverage));
    };
    let diagnostics = collect_diagnostics(run.trace());
    Ok((
        Some(Failure {
            at: run.now(),
            kind,
            program: run.program().clone(),
            detail,
            oracle_tail: diagnostics.oracle_tail,
            service_alerts: diagnostics.service_alerts,
            oracle_class: diagnostics.oracle_class,
            observed: Observation::at(run.now()),
        }),
        coverage,
    ))
}

/// Like [`check_run_general_oracles`], collecting **all** distinct runtime
/// oracle findings on `run` (service health, storms, and busy blowups) without
/// stopping after the first finding.
pub fn check_all_run_general_oracles<M: World>(
    run: &mut Run<M>,
    config: &GeneralOracleConfig,
    baseline: Option<&CleanBaseline>,
    ready: Option<&ReadyMark>,
) -> Result<(Vec<Failure>, Coverage), seedbox_branch::Error<M::Error>> {
    let mut coverage = Coverage::default();
    if !config.any_enabled() {
        return Ok((Vec::new(), coverage));
    }

    let mut out = Vec::new();
    let mut seen_sigs: BTreeSet<String> = BTreeSet::new();
    if config.check_service_health {
        for f in check_all_service_health(run) {
            let sig = crate::triage_failure(&f).signature;
            if seen_sigs.insert(sig) {
                out.push(f);
            }
        }
    }

    let fp = match run.barrier(|b| b.world_footprint()) {
        Ok(fp) => fp,
        Err(err) if out.is_empty() => return Err(err),
        Err(_) => return Ok((out, coverage)),
    };
    if !config.needs_baseline() {
        return Ok((out, coverage));
    }
    let (Some(base), Some(ready)) = (baseline, ready) else {
        if out.is_empty() {
            coverage.missing = Some(if baseline.is_none() {
                "no clean control was measured, so the busy and storm checks had nothing to compare \
                 against"
                    .to_owned()
            } else {
                "this run never reported every service ready, so its post-ready window could not be \
                 measured"
                    .to_owned()
            });
        }
        return Ok((out, coverage));
    };

    let mut uncompared = Vec::new();
    let findings = run_wide_findings(&fp, ready, base, run.now(), config, &mut uncompared);
    if out.is_empty() {
        coverage.uncompared = uncompared;
    }
    if !findings.is_empty() {
        let diagnostics = collect_diagnostics(run.trace());
        let now = run.now();
        let program = run.program().clone();
        for (kind, detail) in findings {
            let failure = Failure {
                at: now,
                kind,
                program: program.clone(),
                detail,
                oracle_tail: diagnostics.oracle_tail.clone(),
                service_alerts: diagnostics.service_alerts.clone(),
                oracle_class: diagnostics.oracle_class.clone(),
                observed: Observation::at(now),
            };
            let sig = crate::triage_failure(&failure).signature;
            if seen_sigs.insert(sig) {
                out.push(failure);
            }
        }
    }
    Ok((out, coverage))
}

/// What the run-wide checks concluded, and what they could not compare.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct RunWideVerdict {
    /// The finding, where one of the checks fired.
    pub finding: Option<(FailureKind, String)>,
    /// Services the clean control had no counterpart for, so nothing was
    /// compared for them. A campaign whose candidate project runs a service the
    /// control never did has no clean rate to judge it against, and guessing one
    /// positionally is how the wrong service gets excluded.
    pub uncompared: Vec<String>,
}

/// Decide the run-wide checks from one footprint, the judged run's **own**
/// `ready` mark, and the clean control's rates.
///
/// Pure, so the comparison can be exercised without a world: the arithmetic
/// here is where a run's own boot gets charged to it or not.
pub fn run_wide_verdict(
    fp: &WorldFootprint,
    ready: &ReadyMark,
    base: &CleanBaseline,
    now: Timestamp,
    config: &GeneralOracleConfig,
) -> RunWideVerdict {
    let mut uncompared = Vec::new();
    let finding = run_wide_finding(fp, ready, base, now, config, &mut uncompared);
    RunWideVerdict {
        finding,
        uncompared,
    }
}

fn run_wide_finding(
    fp: &WorldFootprint,
    ready: &ReadyMark,
    base: &CleanBaseline,
    now: Timestamp,
    config: &GeneralOracleConfig,
    uncompared: &mut Vec<String>,
) -> Option<(FailureKind, String)> {
    run_wide_findings(fp, ready, base, now, config, uncompared)
        .into_iter()
        .next()
}

fn run_wide_findings(
    fp: &WorldFootprint,
    ready: &ReadyMark,
    base: &CleanBaseline,
    now: Timestamp,
    config: &GeneralOracleConfig,
    uncompared: &mut Vec<String>,
) -> Vec<(FailureKind, String)> {
    let mut findings = Vec::new();
    let run_ns = now.as_nanos().max(1);
    let since_ready_ns = run_ns.saturating_sub(ready.at_ns);

    // Preflight-calibrated run-wide network storm check. Each side counts only
    // what was sent after its own `ready`, over its own window.
    if let Some(mult) = config.storm_multiplier {
        let window_ns = since_ready_ns.max(1);
        if mult > 0.0 {
            let duration_scale = (window_ns as f64 / base.duration_ns.max(1) as f64).max(1.0);
            let total_sent: u64 = (0..fp.per_machine_sent.len())
                .filter(|&idx| idx != MachineId::ORACLE.index())
                .fold(0u64, |acc, idx| {
                    acc.saturating_add(sent_since_ready(fp, ready, idx))
                });
            let total_limit = storm_limit(base.total_service_sent, 200, mult, duration_scale);
            if total_sent > total_limit {
                let rate = total_sent as f64 / (window_ns as f64 / 1e9);
                findings.push((
                    FailureKind::NetworkStorm {
                        machine: "cluster".into(),
                        packets: total_sent,
                        baseline_packets: base.total_service_sent,
                        rate_per_sec: rate.round() as u64,
                    },
                    format!(
                        "cluster network storm: {total_sent} service packets ({rate:.0} pkt/s) exceeded {mult:.1}x baseline {} (limit {total_limit})",
                        base.total_service_sent
                    ),
                ));
            }

            for idx in 0..fp.per_machine_sent.len() {
                if idx == MachineId::ORACLE.index() {
                    continue;
                }
                let mname = machine_label(fp, idx);
                let Some(base_idx) = base.index_of(&mname) else {
                    if !uncompared.contains(&mname) {
                        uncompared.push(mname);
                    }
                    continue;
                };
                let sent = sent_since_ready(fp, ready, idx);
                let base_sent = base.sent_since_ready(base_idx);
                let limit = storm_limit(base_sent, 100, mult, duration_scale);
                if sent > limit {
                    let rate = sent as f64 / (window_ns as f64 / 1e9);
                    findings.push((
                        FailureKind::NetworkStorm {
                            machine: mname.clone(),
                            packets: sent,
                            baseline_packets: base_sent,
                            rate_per_sec: rate.round() as u64,
                        },
                        format!(
                            "network storm on `{mname}`: {sent} packets ({rate:.0} pkt/s) exceeded {mult:.1}x baseline {base_sent} (limit {limit})"
                        ),
                    ));
                }
            }
        }
    }

    // Preflight-calibrated run-wide busy blowup check. Only flags a service that
    // was quiet in the clean control and then stayed busy for at least
    // `max(threshold, RUN_BUSY_BLOWUP_FACTOR x clean)` of its own post-`ready`
    // window, with real slice saturations behind it. Legitimately busy apps
    // never trip this; their idle behaviour is verified by `probe_quiet_window`.
    if let Some(thresh) = config.idle_threshold {
        if thresh > 0.0 && since_ready_ns >= RUN_MIN_WINDOW_NS {
            for idx in 0..fp.per_machine_active_cpu_ns.len() {
                if idx == MachineId::ORACLE.index() {
                    continue;
                }
                let mname = machine_label(fp, idx);
                let Some(base_idx) = base.index_of(&mname) else {
                    if !uncompared.contains(&mname) {
                        uncompared.push(mname);
                    }
                    continue;
                };
                let busy_ns = busy_ns_since_ready(fp, ready, idx);
                let saturations = MachineCounters::get(&fp.per_machine_boundary_hits, idx)
                    .saturating_sub(MachineCounters::get(&ready.counters.saturations, idx));
                let Some(busy_pct) = busy_blowup_pct(
                    busy_ns,
                    saturations,
                    since_ready_ns,
                    base.busy_fraction(base_idx),
                    thresh,
                ) else {
                    continue;
                };
                let window_ms = since_ready_ns / 1_000_000;
                findings.push((
                    FailureKind::BusySpin {
                        machine: mname.clone(),
                        busy_pct,
                        window_ms,
                    },
                    format!(
                        "busy blowup on `{mname}`: busy {busy_pct}% of the {window_ms}ms since ready ({saturations} slice saturations, clean baseline {:.1}%)",
                        base.busy_fraction(base_idx) * 100.0
                    ),
                ));
            }
        }
    }

    findings
}

/// Packet ceiling for one post-`ready` window: `mult` times what the clean
/// control sent (never below `floor`), scaled up for a longer window, so what is compared is a rate.
fn storm_limit(baseline_sent: u64, floor: u64, mult: f64, duration_scale: f64) -> u64 {
    (baseline_sent.max(floor) as f64 * mult * duration_scale).ceil() as u64
}

/// How busy a service was over its own post-`ready` window, as a percentage,
/// when every gate of the run-wide busy check is met.
///
/// The gates: enough busy time and enough slice saturations to be a real
/// measurement, and a clean control quiet enough for a blowup to show.
fn busy_blowup_pct(
    busy_ns: u64,
    saturations: u64,
    window_ns: u64,
    clean_fraction: f64,
    thresh: f64,
) -> Option<u32> {
    if busy_ns < RUN_MIN_BUSY_NS
        || saturations < RUN_MIN_SATURATIONS
        || window_ns < RUN_MIN_WINDOW_NS
        || clean_fraction >= RUN_MAX_CLEAN_BUSY_FRACTION
    {
        return None;
    }
    let busy_fraction = busy_ns as f64 / window_ns as f64;
    let trigger = thresh.max(clean_fraction * RUN_BUSY_BLOWUP_FACTOR);
    (busy_fraction >= trigger).then(|| (busy_fraction * 100.0).round() as u32)
}

/// Machine `idx`'s busy time in `fp` counted from this run's own `ready` mark.
fn busy_ns_since_ready(fp: &WorldFootprint, ready: &ReadyMark, idx: usize) -> u64 {
    MachineCounters::get(&fp.per_machine_active_cpu_ns, idx)
        .saturating_sub(MachineCounters::get(&ready.counters.busy_ns, idx))
}

/// Packets machine `idx` sent in `fp`, counted from this run's own `ready` mark.
fn sent_since_ready(fp: &WorldFootprint, ready: &ReadyMark, idx: usize) -> u64 {
    MachineCounters::get(&fp.per_machine_sent, idx)
        .saturating_sub(MachineCounters::get(&ready.counters.sent, idx))
}

/// Advance `run` from its current position (`ready_at`) up to `max_until`,
/// capturing a CoW [`Branch`] suitable for [`probe_quiet_window`].
///
/// - When `explicit_offset` is `Some(dur)`, captures a single checkpoint at
///   `ready_at + dur` (if the oracle has not finished) before advancing to
///   `max_until`.
/// - When `explicit_offset` is `None`, advances in adaptive strides (`250ms`
///   for the first `1s`, `500ms` up to `5s`, `1000ms` thereafter) and keeps
///   only the latest live checkpoint. This automatically probes the
///   post-warmup, late-workload state regardless of how long startup takes,
///   while keeping retained snapshot memory O(1).
pub fn advance_capturing_quiet_branch<M: World<Error: std::fmt::Display>>(
    run: &mut Run<M>,
    ready_at: Timestamp,
    max_until: Timestamp,
    explicit_offset: Option<Duration>,
) -> Result<Option<Branch<M::Snapshot>>, String> {
    if let Some(offset) = explicit_offset {
        let warm_at = add_duration(ready_at, offset).min(max_until);
        let _ = run
            .advance(warm_at)
            .map_err(|e| format!("quiet warm advance: {e}"))?;
        let branch = if run.finished().is_none() {
            Some(run.save().map_err(|e| format!("quiet checkpoint: {e}"))?)
        } else {
            None
        };
        if run.finished().is_none() && run.now() < max_until {
            let _ = run
                .advance(max_until)
                .map_err(|e| format!("advance: {e}"))?;
        }
        return Ok(branch);
    }

    let mut prev: Option<Branch<M::Snapshot>> = None;
    let mut latest: Option<Branch<M::Snapshot>> = None;
    let mut elapsed_ms: u64 = 0;
    while run.finished().is_none() && run.now() < max_until {
        let stride_ms = if elapsed_ms < 1_000 {
            250
        } else if elapsed_ms < 5_000 {
            500
        } else {
            1_000
        };
        elapsed_ms = elapsed_ms.saturating_add(stride_ms);
        let next = add_duration(ready_at, Duration::from_millis(elapsed_ms)).min(max_until);
        let _ = run.advance(next).map_err(|e| format!("advance: {e}"))?;
        if run.finished().is_none() {
            // Keep only the two most recent snapshots so worker memory stays O(1).
            drop(prev.take());
            prev = latest.take();
            latest = Some(
                run.save()
                    .map_err(|e| format!("quiet rolling checkpoint: {e}"))?,
            );
        }
    }

    // If the latest checkpoint landed right next to oracle exit (< 100ms),
    // prefer `prev` so `Action::Pause(oracle)` cannot race with an already-
    // exiting oracle during the quiet drain window.
    let finished_ns = run.now().as_nanos();
    let chosen = match (prev, latest) {
        (Some(p), Some(l))
            if run.finished().is_some()
                && finished_ns.saturating_sub(l.at().as_nanos()) < 100_000_000 =>
        {
            drop(l);
            Some(p)
        }
        (p, Some(l)) => {
            drop(p);
            Some(l)
        }
        (Some(p), None) => Some(p),
        (None, None) => None,
    };
    Ok(chosen)
}

/// Run a deterministic quiet-window quiescence probe on `run` (typically a
/// forked branch restored from a checkpoint while services are running):
///
/// 1. Schedules `Action::Pause(oracle)` at `run.now()` so client load stops.
/// 2. Advances `config.quiet_drain_grace` so legitimately heavily-loaded
///    servers finish any in-flight requests and park.
/// 3. Snapshots [`WorldFootprint`], advances `config.quiet_window`, and
///    snapshots again to measure how much of the window each service stayed
///    busy (with slice saturations) and its quiet packet rate.
///
/// Returns `(report, Option<Failure>)`. The returned `Failure` carries the
/// exact `Program` (including the `Pause(oracle)` input) so it replays from
/// cold boot.
pub fn probe_quiet_window<M: World<Error: std::fmt::Display>>(
    run: &mut Run<M>,
    config: &GeneralOracleConfig,
) -> Result<(QuietWindowReport, Option<Failure>), String> {
    let paused_at = run.now();
    // Drop any future scheduled faults beyond the quiet probe start.
    let key = InputKey::new("oracle-quiet-pause").map_err(|e| format!("quiet key: {e}"))?;
    run.replace_pending(vec![Input::action(
        paused_at,
        key,
        Action::Pause(Target::Machine(MachineId::ORACLE)),
    )])
    .map_err(|e| format!("schedule quiet pause: {e}"))?;

    let drain_end = add_duration(paused_at, config.quiet_drain_grace);
    if matches!(
        run.advance(drain_end)
            .map_err(|e| format!("quiet drain advance: {e}"))?,
        Stop::Finished(_)
    ) {
        return Ok((
            QuietWindowReport {
                paused_at_ns: paused_at.as_nanos(),
                measured_start_ns: run.now().as_nanos(),
                measured_end_ns: run.now().as_nanos(),
                services: Vec::new(),
                failure_detail: None,
            },
            if config.check_service_health {
                check_service_health(run)
            } else {
                None
            },
        ));
    }

    let t_before = run.now();
    let fp_before = run
        .barrier(|b| b.world_footprint())
        .map_err(|e| format!("quiet before footprint: {e}"))?;

    let quiet_end = add_duration(t_before, config.quiet_window);
    let _ = run
        .advance(quiet_end)
        .map_err(|e| format!("quiet window advance: {e}"))?;

    let t_after = run.now();
    let fp_after = run
        .barrier(|b| b.world_footprint())
        .map_err(|e| format!("quiet after footprint: {e}"))?;

    let elapsed_ns = t_after
        .as_nanos()
        .saturating_sub(t_before.as_nanos())
        .max(1);
    let elapsed_s = elapsed_ns as f64 / 1e9;
    let window_ms = elapsed_ns / 1_000_000;
    let min_saturations = (QUIET_MIN_SATURATIONS_PER_SEC.saturating_mul(window_ms) / 1_000).max(4);

    let mut services = Vec::new();
    let mut failure: Option<Failure> = if config.check_service_health {
        check_service_health(run)
    } else {
        None
    };

    let n = fp_after
        .per_machine_active_cpu_ns
        .len()
        .max(fp_after.per_machine_sent.len());

    for idx in 0..n {
        if idx == MachineId::ORACLE.index() {
            continue;
        }
        let mname = machine_label(&fp_after, idx);
        let exited = fp_after
            .per_machine_exited
            .get(idx)
            .copied()
            .unwrap_or(false);
        let cpu_before = fp_before
            .per_machine_active_cpu_ns
            .get(idx)
            .copied()
            .unwrap_or(0);
        let cpu_after = fp_after
            .per_machine_active_cpu_ns
            .get(idx)
            .copied()
            .unwrap_or(0);
        let delta_busy = cpu_after.saturating_sub(cpu_before);
        let busy_fraction = (delta_busy as f64 / elapsed_ns as f64).min(1.0);

        let bh_before = fp_before
            .per_machine_boundary_hits
            .get(idx)
            .copied()
            .unwrap_or(0);
        let bh_after = fp_after
            .per_machine_boundary_hits
            .get(idx)
            .copied()
            .unwrap_or(0);
        let saturations = bh_after.saturating_sub(bh_before);

        let sent_before = fp_before.per_machine_sent.get(idx).copied().unwrap_or(0);
        let sent_after = fp_after.per_machine_sent.get(idx).copied().unwrap_or(0);
        let delta_sent = sent_after.saturating_sub(sent_before);
        let pps = delta_sent as f64 / elapsed_s;

        services.push(ServiceQuietStats {
            machine: mname.clone(),
            busy_ns: delta_busy,
            busy_fraction,
            saturations,
            sent_packets: delta_sent,
            packets_per_sec: pps,
            exited,
        });

        if failure.is_none() && !exited {
            if let Some(max_busy) = config.idle_threshold {
                // Slice saturations are required as well: machine time alone
                // advances for a machine merely blocked on a non-timed wakeup.
                // At or above, as the run-wide comparison reads it: an
                // --idle-threshold of 1 means a service busy for the whole
                // window, not a threshold nothing can reach.
                if busy_fraction >= max_busy && saturations >= min_saturations {
                    let busy_pct = (busy_fraction * 100.0).round() as u32;
                    let diagnostics = collect_diagnostics(run.trace());
                    failure = Some(Failure {
                        at: t_after,
                        kind: FailureKind::BusySpin {
                            machine: mname.clone(),
                            busy_pct,
                            window_ms,
                        },
                        program: run.program().clone(),
                        detail: format!(
                            "busy-spin on `{mname}`: busy {busy_pct}% of a {window_ms}ms quiet window ({saturations} slice saturations, threshold {:.0}% and {min_saturations} saturations)",
                            max_busy * 100.0
                        ),
                        oracle_tail: diagnostics.oracle_tail,
                        service_alerts: diagnostics.service_alerts,
                        oracle_class: diagnostics.oracle_class,
                        observed: Observation::at(run.now()),
                    });
                }
            }
            if failure.is_none()
                && config.storm_multiplier.is_some()
                && pps > config.quiet_max_packets_per_sec
            {
                let diagnostics = collect_diagnostics(run.trace());
                failure = Some(Failure {
                    at: t_after,
                    kind: FailureKind::NetworkStorm {
                        machine: mname.clone(),
                        packets: delta_sent,
                        baseline_packets: 0,
                        rate_per_sec: pps.round() as u64,
                    },
                    program: run.program().clone(),
                    detail: format!(
                        "quiet-window network storm on `{mname}`: {delta_sent} packets ({pps:.0} pkt/s) over {window_ms}ms with oracle paused (limit {:.0} pkt/s)",
                        config.quiet_max_packets_per_sec
                    ),
                    oracle_tail: diagnostics.oracle_tail,
                    service_alerts: diagnostics.service_alerts,
                    oracle_class: diagnostics.oracle_class,
                    observed: Observation::at(run.now()),
                });
            }
        }
    }

    let report = QuietWindowReport {
        paused_at_ns: paused_at.as_nanos(),
        measured_start_ns: t_before.as_nanos(),
        measured_end_ns: t_after.as_nanos(),
        services,
        failure_detail: failure.as_ref().map(|f| f.detail.clone()),
    };
    Ok((report, failure))
}

/// What an evaluation of a run could and could not measure.
///
/// A check that was asked for and could not be made is not a check that passed,
/// so every tool carries this to its verdict rather than reading a missing
/// measurement as a clean run.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Coverage {
    /// Why a required measurement could not be made at all.
    pub missing: Option<String>,
    /// Services a required comparison had no counterpart for in the clean
    /// control, so nothing was compared for them.
    pub uncompared: Vec<String>,
}

impl Coverage {
    /// Every measurement the enabled checks needed was made.
    pub fn complete(&self) -> bool {
        self.missing.is_none() && self.uncompared.is_empty()
    }

    /// One line naming what was not measured, if anything.
    pub fn gap(&self) -> Option<String> {
        if let Some(missing) = &self.missing {
            return Some(missing.clone());
        }
        if self.uncompared.is_empty() {
            return None;
        }
        Some(format!(
            "the clean control ran no service named {}, so nothing was compared for it",
            self.uncompared.join(", ")
        ))
    }
}

/// Why a requested quiet-window measurement is incomplete, if it is.
///
/// A quiet check that measured nothing has cleared nothing: the window has to
/// have been measured for as long as it asked for, over at least one service
/// that was still running. Both commands that take a quiet probe ask this, so
/// neither can accept a measurement the other would refuse.
pub fn quiet_measurement_gap(
    config: &GeneralOracleConfig,
    report: Option<&QuietWindowReport>,
) -> Option<String> {
    if !config.needs_quiet_probe() {
        return None;
    }
    let Some(report) = report else {
        return Some(
            "no quiet window could be measured: the workload finished before a branch could be \
             forked with the oracle paused"
                .to_owned(),
        );
    };
    let measured_ns = report
        .measured_end_ns
        .saturating_sub(report.measured_start_ns);
    let asked_ns = u64::try_from(config.quiet_window.as_nanos()).unwrap_or(u64::MAX);
    if measured_ns < asked_ns {
        return Some(format!(
            "the quiet window measured {measured_ns}ns of the {asked_ns}ns it asked for: the \
             workload finished inside it"
        ));
    }
    if !report.services.iter().any(|s| !s.exited) {
        return Some(
            "every service had exited before the quiet window was measured, so none of them was \
             checked"
                .to_owned(),
        );
    }
    None
}

/// Evaluate a [`Run`] for both standard oracle/property failures and optional
/// general-purpose runtime oracles.
pub fn detect_failure_with_oracles<M: World>(
    run: &mut Run<M>,
    oracles: &GeneralOracleConfig,
    baseline: Option<&CleanBaseline>,
    ready: Option<&ReadyMark>,
) -> Result<(Option<Failure>, Coverage), seedbox_branch::Error<M::Error>> {
    match crate::detect_failure(run) {
        // A failure the oracle or a property already decided needs no
        // measurement behind it.
        Some(failure) => Ok((Some(failure), Coverage::default())),
        None => check_run_general_oracles(run, oracles, baseline, ready),
    }
}

/// Evaluate a [`Run`] for **all** distinct failures across standard properties,
/// oracle exit/tags, and enabled general-purpose runtime oracles, deduplicated
/// by triage signature.
///
/// Preserves [`detect_failure_with_oracles`]'s ordering (index 0 matches) and
/// coverage semantics while ensuring a known or earlier bug never masks a
/// second distinct bug that also triggered on the same trace.
pub fn detect_all_failures_with_oracles<M: World>(
    run: &mut Run<M>,
    oracles: &GeneralOracleConfig,
    baseline: Option<&CleanBaseline>,
    ready: Option<&ReadyMark>,
) -> Result<(Vec<Failure>, Coverage), seedbox_branch::Error<M::Error>> {
    let mut failures = crate::detect_all_failures(run);
    let had_standard = !failures.is_empty();
    if !oracles.any_enabled() {
        return Ok((failures, Coverage::default()));
    }
    let (oracle_failures, oracle_coverage) =
        match check_all_run_general_oracles(run, oracles, baseline, ready) {
            Ok(v) => v,
            Err(_) if had_standard => (Vec::new(), Coverage::default()),
            Err(e) => return Err(e),
        };
    let mut seen_sigs: BTreeSet<String> = failures
        .iter()
        .map(|f| crate::triage_failure(f).signature)
        .collect();
    for f in oracle_failures {
        let sig = crate::triage_failure(&f).signature;
        if seen_sigs.insert(sig) {
            failures.push(f);
        }
    }
    let coverage = if had_standard {
        Coverage::default()
    } else {
        oracle_coverage
    };
    Ok((failures, coverage))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fatal_service_log_matches_panics_not_routine_errors() {
        assert!(is_fatal_service_log(
            "thread 'main' panicked at src/main.rs:42:5:"
        ));
        assert!(is_fatal_service_log(
            "panic: runtime error: index out of range"
        ));
        assert!(is_fatal_service_log("assertion `left == right` failed"));
        assert!(is_fatal_service_log(
            "ERROR: AddressSanitizer: heap-use-after-free"
        ));
        assert!(is_fatal_service_log("Segmentation fault (core dumped)"));

        // Normal transient distributed-systems errors must NOT trip the oracle.
        assert!(!is_fatal_service_log(
            "ERROR failed to connect to peer voter2: connection refused"
        ));
        assert!(!is_fatal_service_log(
            "WARN election timeout, starting new term 4"
        ));
        assert!(!is_fatal_service_log("INFO compacted 12000 keys in 45ms"));
    }

    #[test]
    fn default_config_is_opt_in_and_all_enables_three_oracles() {
        let def = GeneralOracleConfig::default();
        assert!(!def.any_enabled());
        assert!(!def.needs_quiet_probe());

        let all = GeneralOracleConfig::all();
        assert!(all.any_enabled());
        assert!(all.needs_quiet_probe());
        assert!(all.check_service_health);
        assert_eq!(all.idle_threshold, Some(DEFAULT_IDLE_THRESHOLD));
        assert_eq!(all.storm_multiplier, Some(DEFAULT_STORM_MULTIPLIER));
        assert!(all.needs_baseline());
        assert!(!GeneralOracleConfig {
            check_service_health: true,
            ..GeneralOracleConfig::default()
        }
        .needs_baseline());
    }

    /// Counters at the end of one run, plus that run's own `ready` mark.
    fn run_counters(
        ready: (u64, u64, u64),
        finish: (u64, u64, u64),
        ready_at_ns: u64,
    ) -> (WorldFootprint, ReadyMark) {
        let fp = WorldFootprint {
            per_machine_names: vec!["oracle".into(), "n1".into()],
            per_machine_sent: vec![0, finish.0],
            per_machine_active_cpu_ns: vec![0, finish.1],
            per_machine_boundary_hits: vec![0, finish.2],
            ..WorldFootprint::default()
        };
        let mark = ReadyMark {
            at_ns: ready_at_ns,
            counters: MachineCounters {
                sent: vec![0, ready.0],
                busy_ns: vec![0, ready.1],
                saturations: vec![0, ready.2],
            },
        };
        (fp, mark)
    }

    /// A clean control ready at 1s that ran 2s after that, sending 100 packets
    /// and staying busy 100ms (5%) on `n1`.
    fn clean_control() -> CleanBaseline {
        let (fp, mark) = run_counters(
            (40, 100_000_000, 120),
            (140, 200_000_000, 130),
            1_000_000_000,
        );
        CleanBaseline {
            ready_at_ns: mark.at_ns,
            duration_ns: 2_000_000_000,
            total_service_sent: 100,
            per_machine_names: fp.per_machine_names.clone(),
            at_ready: mark.counters,
            at_finish: MachineCounters::from_footprint(&fp),
        }
    }

    #[test]
    fn a_run_is_measured_from_its_own_ready_mark() {
        let base = clean_control();
        let config = GeneralOracleConfig {
            idle_threshold: Some(0.50),
            ..GeneralOracleConfig::default()
        };
        let now = Timestamp::from_nanos(2_000_000_000);

        // This attempt spent 750ms of its own boot busy and 50ms of the second
        // after it was ready. Charging it the control's boot instead of its own
        // turns that into 700ms over a 1s window: a false blowup.
        let (busy_boot, busy_boot_ready) = run_counters(
            (40, 750_000_000, 400),
            (140, 800_000_000, 410),
            1_000_000_000,
        );
        assert_eq!(
            run_wide_verdict(&busy_boot, &busy_boot_ready, &base, now, &config).finding,
            None
        );
        let control_mark = ReadyMark {
            at_ns: base.ready_at_ns,
            counters: base.at_ready.clone(),
        };
        assert!(
            run_wide_verdict(&busy_boot, &control_mark, &base, now, &config)
                .finding
                .is_some(),
            "this is the false positive another run's boot counters produce"
        );

        // A service that really does spin for 900ms of its own post-ready
        // second, with slices to show for it, is still reported.
        let (spinner, spinner_ready) = run_counters(
            (40, 100_000_000, 100),
            (140, 1_000_000_000, 400),
            1_000_000_000,
        );
        match run_wide_verdict(&spinner, &spinner_ready, &base, now, &config).finding {
            Some((
                FailureKind::BusySpin {
                    machine, busy_pct, ..
                },
                _,
            )) => {
                assert_eq!(machine, "n1");
                assert_eq!(busy_pct, 90);
            }
            other => panic!("expected a busy blowup on n1, got {other:?}"),
        }
    }

    #[test]
    fn a_service_the_control_never_ran_is_not_compared_positionally() {
        let base = clean_control();
        let config = GeneralOracleConfig {
            idle_threshold: Some(0.50),
            ..GeneralOracleConfig::default()
        };
        let now = Timestamp::from_nanos(2_000_000_000);

        // The control knew `n1` at index 1. A candidate that put another
        // service there would inherit `n1`'s clean fraction: the comparison
        // resolves by name instead, and says what it could not compare.
        let (mut fp, ready) = run_counters(
            (40, 100_000_000, 100),
            (140, 1_000_000_000, 400),
            1_000_000_000,
        );
        fp.per_machine_names = vec!["oracle".into(), "api".into()];
        let verdict = run_wide_verdict(&fp, &ready, &base, now, &config);
        assert_eq!(verdict.finding, None);
        assert_eq!(verdict.uncompared, vec!["api".to_owned()]);

        // Renaming it back to what the control knew compares it again.
        fp.per_machine_names = vec!["oracle".into(), "n1".into()];
        let verdict = run_wide_verdict(&fp, &ready, &base, now, &config);
        assert!(verdict.uncompared.is_empty());
        assert!(matches!(
            verdict.finding,
            Some((FailureKind::BusySpin { .. }, _))
        ));

        // The same holds for the packet comparison.
        let storm_config = GeneralOracleConfig {
            storm_multiplier: Some(5.0),
            ..GeneralOracleConfig::default()
        };
        let (mut storm, storm_ready) = run_counters((40, 0, 0), (940, 0, 0), 1_000_000_000);
        storm.per_machine_names = vec!["oracle".into(), "api".into()];
        let verdict = run_wide_verdict(&storm, &storm_ready, &base, now, &storm_config);
        assert_eq!(verdict.uncompared, vec!["api".to_owned()]);
    }

    #[test]
    fn the_busy_check_needs_real_time_real_slices_and_a_quiet_control() {
        // 900ms busy over a 1s window with 300 saturations and a 5% control.
        assert_eq!(
            busy_blowup_pct(900_000_000, 300, 1_000_000_000, 0.05, 0.5),
            Some(90)
        );
        // Not enough busy time to measure.
        assert_eq!(
            busy_blowup_pct(400_000_000, 300, 1_000_000_000, 0.05, 0.5),
            None
        );
        // Machine time without slice saturations is a machine being advanced,
        // not a machine spinning.
        assert_eq!(
            busy_blowup_pct(900_000_000, 19, 1_000_000_000, 0.05, 0.5),
            None
        );
        // Too short a window to divide by.
        assert_eq!(
            busy_blowup_pct(900_000_000, 300, 50_000_000, 0.05, 0.5),
            None
        );
        // A control already this busy has no headroom, and the eligibility
        // limit is exactly where the blowup factor can still be reached: even a
        // service busy for the whole window is excluded at the limit, which is
        // what makes the limit the limit.
        assert_eq!(
            busy_blowup_pct(
                1_000_000_000,
                300,
                1_000_000_000,
                RUN_MAX_CLEAN_BUSY_FRACTION,
                0.5
            ),
            None
        );
        assert_eq!(
            busy_blowup_pct(
                1_000_000_000,
                300,
                1_000_000_000,
                RUN_MAX_CLEAN_BUSY_FRACTION - 0.001,
                0.5
            ),
            Some(100)
        );
        // Just inside the eligibility limit, five times the control is what
        // has to be beaten, not the threshold.
        assert_eq!(
            busy_blowup_pct(900_000_000, 300, 1_000_000_000, 0.19, 0.5),
            None
        );
        assert_eq!(
            busy_blowup_pct(960_000_000, 300, 1_000_000_000, 0.19, 0.5),
            Some(96)
        );
        assert_eq!(
            busy_blowup_pct(900_000_000, 300, 1_000_000_000, 0.05, 0.5),
            Some(90)
        );
        // Below the threshold and below five times the control: not a blowup.
        assert_eq!(
            busy_blowup_pct(600_000_000, 300, 1_000_000_000, 0.05, 0.95),
            None
        );
    }

    #[test]
    fn a_storm_is_measured_against_the_controls_rate_with_a_floor() {
        let base = clean_control();
        let config = GeneralOracleConfig {
            storm_multiplier: Some(5.0),
            ..GeneralOracleConfig::default()
        };
        let now = Timestamp::from_nanos(3_000_000_000);

        // The cluster floor is 200 packets, so 1000 is the ceiling here. This
        // run's own boot sent a different number from the control's, which is
        // exactly what has to be subtracted: 400 sent after its own ready
        // passes, 1200 does not.
        let (quiet, quiet_ready) = run_counters((500, 0, 0), (900, 0, 0), 1_000_000_000);
        assert_eq!(
            run_wide_verdict(&quiet, &quiet_ready, &base, now, &config).finding,
            None
        );
        let (storm, storm_ready) = run_counters((500, 0, 0), (1_700, 0, 0), 1_000_000_000);
        match run_wide_verdict(&storm, &storm_ready, &base, now, &config).finding {
            Some((
                FailureKind::NetworkStorm {
                    machine,
                    packets,
                    baseline_packets,
                    ..
                },
                _,
            )) => {
                assert_eq!(machine, "cluster");
                assert_eq!(packets, 1_200, "counted from this run's own ready mark");
                assert_eq!(baseline_packets, 100);
            }
            other => panic!("expected a cluster storm, got {other:?}"),
        }
        assert_eq!(storm_limit(100, 200, 5.0, 1.0), 1_000);
        assert_eq!(storm_limit(0, 100, 5.0, 1.0), 500);
        assert_eq!(storm_limit(100, 100, 5.0, 2.0), 1_000);
    }

    /// A fault that stalls the workload keeps a run going long after the
    /// control had finished. Sending at the control's own rate is no storm,
    /// however long it lasts.
    #[test]
    fn a_long_run_at_the_controls_rate_is_not_a_storm() {
        let mut base = clean_control();
        base.at_finish.sent = vec![0, 40 + 1_000];
        base.total_service_sent = 1_000;
        let config = GeneralOracleConfig {
            storm_multiplier: Some(5.0),
            ..GeneralOracleConfig::default()
        };
        // The control sent 500 packets a second for 2s. This is 30s after ready.
        let now = Timestamp::from_nanos(31_000_000_000);
        let (steady, ready) = run_counters((40, 0, 0), (40 + 15_000, 0, 0), 1_000_000_000);
        assert_eq!(
            run_wide_verdict(&steady, &ready, &base, now, &config).finding,
            None
        );
        let (storm, ready) = run_counters((40, 0, 0), (40 + 90_000, 0, 0), 1_000_000_000);
        assert!(matches!(
            run_wide_verdict(&storm, &ready, &base, now, &config).finding,
            Some((FailureKind::NetworkStorm { .. }, _))
        ));
    }

    #[test]
    fn baseline_counts_only_the_window_after_ready() {
        let ready = WorldFootprint {
            per_machine_names: vec!["oracle".into(), "n1".into()],
            per_machine_sent: vec![5, 40],
            per_machine_active_cpu_ns: vec![0, 900_000_000],
            per_machine_boundary_hits: vec![0, 120],
            ..WorldFootprint::default()
        };
        let finish = WorldFootprint {
            per_machine_sent: vec![9, 140],
            per_machine_active_cpu_ns: vec![0, 1_100_000_000],
            per_machine_boundary_hits: vec![0, 130],
            ..ready.clone()
        };
        let base = CleanBaseline::measure(
            &ready,
            Timestamp::from_nanos(1_000_000_000),
            &finish,
            Timestamp::from_nanos(3_000_000_000),
        );
        assert_eq!(base.duration_ns, 2_000_000_000);
        // Boot busy time (900ms) is charged to neither side of the comparison.
        assert_eq!(base.busy_ns_since_ready(1), 200_000_000);
        assert!((base.busy_fraction(1) - 0.1).abs() < 1e-9);
        assert_eq!(base.sent_since_ready(1), 100);
        assert_eq!(base.total_service_sent, 100);
    }

    #[test]
    fn clean_baseline_and_run_wide_verdict_saturate_large_packet_totals() {
        let ready = WorldFootprint {
            per_machine_names: vec!["oracle".into(), "n1".into(), "n2".into()],
            per_machine_sent: vec![0, 0, 0],
            per_machine_active_cpu_ns: vec![0, 0, 0],
            per_machine_boundary_hits: vec![0, 0, 0],
            ..WorldFootprint::default()
        };
        let finish = WorldFootprint {
            per_machine_sent: vec![0, u64::MAX, 10],
            ..ready.clone()
        };
        let base = CleanBaseline::measure(
            &ready,
            Timestamp::from_nanos(0),
            &finish,
            Timestamp::from_nanos(1_000_000_000),
        );
        assert_eq!(base.total_service_sent, u64::MAX);
        let rmark = ReadyMark::from_footprint(&ready, Timestamp::from_nanos(0));
        let verdict = run_wide_verdict(
            &finish,
            &rmark,
            &base,
            Timestamp::from_nanos(1_000_000_000),
            &GeneralOracleConfig::all(),
        );
        assert!(verdict.finding.is_none());
    }
}
