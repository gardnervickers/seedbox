//! Deterministic fault exploration over [`seedbox_branch`].
//!
//! Observation, causal analysis, and fault generation:
//!
//! - [`signals`]: purely observational novelty and interesting-event detection
//!   from [`seedbox_branch::Trace`] and [`seedbox_driver::driver::WorldView`].
//! - [`faults`]: paired fault span generation with unique keys and handles.
//! - [`symmetry`]: dynamic FlyMC/DistFuzz behavioral orbit symmetry reduction.
//! - [`causal`]: blackbox `FrameFact` happens-before graph, causal anchoring,
//!   and two-stage dead-window / no-op pruning.
//!
//! Pure deterministic search core & effort curriculum:
//!
//! - [`effort`]: LLM-style effort presets (`low`, `medium`, `high`, `max`) and
//!   prefix-consistent progressive-wave escalation curriculum.
//! - [`archive`]: Go-Explore 6-tuple symmetry-canonical residual cell archive.
//! - [`hier_ts`]: 3-level discounted Gaussian conjugate Deep-Hierarchy Thompson
//!   Sampling + Sherman-Morrison Bayesian Ridge for multi-fault credit.
//! - [`timing_gp`]: 2D log-space R2 QMC + Matérn-5/2 GP Thompson sampling.
//! - [`knowledge`]: step-windowed clean-spine baseline, counterfactual novelty,
//!   and Igor-aware global soft bug-signature tabu.
//! - [`wave`]: passive deterministic `CampaignPlanner` (`plan_wave` /
//!   `commit_wave`) with WU-UCT and Autofz round meta-scheduling.
//!
//! Search emitters & campaign runner:
//!
//! - [`causal_tree`]: unified State-Abstracted Causal-PUCT Tree Search
//!   (subsuming `scout`, `reallocate`, `chain`, and `explore`).
//! - [`plain`]: unguided uniform random baseline / hedge emitter.
//! - [`crash_sweep`]: epoch-driven pre-`Flush` crash-disk sweeper with
//!   zero-boot disk-digest deduplication and I/O-triggered double-crash.
//! - [`hunt`]: wave-synchronized, worker-count-invariant multi-lane campaign
//!   runner with `--effort`, `--waves`, and anytime `--time-budget`.
//!
//! Judging a world and re-judging a saved one:
//!
//! - [`general_oracles`]: the opt-in runtime oracles — service health, busy
//!   spin and network storms — and the clean control they compare against.
//! - [`repro`]: the self-contained reproducer format and the `Judging` every
//!   arm and tool reaches a verdict through.
//! - [`shrink`]: automatic pair-aware delta debugging and duration tightening
//!   of failing [`seedbox_branch::Program`]s using in-place rewind.
//! - [`bisect`]: reverse-time search for the point of no return.
//! - [`runner`]: host runner connecting real prepared `seedbox.yaml` projects
//!   to in-place PV snapshot rewind, and every reproducer tool.

pub mod archive;
pub mod bisect;
pub mod causal;
pub mod causal_tree;
pub mod coverage;
pub mod crash_sweep;
pub mod effort;
pub(crate) mod events;
pub mod faults;
pub mod first_hit;
pub mod general_oracles;
pub mod hier_ts;
pub mod hunt;
pub mod knowledge;
pub mod links;
pub mod outcome;
pub mod plain;
pub mod repro;
pub mod runner;
pub mod search;
pub mod shrink;
pub mod signals;
pub mod symmetry;
pub mod timing_gp;
pub mod wave;

/// The evaluation plumbing the integration tests drive, which is crate-private
/// otherwise: a tool is reached through its project entry point in `runner`, and
/// only a test boots a world of its own.
#[cfg(any(test, feature = "test-support"))]
pub mod test_support {
    pub use crate::runner::world::{
        prepare_evaluation_plan, replay_in_world, sweep_in_world, verify_fix_in_worlds,
        BranchWorld, EvaluationPlan, SessionRef, SessionWorld,
    };
}

use seedbox_branch::{Entry, Error as BranchError, Program, Run, Stop, What};
use seedbox_driver::{
    driver::{Action, MachineId},
    pv::DeviceFault,
};
use seedbox_engine_protocol::control::DiskEffect;
use seedbox_machine::machine::{ExitReason, Machine, Timestamp};
use serde::{Deserialize, Serialize};
use std::time::Duration;

/// A machine a search can branch.
pub trait World:
    Machine<Context: 'static, Error: Send + 'static, Snapshot: Send> + Send + 'static
{
}
impl<M> World for M where
    M: Machine<Context: 'static, Error: Send + 'static, Snapshot: Send> + Send + 'static
{
}

/// Prefix [`seedbox_branch::Run::judge`] gives the inputs it schedules itself.
///
/// Those inputs belong to the judging, not to the finding: a reproducer saves
/// the program without them and re-invokes the judge instead, so both the file
/// and the shrinker filter on this.
pub const JUDGE_KEY_PREFIX: &str = "judge-";

/// Whether `input` is one the judge scheduled for itself.
pub fn is_judge_input(input: &seedbox_branch::Input) -> bool {
    input.key.as_str().starts_with(JUDGE_KEY_PREFIX)
}

/// Deterministic SplitMix64 PRNG for host-side search decisions.
#[derive(Clone, Debug)]
pub struct Rng(u64);

impl Rng {
    pub fn new(seed: u64) -> Self {
        Self(seed)
    }

    pub fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    pub fn range_usize(&mut self, upper: usize) -> usize {
        if upper <= 1 {
            return 0;
        }
        (self.next_u64() as usize) % upper
    }

    pub fn range_u64(&mut self, lo: u64, hi: u64) -> u64 {
        if hi <= lo {
            return lo;
        }
        let span = hi - lo;
        if span == u64::MAX {
            return self.next_u64();
        }
        lo + (self.next_u64() % (span + 1))
    }

    pub fn chance(&mut self, num: u64, den: u64) -> bool {
        den > 0 && (self.next_u64() % den) < num
    }

    /// Fisher-Yates.
    pub fn shuffle<T>(&mut self, items: &mut [T]) {
        for i in (1..items.len()).rev() {
            items.swap(i, self.range_usize(i + 1));
        }
    }
}

/// Classification of a failure observed on a [`Run`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum FailureKind {
    /// The oracle exited with a non-zero status code (excluding 3 = incomplete).
    OracleFailed { code: i32 },
    /// The oracle crashed or shut down unexpectedly.
    OracleExited(String),
    /// A guest property (`always` / `never`, OOM kill, or unallowed crash) was violated.
    PropertyViolated { property: String },
    /// A required guest property was never evaluated before completion.
    RequirementUnmet { property: String },
    /// General-purpose service health oracle: a non-oracle service exited
    /// non-zero without a requested shutdown or logged a fatal panic/assert.
    ServiceUnhealthy { machine: String, reason: String },
    /// General-purpose idle oracle: a live service kept running (machine time
    /// advanced with slices saturated, see [`general_oracles`]) through a quiet
    /// window, or far longer than the clean control did.
    BusySpin {
        machine: String,
        /// Percentage of the measured window the service stayed busy.
        busy_pct: u32,
        window_ms: u64,
    },
    /// General-purpose storm oracle: excessive network packet amplification or
    /// sustained packet flood during a quiet window.
    NetworkStorm {
        machine: String,
        packets: u64,
        baseline_packets: u64,
        rate_per_sec: u64,
    },
}

/// High-level triage classification of a discovered failure so campaigns can
/// separate genuine data/concurrency bugs from expected fail-stop on EIO.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FailureClass {
    /// Data loss, replica divergence, hash mismatch, stale/non-linearizable read, or integrity check failure.
    ConsistencyOrDataLoss,
    /// Guest `always`/`never` property violation or unallowed crash/OOM.
    PropertyViolation,
    /// General-purpose runtime oracle violation (silent follower crash/panic, busy-spin, or network storm).
    ResourceOrHealthAnomaly,
    /// Service crashed or failed to recover under zero-EIO faults (likely real concurrency/recovery bug).
    ZeroEioCrashOrUnavailable,
    /// Service fail-stopped after injected disk EIO (usually expected fail-stop behavior).
    ExpectedFailStopOnEio,
    /// Unclassified oracle failure.
    Other,
}

/// Normalized signature and classification for deduplicating failures across probes and lanes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FailureTriage {
    pub class: FailureClass,
    pub oracle_tag: Option<String>,
    pub alert_template: Option<String>,
    pub injected_eio: bool,
    pub signature: String,
}

/// The failure class token in an oracle's `RESULT fail <CLASS> ...` line.
pub fn result_fail_class(line: &str) -> Option<String> {
    let (_, rest) = line.split_once("RESULT fail ")?;
    let mut tokens = rest.split_whitespace();
    let first = tokens.next()?;
    if first.starts_with("acked=") {
        if let Some(second) = tokens.next() {
            return Some(second.to_owned());
        }
    }
    Some(first.to_owned())
}

/// The failure class the oracle reported, if it reported one.
///
/// The class is read while the oracle's output is collected, because the lines
/// kept for display are only the last of them: a `RESULT fail LOST_WRITE`
/// followed by twenty-six lines of cleanup would otherwise lose its identity,
/// and a replay that failed with a different class would then match it.
pub fn oracle_failure_tag(failure: &Failure) -> Option<String> {
    if failure.oracle_class.is_some() {
        return failure.oracle_class.clone();
    }
    failure
        .oracle_tail
        .iter()
        .rev()
        .find_map(|l| result_fail_class(l))
}

/// Classify and compute a stable deduplication signature for `failure`.
pub fn triage_failure(failure: &Failure) -> FailureTriage {
    let injected_eio = failure
        .program
        .delivered()
        .iter()
        .chain(failure.program.pending())
        .any(|input| {
            matches!(
                &input.what,
                What::Action {
                    action: Action::DeviceFault {
                        fault: DeviceFault::DiskError {
                            effect: DiskEffect::Eio,
                            ..
                        },
                        ..
                    },
                    ..
                }
            )
        });

    let oracle_tag = oracle_failure_tag(failure);
    let alert_line = failure.service_alerts.iter().rev().find(|line| {
        let lower = line.to_ascii_lowercase();
        lower.contains("exiting process")
            || lower.contains("panic")
            || lower.contains("fatal")
            || lower.contains("corrupt")
            || lower.contains("no such file")
            || lower.contains("input/output error")
            || lower.contains("i/o error")
            || lower.contains("can't persist")
    });
    let alert_template = alert_line.map(|line| {
        // Strip leading "[1.234s m2] " prefix before normalizing so identical
        // bugs on different nodes or timestamps bucket together.
        let body = line
            .split_once("] ")
            .map(|(_, rest)| rest)
            .unwrap_or(line.as_str());
        signals::normalize_line(body)
    });

    let tag_upper = oracle_tag
        .as_deref()
        .unwrap_or_default()
        .to_ascii_uppercase();
    let alert_lower = alert_template
        .as_deref()
        .unwrap_or_default()
        .to_ascii_lowercase();
    let oracle_lower = failure
        .oracle_tail
        .last()
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();

    let is_data_bug = tag_upper.contains("HASHKV")
        || tag_upper.contains("DIVERG")
        || tag_upper.contains("DURABILITY")
        || tag_upper.contains("LOST_")
        || tag_upper.contains("DATA_LOSS")
        || tag_upper.contains("LINEARIZ")
        || tag_upper.contains("CORRUPT")
        || tag_upper.contains("OVERWRITTEN")
        || tag_upper.contains("REUSED")
        || tag_upper.contains("MONOTONIC")
        || tag_upper.contains("TORN")
        || tag_upper.contains("INTEGRITY")
        || tag_upper.contains("STALE")
        || tag_upper.contains("MISMATCH")
        || oracle_lower.contains("stream ") && oracle_lower.contains("not found")
        || oracle_lower.contains("missing ") && oracle_lower.contains("acknowledged");

    let is_eio_alert = alert_lower.contains("input/output error")
        || alert_lower.contains("i/o error")
        || alert_lower.contains("fsync error");

    let class = match &failure.kind {
        FailureKind::PropertyViolated { .. } | FailureKind::RequirementUnmet { .. } => {
            FailureClass::PropertyViolation
        }
        FailureKind::ServiceUnhealthy { .. }
        | FailureKind::BusySpin { .. }
        | FailureKind::NetworkStorm { .. } => {
            if injected_eio && is_eio_alert {
                FailureClass::ExpectedFailStopOnEio
            } else {
                FailureClass::ResourceOrHealthAnomaly
            }
        }
        _ if is_data_bug => FailureClass::ConsistencyOrDataLoss,
        _ if injected_eio && is_eio_alert => FailureClass::ExpectedFailStopOnEio,
        _ if !injected_eio => FailureClass::ZeroEioCrashOrUnavailable,
        _ => FailureClass::Other,
    };

    let kind_label = match &failure.kind {
        FailureKind::OracleFailed { code } => format!("oracle({code})"),
        FailureKind::OracleExited(s) => format!("oracle_exit({s})"),
        FailureKind::PropertyViolated { property } => format!("prop({property})"),
        FailureKind::RequirementUnmet { property } => format!("req({property})"),
        // A service's name without its replica number: the same bug on `n1` and
        // `n2` is one bug, but on `db` and `proxy` it is two.
        FailureKind::ServiceUnhealthy { machine, reason } => format!(
            "svc_unhealthy({}: {})",
            signals::normalize_line(machine),
            service_health_class(reason)
        ),
        FailureKind::BusySpin { machine, .. } => {
            format!("busy_spin({})", signals::normalize_line(machine))
        }
        FailureKind::NetworkStorm { machine, .. } => {
            format!("net_storm({})", signals::normalize_line(machine))
        }
    };
    let signature = format!(
        "{kind_label}::{}::{}",
        oracle_tag.as_deref().unwrap_or("-"),
        alert_template.as_deref().unwrap_or("-")
    );

    FailureTriage {
        class,
        oracle_tag,
        alert_template,
        injected_eio,
        signature,
    }
}

/// Where a finding was observed: the simulated time the run had been advanced
/// to before any finish-break judge, and whether that judge then ran.
///
/// A replay has to stop where the search stopped. A horizon recomputed from the
/// failure's own timestamp moves the window every runtime oracle measures over
/// and the point every finish-break judge is called at, so a finding made at
/// one horizon can simply be absent at another.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Observation {
    /// Horizon the run was advanced to before judging.
    pub until: Timestamp,
    /// Whether the finish-break judge was then invoked.
    pub judged: bool,
}

impl Observation {
    /// A run's current position, with no judge invoked.
    pub fn at(until: Timestamp) -> Self {
        Self {
            until,
            judged: false,
        }
    }
}

/// A discovered failure together with the exact [`Program`] that reproduces it
/// from boot.
#[derive(Clone, Debug)]
pub struct Failure {
    pub at: Timestamp,
    pub kind: FailureKind,
    pub program: Program,
    pub detail: String,
    /// Trailing stdout/stderr lines emitted by the oracle machine.
    pub oracle_tail: Vec<String>,
    /// Recent service lines containing alert keywords (panic/fatal/corrupt/error).
    pub service_alerts: Vec<String>,
    /// The class the oracle reported in its last `RESULT fail <CLASS>` line,
    /// read from the whole of its output rather than from the tail kept for
    /// display.
    pub oracle_class: Option<String>,
    /// The point this failure was observed at, carried into its reproducer so
    /// every later tool asks the same question at the same place.
    pub observed: Observation,
}

/// What one run's output says about it: the oracle's trailing lines, the
/// services' alert lines, and the class(es) the oracle reported.
pub(crate) struct Diagnostics {
    pub oracle_tail: Vec<String>,
    pub service_alerts: Vec<String>,
    pub oracle_class: Option<String>,
    /// All distinct `RESULT fail <CLASS>` tokens seen across the oracle trace,
    /// in first-seen order.
    pub oracle_classes: Vec<String>,
}

pub(crate) fn collect_diagnostics(trace: &seedbox_branch::Trace) -> Diagnostics {
    let mut oracle_class = None;
    let mut oracle_classes: Vec<String> = Vec::new();
    let mut oracle_lines = Vec::new();
    let mut alerts = Vec::new();
    let mut alerted_machines = std::collections::BTreeSet::new();
    let mut per_machine: std::collections::BTreeMap<u32, Vec<String>> =
        std::collections::BTreeMap::new();
    for record in trace.records() {
        if let Entry::Exit { code } = &record.entry {
            if *code != 0 {
                if let Some(m) = record.machine {
                    if m != seedbox_driver::driver::MachineId::ORACLE {
                        alerted_machines.insert(m.index() as u32);
                    }
                }
            }
            continue;
        }
        let Entry::Line { text, .. } = &record.entry else {
            continue;
        };
        let trimmed = text.trim();
        if trimmed.is_empty() {
            continue;
        }
        if record.machine == Some(seedbox_driver::driver::MachineId::ORACLE) {
            if let Some(class) = result_fail_class(trimmed) {
                if !oracle_classes.contains(&class) {
                    oracle_classes.push(class.clone());
                }
                oracle_class = Some(class);
            }
            oracle_lines.push(format!(
                "[{:.3}s] {trimmed}",
                record.at.as_nanos() as f64 / 1e9
            ));
        } else {
            let m_idx = record.machine.map(|m| m.index() as u32).unwrap_or(u32::MAX);
            let who = record
                .machine
                .map(|m| format!("m{}", m.index()))
                .unwrap_or_else(|| "sys".into());
            let formatted = format!(
                "[{:.3}s {who}] {trimmed}",
                record.at.as_nanos() as f64 / 1e9
            );
            let buf = per_machine.entry(m_idx).or_default();
            buf.push(formatted.clone());
            if buf.len() > 25 {
                buf.remove(0);
            }
            let lower = trimmed.to_ascii_lowercase();
            if lower.contains("panic")
                || lower.contains("fatal")
                || lower.contains("corrupt")
                || lower.contains("inconsist")
                || lower.contains("mismatch")
                || lower.contains("assert")
                || lower.contains("i/o error")
                || lower.contains("input/output error")
                || lower.contains("read-only")
                || lower.contains("exiting process")
            {
                alerted_machines.insert(m_idx);
                alerts.push(formatted);
            }
        }
    }
    if oracle_lines.len() > 25 {
        oracle_lines.drain(..oracle_lines.len() - 25);
    }
    if !alerted_machines.is_empty() {
        let mut ctx = Vec::new();
        for m_idx in alerted_machines {
            if let Some(lines) = per_machine.get(&m_idx) {
                ctx.extend(lines.iter().cloned());
            }
        }
        alerts = ctx;
    }
    if alerts.len() > 40 {
        alerts.drain(..alerts.len() - 40);
    }
    Diagnostics {
        oracle_tail: oracle_lines,
        service_alerts: alerts,
        oracle_class,
        oracle_classes,
    }
}

/// Whether `failure` is non-fatal (the run is still live and neither the oracle
/// nor any service exited/panicked), so search may safely continue exploring
/// downstream of an ignored/known occurrence.
pub fn is_non_fatal_failure(failure: &Failure, run_finished: bool) -> bool {
    !run_finished
        && !matches!(
            failure.kind,
            FailureKind::OracleFailed { .. }
                | FailureKind::OracleExited(_)
                | FailureKind::ServiceUnhealthy { .. }
        )
}

/// Inspect a [`Run`]'s exit status and property assessment for a concrete failure.
///
/// Oracle exit code `3` (incomplete) is not treated as a failure unless a
/// property violation is also recorded.
pub fn detect_failure<M: World>(run: &Run<M>) -> Option<Failure> {
    detect_all_failures(run).into_iter().next()
}

/// Inspect a [`Run`]'s property assessment and exit status for **all** distinct
/// failures present on the trace, deduplicated by [`FailureTriage::signature`].
///
/// The first returned failure matches [`detect_failure`] so callers that only
/// consume one verdict see identical ordering, while multi-failure search and
/// signature-targeted shrinking can still observe Bug B even when Bug A also
/// occurred earlier on the same trace.
pub fn detect_all_failures<M: World>(run: &Run<M>) -> Vec<Failure> {
    let mut out: Vec<Failure> = Vec::new();
    let mut seen_sigs: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    let mut push_unique = |f: Failure| {
        let sig = triage_failure(&f).signature;
        if seen_sigs.insert(sig) {
            out.push(f);
        }
    };

    let mut cached_diag: Option<Diagnostics> = None;

    if let Some(assessment) = run.properties() {
        for v in &assessment.violations {
            let diagnostics = cached_diag.get_or_insert_with(|| collect_diagnostics(run.trace()));
            push_unique(Failure {
                at: Timestamp::from_nanos(v.example.origin.time_ns),
                kind: FailureKind::PropertyViolated {
                    property: v.id.clone(),
                },
                program: run.program().clone(),
                detail: format!(
                    "property `{}` violated on {} at {}ns: {}",
                    v.id,
                    v.example.origin.machine,
                    v.example.origin.time_ns,
                    v.example
                        .details
                        .as_ref()
                        .map(ToString::to_string)
                        .unwrap_or_else(|| "(no details)".into())
                ),
                oracle_tail: diagnostics.oracle_tail.clone(),
                service_alerts: diagnostics.service_alerts.clone(),
                oracle_class: diagnostics.oracle_class.clone(),
                observed: Observation::at(run.now()),
            });
        }
        if run.finished().is_some() {
            for id in &assessment.unmet_requirements {
                let diagnostics =
                    cached_diag.get_or_insert_with(|| collect_diagnostics(run.trace()));
                push_unique(Failure {
                    at: run.now(),
                    kind: FailureKind::RequirementUnmet {
                        property: id.clone(),
                    },
                    program: run.program().clone(),
                    detail: format!("required property `{id}` was never evaluated"),
                    oracle_tail: diagnostics.oracle_tail.clone(),
                    service_alerts: diagnostics.service_alerts.clone(),
                    oracle_class: diagnostics.oracle_class.clone(),
                    observed: Observation::at(run.now()),
                });
            }
        }
    }

    match run.finished() {
        Some(ExitReason::ProgramExit { code }) if code != 0 && code != 3 => {
            let diagnostics = cached_diag.get_or_insert_with(|| collect_diagnostics(run.trace()));
            let primary_class = diagnostics.oracle_class.clone();
            push_unique(Failure {
                at: run.now(),
                kind: FailureKind::OracleFailed { code },
                program: run.program().clone(),
                detail: format!("oracle exited with code {code}"),
                oracle_tail: diagnostics.oracle_tail.clone(),
                service_alerts: diagnostics.service_alerts.clone(),
                oracle_class: primary_class.clone(),
                observed: Observation::at(run.now()),
            });
            // If the oracle logged additional distinct `RESULT fail <CLASS>`
            // tags before exiting, surface each one as a distinct finding so
            // an earlier or later tag never masks another bug class.
            for class in &diagnostics.oracle_classes {
                if primary_class.as_deref() == Some(class.as_str()) {
                    continue;
                }
                push_unique(Failure {
                    at: run.now(),
                    kind: FailureKind::OracleFailed { code },
                    program: run.program().clone(),
                    detail: format!("oracle exited with code {code} ({class})"),
                    oracle_tail: diagnostics.oracle_tail.clone(),
                    service_alerts: diagnostics.service_alerts.clone(),
                    oracle_class: Some(class.clone()),
                    observed: Observation::at(run.now()),
                });
            }
        }
        Some(ExitReason::Crashed) => {
            let diagnostics = cached_diag.get_or_insert_with(|| collect_diagnostics(run.trace()));
            push_unique(Failure {
                at: run.now(),
                kind: FailureKind::OracleExited("crashed".into()),
                program: run.program().clone(),
                detail: "oracle machine crashed".into(),
                oracle_tail: diagnostics.oracle_tail.clone(),
                service_alerts: diagnostics.service_alerts.clone(),
                oracle_class: diagnostics.oracle_class.clone(),
                observed: Observation::at(run.now()),
            });
        }
        _ => {}
    }

    out
}

/// Polling stride for readiness waits. One stride for every arm and every tool,
/// so two runs of the same world that wait with the same timeout take their
/// `ready` mark at the same simulated point.
pub const READY_STRIDE: Duration = Duration::from_millis(50);

/// How a readiness wait ended.
///
/// A run that finished or timed out before its services signalled ready has no
/// trustworthy measurement boundary, which the baseline-backed oracles need:
/// "the workload is over" is not "the services are up".
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Readiness {
    /// Every non-oracle service signalled ready.
    Ready,
    /// The run finished before all of them did.
    Finished,
    /// The timeout passed first.
    TimedOut,
}

/// Advance `run` until all non-oracle service machines have emitted
/// [`Entry::Ready`], the run finishes, or `timeout` passes.
///
/// The verdict is read from the trace at the end rather than from whichever
/// stride boundary the watch happened to fire on, so a coarse stride can delay
/// the stop but cannot change the answer.
pub fn wait_ready<M: World>(
    run: &mut Run<M>,
    timeout: Duration,
) -> Result<Readiness, BranchError<M::Error>> {
    let expected = run
        .barrier(|barrier| Ok(barrier.view()?.machines.len()))?
        .saturating_sub(1);
    if expected == 0 {
        return Ok(Readiness::Ready);
    }
    // Start from the services that have already reported. The watch only sees
    // records added after it starts, so beginning with an empty set means a
    // world where one service was ready before the wait never satisfies the
    // predicate: the wait then runs to its deadline or to the end of the
    // workload, and the mark taken afterwards is nowhere near readiness.
    let mut ready = ready_services(run.trace());
    if ready.len() >= expected {
        return Ok(Readiness::Ready);
    }
    let deadline = add_duration(run.now(), timeout);
    // A stride longer than the whole wait would never let the watch run.
    let stride = READY_STRIDE.min(timeout).max(Duration::from_nanos(1));
    let stop = run.advance_watching(deadline, Some(stride), |trace, from| {
        for record in trace.since(from) {
            if matches!(record.entry, Entry::Ready) {
                if let Some(machine) = record.machine {
                    if machine != seedbox_driver::driver::MachineId::ORACLE {
                        ready.insert(machine);
                    }
                }
            }
        }
        ready.len() >= expected
    })?;
    if ready_services(run.trace()).len() >= expected {
        Ok(Readiness::Ready)
    } else if matches!(stop, Stop::Finished(_)) {
        Ok(Readiness::Finished)
    } else {
        Ok(Readiness::TimedOut)
    }
}

/// The non-oracle services that have reported [`Entry::Ready`] in `trace`.
pub(crate) fn ready_services(
    trace: &seedbox_branch::Trace,
) -> std::collections::BTreeSet<MachineId> {
    let mut seen = std::collections::BTreeSet::new();
    for record in trace.records() {
        if matches!(record.entry, Entry::Ready) {
            if let Some(machine) = record.machine {
                if machine != MachineId::ORACLE {
                    seen.insert(machine);
                }
            }
        }
    }
    seen
}

/// Add a `Duration` to a `Timestamp` with saturation.
pub fn add_duration(ts: Timestamp, duration: Duration) -> Timestamp {
    let nanos = u64::try_from(duration.as_nanos()).unwrap_or(u64::MAX);
    Timestamp::from_nanos(ts.as_nanos().saturating_add(nanos))
}

/// Subtract a `Duration` from a `Timestamp` with saturation.
pub fn sub_duration(ts: Timestamp, duration: Duration) -> Timestamp {
    let nanos = u64::try_from(duration.as_nanos()).unwrap_or(u64::MAX);
    Timestamp::from_nanos(ts.as_nanos().saturating_sub(nanos))
}

/// Whether a replayed failure counts as the same finding as `expected`.
///
/// Busy and storm kinds carry measured values (percentages, packet counts) that
/// differ run to run, so they match on the service they name. A service-health
/// finding also matches on *what* made the service unhealthy — the exit code, or
/// the normalized fatal line — because a panic and an unrelated nonzero exit on
/// the same node are not the same finding. Every other kind must match exactly.
pub fn same_failure_kind(a: &FailureKind, b: &FailureKind) -> bool {
    match (a, b) {
        (FailureKind::BusySpin { machine: m1, .. }, FailureKind::BusySpin { machine: m2, .. }) => {
            m1 == m2
        }
        (
            FailureKind::NetworkStorm { machine: m1, .. },
            FailureKind::NetworkStorm { machine: m2, .. },
        ) => m1 == m2,
        (
            FailureKind::ServiceUnhealthy {
                machine: m1,
                reason: r1,
            },
            FailureKind::ServiceUnhealthy {
                machine: m2,
                reason: r2,
            },
        ) => m1 == m2 && service_health_class(r1) == service_health_class(r2),
        _ => a == b,
    }
}

/// The category of an unhealthy service: its exit code, or its fatal line with
/// numbers and addresses normalized away. A boot counter and a log line's own
/// numbers move between runs; the category does not.
fn service_health_class(reason: &str) -> String {
    if let Some(rest) = reason.strip_prefix("unexpected exit code ") {
        let code = rest.split_whitespace().next().unwrap_or("?");
        return format!("exit {code}");
    }
    if let Some(snippet) = reason.strip_prefix("fatal log: ") {
        return format!("fatal {}", signals::normalize_line(snippet));
    }
    reason.to_owned()
}

/// Whether `candidate` is the finding a tool was given to work on: the same
/// kind, and the same `RESULT fail <CLASS>` tag where the oracle emitted one.
///
/// Shrinking, bisecting or verifying a fix against some other failure that
/// turned up instead answers a question nobody asked.
pub fn matches_saved_failure(
    candidate: &Failure,
    expected_kind: &FailureKind,
    expected_tag: Option<&str>,
) -> bool {
    if !same_failure_kind(&candidate.kind, expected_kind) {
        return false;
    }
    match expected_tag {
        Some(tag) => oracle_failure_tag(candidate).as_deref() == Some(tag),
        None => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use seedbox_branch::Input;
    use seedbox_driver::driver::{InputKey, Target};
    use seedbox_engine_protocol::control::{DiskOp, DiskScope};

    fn failure(
        kind: FailureKind,
        oracle_tail: &[&str],
        alerts: &[&str],
        program: Program,
    ) -> Failure {
        Failure {
            at: Timestamp::from_nanos(1),
            kind,
            program,
            detail: "d".into(),
            oracle_tail: oracle_tail.iter().map(|s| (*s).to_owned()).collect(),
            service_alerts: alerts.iter().map(|s| (*s).to_owned()).collect(),
            oracle_class: None,
            observed: Observation::at(Timestamp::from_nanos(1)),
        }
    }

    fn eio_program() -> Program {
        Program::new(vec![Input::action(
            Timestamp::from_nanos(1),
            InputKey::new("eio-start").unwrap(),
            Action::DeviceFault {
                target: Target::Name("n1".into()),
                fault: DeviceFault::DiskError {
                    op: DiskOp::Write,
                    ppm: 1_000_000,
                    effect: DiskEffect::Eio,
                    scope: DiskScope::Data,
                },
            },
        )])
        .unwrap()
    }

    #[test]
    fn an_oracle_result_line_yields_its_failure_class_token() {
        assert_eq!(
            oracle_failure_tag(&failure(
                FailureKind::OracleFailed { code: 1 },
                &["RESULT fail HASHKV_MISMATCH node=n2"],
                &[],
                Program::default(),
            ))
            .as_deref(),
            Some("HASHKV_MISMATCH")
        );
        // An acked= prefix is a count, not the class.
        assert_eq!(
            oracle_failure_tag(&failure(
                FailureKind::OracleFailed { code: 1 },
                &["RESULT fail acked=120 LOST_WRITE key=7"],
                &[],
                Program::default(),
            ))
            .as_deref(),
            Some("LOST_WRITE")
        );
        // The last RESULT line wins, and a run without one has no tag.
        assert_eq!(
            oracle_failure_tag(&failure(
                FailureKind::OracleFailed { code: 1 },
                &["RESULT fail EARLY", "RESULT fail LATE"],
                &[],
                Program::default(),
            ))
            .as_deref(),
            Some("LATE")
        );
        assert_eq!(
            oracle_failure_tag(&failure(
                FailureKind::OracleFailed { code: 1 },
                &["all good"],
                &[],
                Program::default(),
            )),
            None
        );
    }

    #[test]
    fn the_oracle_class_outlives_the_lines_kept_for_display() {
        // The class is read while the output is collected, so it survives
        // however much the oracle said afterwards. A tag read back from the
        // last twenty-five lines would be gone here, and a replay failing with
        // another class would match.
        let mut reported = failure(
            FailureKind::OracleFailed { code: 1 },
            &["cleanup line"; 26],
            &[],
            Program::default(),
        );
        reported.oracle_class = Some("LOST_WRITE".to_owned());
        assert_eq!(oracle_failure_tag(&reported).as_deref(), Some("LOST_WRITE"));

        let mut other = reported.clone();
        other.oracle_class = Some("DUPLICATE_WRITE".to_owned());
        assert!(!matches_saved_failure(
            &other,
            &reported.kind,
            oracle_failure_tag(&reported).as_deref()
        ));
        assert!(matches_saved_failure(
            &reported.clone(),
            &reported.kind,
            oracle_failure_tag(&reported).as_deref()
        ));

        // Without a collected class, the displayed tail still answers.
        assert_eq!(
            oracle_failure_tag(&failure(
                FailureKind::OracleFailed { code: 1 },
                &["RESULT fail acked=12 LOST_WRITE key=7"],
                &[],
                Program::default(),
            ))
            .as_deref(),
            Some("LOST_WRITE")
        );
        assert_eq!(
            result_fail_class("RESULT fail HASHKV_MISMATCH n=2").as_deref(),
            Some("HASHKV_MISMATCH")
        );
        assert_eq!(result_fail_class("all good"), None);
    }

    #[test]
    fn triage_separates_data_loss_fail_stop_and_health_anomalies() {
        // A data-integrity tag is a consistency bug whatever else happened.
        let data = triage_failure(&failure(
            FailureKind::OracleFailed { code: 1 },
            &["RESULT fail HASHKV_MISMATCH"],
            &[],
            eio_program(),
        ));
        assert_eq!(data.class, FailureClass::ConsistencyOrDataLoss);
        assert!(data.injected_eio);

        // A node that fail-stops on the EIO we injected is expected behaviour.
        let fail_stop = triage_failure(&failure(
            FailureKind::OracleFailed { code: 1 },
            &["RESULT fail UNAVAILABLE"],
            &["[1.000s n1] fatal: input/output error on wal"],
            eio_program(),
        ));
        assert_eq!(fail_stop.class, FailureClass::ExpectedFailStopOnEio);

        // The same crash with no disk fault injected is a real one.
        let zero_eio = triage_failure(&failure(
            FailureKind::OracleFailed { code: 1 },
            &["RESULT fail UNAVAILABLE"],
            &["[1.000s n1] panic: nil map"],
            Program::default(),
        ));
        assert_eq!(zero_eio.class, FailureClass::ZeroEioCrashOrUnavailable);
        assert!(!zero_eio.injected_eio);

        // Property violations and runtime-oracle findings have their own classes.
        assert_eq!(
            triage_failure(&failure(
                FailureKind::PropertyViolated {
                    property: "no_data_loss".into()
                },
                &[],
                &[],
                Program::default(),
            ))
            .class,
            FailureClass::PropertyViolation
        );
        assert_eq!(
            triage_failure(&failure(
                FailureKind::BusySpin {
                    machine: "n2".into(),
                    busy_pct: 99,
                    window_ms: 500,
                },
                &[],
                &[],
                Program::default(),
            ))
            .class,
            FailureClass::ResourceOrHealthAnomaly
        );
    }

    /// A database that returns wrong answers after a disk error did not fail
    /// stop, even if it also logged the error.
    #[test]
    fn triage_never_expects_lost_data_or_a_non_linearizable_read() {
        for tag in [
            "DATA_LOSS",
            "NON_LINEARIZABLE",
            "LINEARIZABILITY",
            "CORRUPT_READ",
        ] {
            let found = triage_failure(&failure(
                FailureKind::OracleFailed { code: 1 },
                &[&format!("RESULT fail {tag} key=7")],
                &["[1.000s m1] error: input/output error on wal"],
                eio_program(),
            ));
            assert_eq!(found.class, FailureClass::ConsistencyOrDataLoss, "{tag}");
        }
    }

    #[test]
    fn a_signature_separates_kinds_and_normalizes_the_alert() {
        let one = triage_failure(&failure(
            FailureKind::OracleFailed { code: 1 },
            &["RESULT fail LOST_WRITE"],
            &["[1.234s m2] panic: lost key 4711 at offset 0xbeef"],
            Program::default(),
        ));
        let other_node_and_time = triage_failure(&failure(
            FailureKind::OracleFailed { code: 1 },
            &["RESULT fail LOST_WRITE"],
            &["[9.999s m3] panic: lost key 23 at offset 0xfeed"],
            Program::default(),
        ));
        assert_eq!(one.signature, other_node_and_time.signature);
        assert!(one.signature.starts_with("oracle(1)::LOST_WRITE::"));

        // A different failure kind with the same tag is a different bucket.
        let other_kind = triage_failure(&failure(
            FailureKind::ServiceUnhealthy {
                machine: "m2".into(),
                reason: "exit 1".into(),
            },
            &["RESULT fail LOST_WRITE"],
            &["[1.234s m2] panic: lost key 4711 at offset 0xbeef"],
            Program::default(),
        ));
        assert_ne!(one.signature, other_kind.signature);
    }

    /// Two services exiting with different codes are two bugs, and a campaign
    /// that files them together saves a reproducer for only one. The same exit
    /// on another replica is the same bug.
    #[test]
    fn a_service_health_signature_names_the_reason_and_not_the_replica() {
        let signature = |machine: &str, reason: &str| {
            let (machine, reason) = (machine.to_owned(), reason.to_owned());
            let kind = FailureKind::ServiceUnhealthy { machine, reason };
            triage_failure(&failure(kind, &[], &[], Program::default())).signature
        };
        let exit = |code: i32, boot: u32| {
            format!("unexpected exit code {code} on boot {boot} without requested shutdown")
        };
        assert_ne!(signature("n1", &exit(1, 0)), signature("n1", &exit(134, 0)));
        assert_ne!(
            signature("n1", &exit(139, 0)),
            signature("n1", "fatal log: sigsegv: segmentation violation")
        );
        assert_eq!(signature("n1", &exit(1, 0)), signature("n2", &exit(1, 3)));
        assert_ne!(
            signature("db", &exit(1, 0)),
            signature("proxy", &exit(1, 0))
        );
    }

    #[test]
    fn a_long_fatal_line_matches_whatever_its_numbers_width() {
        let finding = |term: u64| FailureKind::ServiceUnhealthy {
            machine: "n1".into(),
            reason: general_oracles::fatal_log_reason(&format!(
                "panic: raft term {term}: tocommit is out of range, {} was the log corrupted, \
                 truncated, or lost?",
                "the follower must not commit past its own log; ".repeat(3)
            )),
        };
        assert!(same_failure_kind(&finding(9), &finding(12_345)));
    }

    #[test]
    fn a_replayed_runtime_oracle_finding_matches_on_its_service() {
        let busy = |pct| FailureKind::BusySpin {
            machine: "n1".into(),
            busy_pct: pct,
            window_ms: 500,
        };
        // Measured values move between runs; the service does not.
        assert!(same_failure_kind(&busy(91), &busy(97)));
        assert!(!same_failure_kind(
            &busy(91),
            &FailureKind::BusySpin {
                machine: "n2".into(),
                busy_pct: 91,
                window_ms: 500,
            }
        ));
        // A service-health finding keeps its category: the boot counter and a
        // log line's own numbers move between runs, but a panic is not an
        // unrelated nonzero exit.
        let unhealthy = |machine: &str, reason: &str| FailureKind::ServiceUnhealthy {
            machine: machine.to_owned(),
            reason: reason.to_owned(),
        };
        assert!(same_failure_kind(
            &unhealthy(
                "n1",
                "unexpected exit code 1 on boot 2 without requested shutdown"
            ),
            &unhealthy(
                "n1",
                "unexpected exit code 1 on boot 5 without requested shutdown"
            ),
        ));
        assert!(same_failure_kind(
            &unhealthy("n1", "fatal log: panic: lost key 4711 at offset 0xbeef"),
            &unhealthy("n1", "fatal log: panic: lost key 23 at offset 0xfeed"),
        ));
        assert!(!same_failure_kind(
            &unhealthy("n1", "fatal log: panic: lost key 4711"),
            &unhealthy(
                "n1",
                "unexpected exit code 1 on boot 2 without requested shutdown"
            ),
        ));
        assert!(!same_failure_kind(
            &unhealthy(
                "n1",
                "unexpected exit code 1 on boot 2 without requested shutdown"
            ),
            &unhealthy(
                "n1",
                "unexpected exit code 2 on boot 2 without requested shutdown"
            ),
        ));
        assert!(!same_failure_kind(
            &unhealthy("n1", "fatal log: panic: lost key 4711"),
            &unhealthy("n2", "fatal log: panic: lost key 4711"),
        ));

        // Everything else still has to match exactly.
        assert!(!same_failure_kind(
            &FailureKind::OracleFailed { code: 1 },
            &FailureKind::OracleFailed { code: 2 }
        ));
        assert!(same_failure_kind(
            &FailureKind::PropertyViolated {
                property: "p".into()
            },
            &FailureKind::PropertyViolated {
                property: "p".into()
            }
        ));
    }

    #[test]
    fn rng_range_u64_handles_full_and_upper_u64_bounds() {
        let mut rng = Rng::new(7);
        for _ in 0..64 {
            let _ = rng.range_u64(0, u64::MAX);
            let v = rng.range_u64(1, u64::MAX);
            assert!(v >= 1);
            let top = rng.range_u64(u64::MAX - 5, u64::MAX);
            assert!(top >= u64::MAX - 5);
        }
        assert_eq!(rng.range_u64(u64::MAX, u64::MAX), u64::MAX);
        assert_eq!(rng.range_u64(10, 5), 10);
    }
}
