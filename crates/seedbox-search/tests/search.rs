//! Deterministic tests of Scout-and-Rewind, Automatic Fault Shrinking, and
//! Novelty-Guided Multiverse Tree Search over scripted machines.
use seedbox_branch::{Input, Program, Run, Stop};
use seedbox_driver::{
    driver::{faults::Engine, Action, Checkpoint, Driver, InputKey, Target},
    pv::{Output, Request, Response, Stream},
    test_support::definition,
};
use seedbox_machine::machine::{
    BlockCoverage, CoverageBlock, ExitReason, Machine, RunContext, StopReason, Timestamp,
};
use seedbox_search::{
    coverage::{CoverageConfig, Guidance},
    explore::{explore, ExploreConfig},
    faults::FaultKind,
    repro::Judging,
    scout::{run_scout, ScoutConfig},
    shrink::{shrink, ShrinkConfig},
    signals::Detector,
    FailureKind, Observation,
};
use std::{
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
    time::Duration,
};

fn at(ns: u64) -> Timestamp {
    Timestamp::from_nanos(ns)
}

/// Judge as usual, with `timeout` for the services to come up.
fn ready_within(timeout: Duration) -> Judging {
    Judging {
        ready_timeout: timeout,
        ..Judging::default()
    }
}

fn key(text: &str) -> InputKey {
    InputKey::new(text).unwrap()
}

fn engine() -> Engine {
    Engine {
        backend: seedbox_spec::backend::CpuBackend::Pv,
        architecture: seedbox_spec::definition::Architecture::Aarch64,
    }
}

/// Live snapshots and their cap, decremented on drop, mirroring PV's CoW store.
struct LiveQuota {
    live: AtomicUsize,
    limit: usize,
}

struct QuotaLease(Arc<LiveQuota>);

impl Drop for QuotaLease {
    fn drop(&mut self) {
        self.0.live.fetch_sub(1, Ordering::SeqCst);
    }
}

#[derive(Clone)]
struct BuggySnapshot {
    node: BuggyNode,
    _lease: Option<Arc<QuotaLease>>,
}

/// One scripted cluster machine. What it does is decided by the [`BugMode`] it
/// shares with its peers; the modes are documented on that enum. Every machine
/// reports `Ready` at t=10 whatever its mode.
#[derive(Clone)]
struct BuggyNode {
    role: Role,
    crashed: bool,
    boot: u64,
    emitted_ready: bool,
    emitted_milestone: bool,
    emitted_rare: bool,
    crashed_in_window: bool,
    paused_seen: bool,
    shutdown_seen: bool,
    disk_fault_seen: bool,
    shared_bug: Arc<std::sync::Mutex<SharedBugState>>,
    quota: Option<Arc<LiveQuota>>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Role {
    Oracle,
    Service(usize),
}

#[derive(Default)]
struct SharedBugState {
    mode: BugMode,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum BugMode {
    #[default]
    CrashDuringElection,
    MultiFault,
    /// `m1` panics in its log after any crash+reboot while the oracle still
    /// exits 0, so only the service-health runtime oracle sees the failure.
    SilentServiceCrash,
    /// `m1` violates a property once it comes back from any crash, and the
    /// oracle runs long enough for a crash-disk span's reboot to land.
    CrashDiskRecovery,
    /// `m1` exits 143: on request if it was asked to shut down, otherwise on
    /// its own at t=300.
    ExitOnShutdown,
    /// `m1` panics in its log early in every run while the oracle keeps going
    /// and then exits 1 at t=1000: two different findings, one of which the
    /// service-health oracle sees long before the other.
    NoisyLogThenOracleFailure,
    /// The oracle only reports once it has been asked to finish: it exits 1
    /// well after a control window ends, so only a control that invokes the
    /// finish-break judge ever sees its verdict.
    OracleFailsOnlyAtTheBreak,
    /// `m1` fails as a machine — not as an application — once time passes 100,
    /// which poisons the Driver.
    ErrorsOnDemand,
    /// Like `BusyAfterCrash`, but `m2` only reports ready at 900ms, after the
    /// point a tool would take its anchor: readiness straddles the anchor.
    StaggeredReadyBusyAfterCrash,
    /// The repaired version of the busy world: `m1` parks after coming back
    /// from a crash instead of spinning, and the workload still concludes at 3s.
    ParkedAfterCrash,
    /// Like `ParkedAfterCrash`, but `m2` only reports ready at 400ms: slower
    /// than a 150ms finding horizon, yet well within the default 15s ready
    /// timeout.
    SlowReadyParked,
    /// Like `BusyAfterCrash`, but `m2` never reports ready at all, so no
    /// measurement boundary can be established.
    NeverReadyBusyAfterCrash,
    /// `m1` spins from its first boot, so the finding needs no fault at all.
    BusyFromBoot,
    /// `m1` violates a property once it comes back from a crash. Whatever
    /// happens, it also logs a panic at 2.6s, and the oracle exits 0 at 3.3s, so
    /// with a horizon of 2.5s that panic falls inside the completion allowance
    /// of any evaluation that gets one.
    FailsOnCrashAndPanicsLate,
    /// The repaired version of that world: a crash no longer violates the
    /// property, and `m1` still logs the same panic at 2.6s.
    PanicsLateOnly,
    /// The oracle exits 1 at 500ms, before `m2` ever reports ready: a boot that
    /// cannot be measured and has already failed.
    OracleFailsBeforeReady,
    /// `m1` logs that it is recovering every 10ms from 200ms. `m2` violates a
    /// property once it is rebooted.
    RecoversWhilePeerIsFragile,
    /// `m1` violates a property at t=600 if it has been rebooted by then.
    FailsLateAfterCrash,
    /// Every machine parks until it is woken, so a clean run charges almost no
    /// machine time; once `m1` has been crashed and rebooted it spins for the
    /// rest of the run while the oracle still exits 0. Only the run-wide busy
    /// oracle, which compares against a clean control from each run's own
    /// `ready` mark, can see that.
    BusyAfterCrash,
    /// `m1` panics on an I/O error once a disk fault is installed, which is
    /// the right thing for it to do.
    StopsOnDiskError,
    /// `m1` fail-stops on an injected disk EIO (expected), and also violates a
    /// property if it is crashed and rebooted (a genuine bug).
    StopsOnDiskErrorAndViolatesOnCrash,
}

impl BuggyNode {
    fn oracle(mode: BugMode) -> Self {
        Self {
            role: Role::Oracle,
            crashed: false,
            boot: 0,
            emitted_ready: false,
            emitted_milestone: false,
            emitted_rare: false,
            crashed_in_window: false,
            paused_seen: false,
            shutdown_seen: false,
            disk_fault_seen: false,
            shared_bug: Arc::new(std::sync::Mutex::new(SharedBugState { mode })),
            quota: None,
        }
    }

    fn service(idx: usize, mode: BugMode, quota: Option<Arc<LiveQuota>>) -> Self {
        Self {
            role: Role::Service(idx),
            crashed: false,
            boot: 0,
            emitted_ready: false,
            emitted_milestone: false,
            emitted_rare: false,
            crashed_in_window: false,
            paused_seen: false,
            shutdown_seen: false,
            disk_fault_seen: false,
            shared_bug: Arc::new(std::sync::Mutex::new(SharedBugState { mode })),
            quota,
        }
    }
}

impl Machine for BuggyNode {
    type Context = ();
    type Error = String;
    type Snapshot = BuggySnapshot;

    /// Each service runs one block of its own in each of its boots.
    fn take_coverage(&mut self) -> Result<Option<BlockCoverage>, String> {
        let blocks = match self.role {
            Role::Oracle => vec![],
            Role::Service(index) => vec![CoverageBlock {
                module_hash: 16 + index as u64,
                file_offset: self.boot,
                flags: 1,
                count: 1,
                at_ns: 10,
            }],
        };
        Ok(Some(BlockCoverage {
            modules: vec![],
            blocks,
        }))
    }

    fn run(
        &mut self,
        context: &mut RunContext<'_, ()>,
        upto: Timestamp,
    ) -> Result<StopReason, Self::Error> {
        let now = context.clock.now();
        let mode = self.shared_bug.lock().unwrap().mode;
        while let Some(input) = context.inbox.take() {
            match input.payload {
                Request::Crash => {
                    self.crashed = true;
                    if mode == BugMode::CrashDuringElection && (150..=210).contains(&now) {
                        self.crashed_in_window = true;
                    }
                    if mode == BugMode::MultiFault {
                        self.crashed_in_window = true;
                    }
                }
                Request::Reboot => {
                    self.crashed = false;
                    self.boot += 1;
                    self.emitted_ready = false;
                }
                Request::Shutdown => self.shutdown_seen = true,
                Request::InstallFault { .. } => self.disk_fault_seen = true,
                _ => {}
            }
        }
        if mode == BugMode::ErrorsOnDemand && matches!(self.role, Role::Service(1)) && now >= 100 {
            return Err("scripted machine failure".to_owned());
        }
        if self.crashed {
            return Ok(StopReason::Exited {
                reached: at(now),
                reason: ExitReason::Crashed,
            });
        }
        // The latest output this call emitted: a machine that parks has to
        // report a position at or after anything it just said.
        let emitted_upto = std::cell::Cell::new(now);
        let mut emit = |time: u64, payload| {
            emitted_upto.set(emitted_upto.get().max(time));
            context
                .outbox
                .emit(Output {
                    at: at(time),
                    payload,
                })
                .unwrap()
        };

        // Detect a pause jump (time jumped past a gap while not crashed).
        if matches!(self.role, Role::Service(1)) && now >= 80 && !self.paused_seen {
            // Track that we reached past 80 after boot.
            self.paused_seen = self.boot > 0;
        }

        // When the world staggers readiness, `m2` comes up late; everything else
        // reports at t=10.
        let ready_at = match mode {
            BugMode::StaggeredReadyBusyAfterCrash if matches!(self.role, Role::Service(2)) => {
                900_000_000
            }
            BugMode::SlowReadyParked if matches!(self.role, Role::Service(2)) => 400_000_000,
            // Never: past every horizon these worlds are run to.
            BugMode::NeverReadyBusyAfterCrash | BugMode::OracleFailsBeforeReady
                if matches!(self.role, Role::Service(2)) =>
            {
                u64::MAX
            }
            _ => 10,
        };
        if !self.emitted_ready && upto.as_nanos() >= ready_at {
            self.emitted_ready = true;
            emit(ready_at.max(now), Response::Ready);
        }

        match (self.role, mode) {
            (Role::Service(1), BugMode::CrashDuringElection) => {
                if !self.emitted_milestone && upto.as_nanos() >= 200 {
                    self.emitted_milestone = true;
                    emit(
                        200u64.max(now),
                        Response::ApplicationOutput {
                            stream: Stream::Stdout,
                            bytes: b"electing leader term=1\n".to_vec(),
                        },
                    );
                }
                if self.crashed_in_window && self.boot >= 1 && upto.as_nanos() >= 250 {
                    // Self-report a crash-induced bug via a nonzero exit on oracle-checked property,
                    // modeled here as the service emitting a fatal line and the oracle failing on reboot.
                    emit(
                        250u64.max(now),
                        Response::ApplicationOutput {
                            stream: Stream::Stdout,
                            bytes: b"SPLIT_BRAIN_DETECTED\n".to_vec(),
                        },
                    );
                }
            }
            (Role::Service(1), BugMode::SilentServiceCrash) => {
                if !self.emitted_milestone && upto.as_nanos() >= 200 {
                    self.emitted_milestone = true;
                    emit(
                        200u64.max(now),
                        Response::ApplicationOutput {
                            stream: Stream::Stdout,
                            bytes: b"electing leader term=1\n".to_vec(),
                        },
                    );
                }
                if self.boot >= 1 && !self.emitted_rare {
                    self.emitted_rare = true;
                    emit(
                        now,
                        Response::ApplicationOutput {
                            stream: Stream::Stdout,
                            bytes: b"thread 'raft' panicked at src/log.rs:42:5: log diverged\n"
                                .to_vec(),
                        },
                    );
                }
            }
            (
                Role::Service(1),
                BugMode::StopsOnDiskError | BugMode::StopsOnDiskErrorAndViolatesOnCrash,
            ) => {
                let stdout = |line: &[u8]| Response::ApplicationOutput {
                    stream: Stream::Stdout,
                    bytes: line.to_vec(),
                };
                if !self.emitted_milestone && upto.as_nanos() >= 200 {
                    self.emitted_milestone = true;
                    emit(200u64.max(now), stdout(b"electing leader term=1\n"));
                }
                if self.disk_fault_seen && !self.emitted_rare {
                    self.emitted_rare = true;
                    emit(
                        now,
                        stdout(b"thread 'wal' panicked at src/wal.rs:7:5: Input/output error\n"),
                    );
                }
            }
            (Role::Service(1), BugMode::MultiFault) => {
                // Clean-run milestone so Stage 0 has a look-back event at all.
                if !self.emitted_milestone && upto.as_nanos() >= 100 {
                    self.emitted_milestone = true;
                    emit(
                        100u64.max(now),
                        Response::ApplicationOutput {
                            stream: Stream::Stdout,
                            bytes: b"recovering replica log\n".to_vec(),
                        },
                    );
                }
                if self.boot == 1 && !self.emitted_rare {
                    self.emitted_rare = true;
                    emit(
                        now,
                        Response::ApplicationOutput {
                            stream: Stream::Stdout,
                            bytes: b"rare recovery state entered\n".to_vec(),
                        },
                    );
                }
            }
            (Role::Service(1), BugMode::RecoversWhilePeerIsFragile) => {
                let first = now.max(200_000_000).next_multiple_of(10_000_000);
                for time in (first..upto.as_nanos()).step_by(10_000_000) {
                    let bytes = b"recovering replica log\n".to_vec();
                    let stream = Stream::Stdout;
                    emit(time, Response::ApplicationOutput { stream, bytes });
                }
            }
            (Role::Service(1), BugMode::FailsLateAfterCrash)
                if self.boot >= 1 && !self.emitted_rare && now >= 600 =>
            {
                self.emitted_rare = true;
                let payload = br#"{"assert":{"id":"late","kind":"never","condition":true}}"#;
                let frame = seedbox_engine_protocol::property::Frame {
                    session: 1,
                    seq: 1,
                    payload: payload.to_vec(),
                };
                emit(now, Response::Property { frame });
            }
            (Role::Service(2), BugMode::RecoversWhilePeerIsFragile)
                if self.boot >= 1 && !self.emitted_rare =>
            {
                self.emitted_rare = true;
                let payload =
                    br#"{"assert":{"id":"fragile_peer","kind":"never","condition":true}}"#;
                let frame = seedbox_engine_protocol::property::Frame {
                    session: 1,
                    seq: 1,
                    payload: payload.to_vec(),
                };
                emit(now, Response::Property { frame });
            }
            (
                Role::Oracle,
                BugMode::CrashDuringElection
                | BugMode::SilentServiceCrash
                | BugMode::StopsOnDiskError
                // The multi-fault workload's own clean completion, so a screen
                // given long enough to see it really does reach a verdict.
                | BugMode::MultiFault,
            ) if upto.as_nanos() >= 1000 => {
                emit(1000u64.max(now), Response::ApplicationOutcome { code: 0 });
            }
            (Role::Oracle, BugMode::CrashDiskRecovery) if upto.as_nanos() >= 5_000_000 => {
                emit(
                    5_000_000u64.max(now),
                    Response::ApplicationOutcome { code: 0 },
                );
            }
            (Role::Service(1), BugMode::ExitOnShutdown) => {
                // Exit 143 when asked to shut down, or unprompted at t=300.
                if !self.emitted_rare && (self.shutdown_seen || upto.as_nanos() >= 300) {
                    self.emitted_rare = true;
                    emit(now, Response::ApplicationOutcome { code: 143 });
                }
            }
            (Role::Oracle, BugMode::ExitOnShutdown) if upto.as_nanos() >= 1000 => {
                emit(1000u64.max(now), Response::ApplicationOutcome { code: 0 });
            }
            (Role::Service(1), BugMode::NoisyLogThenOracleFailure) => {
                if !self.emitted_milestone && upto.as_nanos() >= 100 {
                    self.emitted_milestone = true;
                    emit(
                        100u64.max(now),
                        Response::ApplicationOutput {
                            stream: Stream::Stdout,
                            bytes: b"panic: background compaction failed\n".to_vec(),
                        },
                    );
                }
            }
            (Role::Oracle, BugMode::NoisyLogThenOracleFailure) if upto.as_nanos() >= 1000 => {
                emit(1000u64.max(now), Response::ApplicationOutcome { code: 1 });
            }
            (Role::Oracle, BugMode::OracleFailsOnlyAtTheBreak) if upto.as_nanos() >= 300 => {
                emit(300u64.max(now), Response::ApplicationOutcome { code: 1 });
            }
            (
                Role::Oracle,
                BugMode::FailsOnCrashAndPanicsLate | BugMode::PanicsLateOnly,
            ) if upto.as_nanos() >= 3_300_000_000 => {
                emit(
                    3_300_000_000u64.max(now),
                    Response::ApplicationOutcome { code: 0 },
                );
            }
            (Role::Oracle, BugMode::OracleFailsBeforeReady)
                if upto.as_nanos() >= 500_000_000 =>
            {
                emit(500_000_000u64.max(now), Response::ApplicationOutcome { code: 1 });
            }
            (
                Role::Oracle,
                BugMode::BusyAfterCrash
                    | BugMode::StaggeredReadyBusyAfterCrash
                    | BugMode::ParkedAfterCrash
                    | BugMode::SlowReadyParked
                    | BugMode::NeverReadyBusyAfterCrash
                    | BugMode::BusyFromBoot,
            ) if upto.as_nanos() >= 3_000_000_000 => {
                emit(3_000_000_000u64.max(now), Response::ApplicationOutcome { code: 0 });
            }
            _ => {}
        }

        // In CrashDuringElection mode, if m1 was crashed inside [150, 210] and rebooted,
        // m1 itself crashes cleanly (unallowed crash -> PropertyViolated / seedbox.no_crashing_processes or fatal).
        // Even simpler: emit a guest property violation on m1!
        if self.role == Role::Service(1)
            && mode == BugMode::CrashDuringElection
            && self.crashed_in_window
            && self.boot >= 1
        {
            emit(
                now,
                Response::Property {
                    frame: seedbox_engine_protocol::property::Frame {
                        session: 1,
                        seq: 1,
                        payload:
                            br#"{"assert":{"id":"split_brain","kind":"never","condition":true}}"#
                                .to_vec(),
                    },
                },
            );
        }

        if self.role == Role::Service(1)
            && mode == BugMode::FailsOnCrashAndPanicsLate
            && self.boot >= 1
        {
            emit(
                now,
                Response::Property {
                    frame: seedbox_engine_protocol::property::Frame {
                        session: 1,
                        seq: 1,
                        payload:
                            br#"{"assert":{"id":"late_panic_bug","kind":"never","condition":true}}"#
                                .to_vec(),
                    },
                },
            );
        }

        if self.role == Role::Service(1)
            && mode == BugMode::CrashDiskRecovery
            && self.boot >= 1
            && !self.emitted_rare
        {
            self.emitted_rare = true;
            emit(
                now,
                Response::Property {
                    frame: seedbox_engine_protocol::property::Frame {
                        session: 1,
                        seq: 1,
                        payload:
                            br#"{"assert":{"id":"crash_disk_bug","kind":"never","condition":true}}"#
                                .to_vec(),
                    },
                },
            );
        }

        if self.role == Role::Service(1)
            && mode == BugMode::StopsOnDiskErrorAndViolatesOnCrash
            && self.boot >= 1
        {
            emit(
                now,
                Response::Property {
                    frame: seedbox_engine_protocol::property::Frame {
                        session: 1,
                        seq: 1,
                        payload:
                            br#"{"assert":{"id":"crash_bug","kind":"never","condition":true}}"#
                                .to_vec(),
                    },
                },
            );
        }

        if self.role == Role::Service(1) && mode == BugMode::MultiFault && self.boot >= 2 {
            emit(
                now,
                Response::Property {
                    frame: seedbox_engine_protocol::property::Frame {
                        session: 1,
                        seq: 1,
                        payload:
                            br#"{"assert":{"id":"double_reboot_bug","kind":"never","condition":true}}"#
                                .to_vec(),
                    },
                },
            );
        }

        if matches!(
            mode,
            BugMode::FailsOnCrashAndPanicsLate | BugMode::PanicsLateOnly
        ) {
            // Whatever else happens, `m1` logs this panic at 2.6s: past the
            // horizon these worlds are judged at, inside the allowance.
            if matches!(self.role, Role::Service(1))
                && !self.emitted_rare
                && upto.as_nanos() >= 2_600_000_000
            {
                self.emitted_rare = true;
                emit(
                    2_600_000_000u64.max(now),
                    Response::ApplicationOutput {
                        stream: Stream::Stdout,
                        bytes: b"thread 'raft' panicked at src/log.rs:42:5: log diverged\n"
                            .to_vec(),
                    },
                );
            }
        }

        if matches!(
            mode,
            BugMode::BusyAfterCrash
                | BugMode::StaggeredReadyBusyAfterCrash
                | BugMode::ParkedAfterCrash
                | BugMode::SlowReadyParked
                | BugMode::NeverReadyBusyAfterCrash
                | BugMode::BusyFromBoot
                | BugMode::FailsOnCrashAndPanicsLate
                | BugMode::PanicsLateOnly
                | BugMode::OracleFailsBeforeReady
        ) {
            // A parked machine charges no machine time: it reports where it
            // stopped, not where it was asked to run to. `m1` stops parking
            // once it has come back from a crash, and spins instead.
            let spinning = matches!(self.role, Role::Service(1))
                && (self.boot >= 1 || mode == BugMode::BusyFromBoot)
                && matches!(
                    mode,
                    BugMode::BusyAfterCrash
                        | BugMode::StaggeredReadyBusyAfterCrash
                        | BugMode::NeverReadyBusyAfterCrash
                        | BugMode::BusyFromBoot
                );
            // When this world has something left to say, it has to be woken for
            // it: a parked machine charges no time and runs nothing.
            let next_word = match mode {
                BugMode::FailsOnCrashAndPanicsLate | BugMode::PanicsLateOnly => match self.role {
                    Role::Service(1) if !self.emitted_rare => Some(2_600_000_000),
                    Role::Oracle => Some(3_300_000_000),
                    _ => None,
                },
                BugMode::OracleFailsBeforeReady => {
                    matches!(self.role, Role::Oracle).then_some(500_000_000)
                }
                _ => (matches!(self.role, Role::Oracle) && now < 3_000_000_000)
                    .then_some(3_000_000_000),
            };
            if !spinning {
                let deadline = if !self.emitted_ready {
                    // Still starting up: wake at the moment it reports ready.
                    Some(at(ready_at))
                } else {
                    next_word.filter(|t| *t > now).map(at)
                };
                return Ok(StopReason::Blocked {
                    reached: at(emitted_upto.get()),
                    deadline,
                });
            }
        }

        Ok(StopReason::BoundaryReached)
    }

    fn snapshot(&mut self) -> Result<Self::Snapshot, Self::Error> {
        let lease = if let Some(quota) = &self.quota {
            let current = quota.live.load(Ordering::SeqCst);
            if current >= quota.limit {
                return Err("PV snapshot store is full (quota exceeded)".into());
            }
            quota.live.fetch_add(1, Ordering::SeqCst);
            Some(Arc::new(QuotaLease(quota.clone())))
        } else {
            None
        };
        Ok(BuggySnapshot {
            node: self.clone(),
            _lease: lease,
        })
    }
}

fn make_driver(mode: BugMode, quota: Option<Arc<LiveQuota>>) -> Driver<BuggyNode> {
    make_driver_with_slice(mode, quota, Duration::from_nanos(10))
}

/// The scripted cluster with an explicit execution slice. A coarser slice keeps
/// a scenario that has to cover milliseconds of simulated time cheap; the
/// nanosecond slice is what the timing-window scenarios need.
fn make_driver_with_slice(
    mode: BugMode,
    quota: Option<Arc<LiveQuota>>,
    slice: Duration,
) -> Driver<BuggyNode> {
    make_driver_full(mode, quota, slice, &["m1", "m2"])
}
/// The same cluster under other service names, as a candidate project that
/// renamed one of its services would come up.
fn make_driver_named(mode: BugMode, slice: Duration, names: &[&str]) -> Driver<BuggyNode> {
    make_driver_full(mode, None, slice, names)
}
fn make_driver_full(
    mode: BugMode,
    quota: Option<Arc<LiveQuota>>,
    slice: Duration,
    names: &[&str],
) -> Driver<BuggyNode> {
    let mut nodes = vec![
        BuggyNode::oracle(mode),
        BuggyNode::service(1, mode, quota.clone()),
        BuggyNode::service(2, mode, quota),
    ]
    .into_iter();
    let mut driver = Driver::new_seeded(
        at(0),
        slice,
        42,
        || Ok(()),
        definition("oracle"),
        names.iter().map(|n| definition(*n)).collect(),
        vec![],
        seedbox_driver::test_support::floor(slice),
        move |_| Ok(nodes.next().unwrap()),
    )
    .unwrap();
    driver.set_engine(engine());
    driver
}

fn restore_driver(
    cp: &Checkpoint<BuggySnapshot>,
) -> Result<Driver<BuggyNode>, seedbox_driver::driver::Error<String>> {
    let mut driver = Driver::from_checkpoint(
        cp,
        || Ok(()),
        |saved: &BuggySnapshot| Ok(saved.node.clone()),
        |_| unreachable!("no spawns"),
    )?;
    driver.set_engine(engine());
    Ok(driver)
}

#[test]
fn scout_and_rewind_finds_election_window_bug_and_reproduces_from_boot() {
    let run = Run::new(
        make_driver(BugMode::CrashDuringElection, None),
        Program::default(),
    )
    .unwrap();
    let cfg = ScoutConfig {
        seed: 7,
        horizon: Duration::from_nanos(400),
        checkpoint_interval: Duration::from_nanos(100),
        lead_time: Duration::from_nanos(20),
        fault_duration: Duration::from_nanos(40),
        probe_window: Duration::from_nanos(120),
        max_probes: 8,
        faults: vec![FaultKind::Crash],
        detector: Detector {
            keywords: vec!["elect".into()],
            cooldown_ns: 50,
            after_ns: 0,
        },
        stop_on_first_failure: true,
        judging: ready_within(Duration::from_nanos(50)),
        ..ScoutConfig::default()
    };

    let report = run_scout(run, &mut restore_driver, &cfg).unwrap();
    assert_eq!(report.events_detected, 1);
    assert_eq!(report.outcome.failures.len(), 1);
    assert_eq!(
        report.outcome.failures[0].kind,
        FailureKind::PropertyViolated {
            property: "split_brain".into()
        }
    );

    // The discovered Program alone reproduces the exact failure from boot!
    let mut cold = Run::new(
        make_driver(BugMode::CrashDuringElection, None),
        Program::new(report.outcome.failures[0].program.delivered().to_vec()).unwrap(),
    )
    .unwrap();
    cold.advance(at(500)).unwrap();
    let cold_fail = seedbox_search::detect_failure(&cold).expect("cold replay must fail");
    assert_eq!(cold_fail.kind, report.outcome.failures[0].kind);
}

#[test]
fn shrinker_minimizes_noisy_program_to_single_causal_fault() {
    let mut run = Run::new(
        make_driver(BugMode::CrashDuringElection, None),
        Program::default(),
    )
    .unwrap();
    run.advance(at(30)).unwrap();
    let anchor = run.save().unwrap();
    drop(run);

    // Build a noisy 10-input program (5 fault pairs): only the 3rd pair
    // (crash m1 at 180, reboot at 260) is causal!
    let noisy = vec![
        Input::action(
            at(50),
            key("n1-start"),
            Action::Pause(Target::Name("m2".into())),
        ),
        Input::action(
            at(70),
            key("n1-end"),
            Action::Resume(Target::Name("m2".into())),
        ),
        Input::action(
            at(90),
            key("n2-start"),
            Action::Crash(Target::Name("m2".into())),
        ),
        Input::action(
            at(120),
            key("n2-end"),
            Action::Reboot(Target::Name("m2".into())),
        ),
        Input::action(
            at(180),
            key("causal-start"),
            Action::Crash(Target::Name("m1".into())),
        ),
        Input::action(
            at(260),
            key("causal-end"),
            Action::Reboot(Target::Name("m1".into())),
        ),
        Input::action(
            at(300),
            key("n4-start"),
            Action::Pause(Target::Name("m2".into())),
        ),
        Input::action(
            at(340),
            key("n4-end"),
            Action::Resume(Target::Name("m2".into())),
        ),
        Input::action(
            at(360),
            key("n5-start"),
            Action::Crash(Target::Name("m2".into())),
        ),
        Input::action(
            at(390),
            key("n5-end"),
            Action::Reboot(Target::Name("m2".into())),
        ),
    ];

    let mut failing = anchor.restore(&mut restore_driver).unwrap();
    failing.replace_pending(noisy).unwrap();
    failing.advance(at(450)).unwrap();
    let failure = seedbox_search::detect_failure(&failing).expect("noisy program fails");
    drop(failing);

    let report = shrink(
        &anchor,
        &failure,
        &mut restore_driver,
        &ShrinkConfig {
            observation: Observation::at(at(450)),
            min_duration: Duration::from_nanos(10),
            ..ShrinkConfig::default()
        },
    )
    .unwrap();

    assert_eq!(report.original_inputs, 10);
    assert_eq!(
        report.minimized_inputs, 2,
        "must shrink 10 inputs down to the 1 causal crash+reboot pair"
    );
    let keys: Vec<&str> = report
        .failure
        .program
        .delivered()
        .iter()
        .map(|i| i.key.as_str())
        .collect();
    assert_eq!(keys, ["causal-start", "causal-end"]);
    // Duration should also have tightened from 80ns down toward min_duration (10ns)!
    let t0 = report.failure.program.delivered()[0].at.as_nanos();
    let t1 = report.failure.program.delivered()[1].at.as_nanos();
    assert!(
        t1 - t0 < 80,
        "expected shortened duration, got {}ns",
        t1 - t0
    );

    // Verify cold replay from boot reproduces the exact failure!
    let mut cold = Run::new(
        make_driver(BugMode::CrashDuringElection, None),
        Program::new(report.failure.program.delivered().to_vec()).unwrap(),
    )
    .unwrap();
    assert_ne!(cold.advance(at(450)).unwrap(), Stop::Watched);
    assert_eq!(
        seedbox_search::detect_failure(&cold).unwrap().kind,
        failure.kind
    );
}

#[test]
fn guided_multiverse_explore_finds_multi_fault_bug_and_handles_store_eviction() {
    // Allow only 6 live service snapshots (3 branches * 2 services) so
    // exploring deeper forces QuotaExceeded and automatic branch eviction.
    let quota = Arc::new(LiveQuota {
        live: AtomicUsize::new(0),
        limit: 6,
    });
    let run = Run::new(
        make_driver(BugMode::MultiFault, Some(quota)),
        Program::default(),
    )
    .unwrap();

    let cfg = ExploreConfig {
        seed: 13,
        budget: 40,
        max_depth: 4,
        max_frontier: 4,
        step_window: Duration::from_nanos(100),
        fault_duration_min: Duration::from_nanos(20),
        fault_duration_max: Duration::from_nanos(40),
        max_faults_per_step: 1,
        faults: vec![FaultKind::Crash],
        stop_on_first_failure: true,
        auto_shrink: true,
        judging: ready_within(Duration::from_nanos(50)),
        ..ExploreConfig::default()
    };

    let report = explore(run, &mut restore_driver, &cfg).unwrap();
    assert!(
        !report.outcome.failures.is_empty(),
        "multiverse search must discover the 2-step multi-fault bug (steps={})",
        report.outcome.probes.len()
    );
    assert!(report.max_depth_reached >= 2);
    assert!(report.outcome.unique_features >= 3);
    // Because auto_shrink is enabled, we also get a minimized reproducer!
    assert_eq!(report.outcome.shrunk.len(), 1);
    assert!(report.outcome.shrunk[0].minimized_inputs <= report.outcome.shrunk[0].original_inputs);
}

#[test]
fn reallocation_and_plain_arms_find_election_bug_and_shrink() {
    assert_eq!(
        FaultKind::parse_list("crash,disk-eio,disk-corrupt,disk-latency,disk-flush-eio,preempt")
            .unwrap(),
        vec![
            FaultKind::Crash,
            FaultKind::DiskEio,
            FaultKind::DiskCorrupt,
            FaultKind::DiskLatency,
            FaultKind::DiskFlushEio,
            FaultKind::Preempt,
        ]
    );

    let run = Run::new(
        make_driver(BugMode::CrashDuringElection, None),
        Program::default(),
    )
    .unwrap();
    let cfg = ScoutConfig {
        seed: 19,
        horizon: Duration::from_nanos(400),
        checkpoint_interval: Duration::from_nanos(100),
        lead_time: Duration::from_nanos(20),
        fault_duration: Duration::from_nanos(40),
        probe_window: Duration::from_nanos(120),
        max_probes: 12,
        faults: vec![FaultKind::Pause, FaultKind::Crash],
        detector: Detector {
            keywords: vec!["elect".into()],
            cooldown_ns: 50,
            after_ns: 0,
        },
        stop_on_first_failure: false,
        auto_shrink: true,
        reallocate: true,
        judging: ready_within(Duration::from_nanos(50)),
        ..ScoutConfig::default()
    };

    let report = run_scout(run, &mut restore_driver, &cfg).unwrap();
    assert!(
        !report.outcome.failures.is_empty(),
        "reallocation must hit the election crash window"
    );
    assert_eq!(
        report.outcome.first_hit.map(|hit| hit.step),
        report
            .outcome
            .probes
            .iter()
            .position(|probe| probe.failed())
    );
    assert_eq!(report.outcome.shrunk.len(), 1);
    assert!(report.outcome.shrunk[0].minimized_inputs <= 2);

    // Also verify run_plain finds it when sampling across the horizon.
    let plain_run = Run::new(
        make_driver(BugMode::CrashDuringElection, None),
        Program::default(),
    )
    .unwrap();
    let plain_cfg = ScoutConfig {
        seed: 3,
        horizon: Duration::from_nanos(250),
        faults: vec![FaultKind::Crash],
        max_probes: 24,
        stop_on_first_failure: true,
        auto_shrink: true,
        ..cfg
    };
    let plain_report =
        seedbox_search::scout::run_plain(plain_run, &mut restore_driver, &plain_cfg).unwrap();
    assert!(
        !plain_report.outcome.failures.is_empty(),
        "informed plain baseline must hit the election window within 24 probes"
    );
    assert_eq!(
        plain_report.outcome.first_hit.map(|hit| hit.step),
        plain_report
            .outcome
            .probes
            .iter()
            .position(|probe| probe.failed())
    );
}

#[test]
fn depth2_chain_screens_healthy_roots_and_finds_multi_fault_recovery_bug() {
    // In MultiFault mode, m1 emits "rare recovery state entered" on boot 1
    // (healthy under empty-suffix screen!), and triggers double_reboot_bug on boot 2.
    // Stage 1 crashes m1 once -> empty-suffix screen PASSES and promotes root ->
    // Stage 2 rewinds just before "rare recovery state" and crashes m1 a second time!
    let run = Run::new(make_driver(BugMode::MultiFault, None), Program::default()).unwrap();
    let cfg = seedbox_search::chain::ChainConfig {
        seed: 5,
        horizon: Duration::from_nanos(300),
        checkpoint_interval: Duration::from_nanos(40),
        lead_time: Duration::from_nanos(10),
        fault_duration: Duration::from_nanos(20),
        recovery_window: Duration::from_nanos(120),
        // Long enough for the empty-suffix screen to reach the workload's clean
        // exit at t=1000, so a promoted root is one whose screen actually
        // passed rather than one that merely had not failed yet.
        probe_window: Duration::from_nanos(1_200),
        stage1_candidates: 4,
        max_stage1_roots: 2,
        stage2_probes: 16,
        faults: vec![FaultKind::Crash],
        detector: Detector {
            keywords: vec!["rare".into(), "recover".into()],
            cooldown_ns: 20,
            after_ns: 0,
        },
        stop_on_first_failure: true,
        auto_shrink: true,
        judging: ready_within(Duration::from_nanos(50)),
        ..seedbox_search::chain::ChainConfig::default()
    };

    let report = seedbox_search::chain::run_chain(run, &mut restore_driver, &cfg).unwrap();
    assert!(
        report.stage1_promoted >= 1,
        "a depth-1 root that survives the empty-suffix screen must be promoted (screened={}, stage0_events={})",
        report.stage1_screened,
        report.stage0_events
    );
    assert!(
        report
            .outcome
            .probes
            .iter()
            .any(|p| p.depth == 1 && p.verdict.decided && !p.failed()),
        "the screen that promoted a root reached a clean exit: {:?}",
        report
            .outcome
            .probes
            .iter()
            .map(|p| (p.depth, p.verdict.decided, p.failed()))
            .collect::<Vec<_>>()
    );
    assert!(
        !report.outcome.failures.is_empty(),
        "Stage 2 must find the second-crash bug behind the healthy root"
    );
    assert_eq!(
        report.outcome.first_hit.map(|hit| hit.step),
        report
            .outcome
            .probes
            .iter()
            .position(|probe| probe.failed())
    );
    assert_eq!(
        report.outcome.failures[0].kind,
        FailureKind::PropertyViolated {
            property: "double_reboot_bug".into()
        }
    );
    // Stage 2 looks back into the recovery that follows fault #1. Its own
    // look-back offset can place fault #2 before fault #1 has finished healing,
    // but never before the post-fault checkpoints it rewinds into, which start
    // one settle after the depth-1 fault was injected.
    let screened: Vec<Timestamp> = report
        .outcome
        .probes
        .iter()
        .filter(|p| p.depth == 1)
        .map(|p| p.rewind_to)
        .collect();
    let earliest_root = screened
        .iter()
        .copied()
        .min()
        .expect("a depth-1 root was screened");
    for probe in report.outcome.probes.iter().filter(|p| p.depth == 2) {
        assert!(
            probe.rewind_to > earliest_root,
            "a depth-2 probe rewinds into a post-fault checkpoint of its root, which is after \
             that root's own fault at {earliest_root:?}: {:?}",
            probe.rewind_to
        );
        assert!(
            probe.fault_label.contains(" -> "),
            "a depth-2 probe carries both faults: {}",
            probe.fault_label
        );
    }
    // Also test FaultKind::clean_db and new network/topology fault kinds parse cleanly.
    assert_eq!(
        FaultKind::parse_list(
            "asym-partition,net-shape,tcp-reset,quorum-split,bridge,client-minority,peer-delay,drop-conn,crash-recovery"
        )
        .unwrap(),
        vec![
            FaultKind::AsymPartition,
            FaultKind::NetShape,
            FaultKind::TcpReset,
            FaultKind::QuorumSplit,
            FaultKind::BridgePartition,
            FaultKind::ClientMinority,
            FaultKind::PeerDelay,
            FaultKind::DropConn,
            FaultKind::CrashRecovery,
        ]
    );
}

#[test]
fn bisect_isolates_exact_point_of_no_return_window() {
    // Crash m1 at t=180 (inside [150, 210]) and reboot at t=240 -> triggers split_brain!
    // Cutting before t=180 heals cleanly (SAFE); cutting after t=180 is already broken (BROKEN).
    let prog = Program::new(vec![
        Input::action(
            at(180),
            key("c-start"),
            Action::Crash(Target::Name("m1".into())),
        ),
        Input::action(
            at(240),
            key("c-end"),
            Action::Reboot(Target::Name("m1".into())),
        ),
    ])
    .unwrap();
    let run = Run::new(make_driver(BugMode::CrashDuringElection, None), prog).unwrap();
    let services = vec!["m1".to_owned(), "m2".to_owned()];
    let cfg = seedbox_search::bisect::BisectConfig {
        // Long enough for a healed branch to reach the oracle's clean exit at
        // t=1000: a recovery check that merely does not fail decides nothing.
        target: Observation::at(at(1100)),
        checkpoint_interval: Duration::from_nanos(40),
        resolution: Duration::from_nanos(10),
        recover_settle: Duration::from_nanos(10),
        max_steps: 12,
        ..seedbox_search::bisect::BisectConfig::default()
    };
    let report = seedbox_search::bisect::bisect_point_of_no_return(
        run,
        &mut restore_driver,
        &services,
        &cfg,
    )
    .unwrap();
    assert!(
        report.safe_at.as_nanos() <= 180 && report.broken_at.as_nanos() >= 180,
        "point of no return [{}, {}] must bracket the causal crash at 180ns",
        report.safe_at.as_nanos(),
        report.broken_at.as_nanos()
    );
    assert!(
        report.broken_at.as_nanos() - report.safe_at.as_nanos() <= 10,
        "window width must be <= resolution (10ns)"
    );
    assert_eq!(
        report.window,
        seedbox_search::bisect::Window::Measured,
        "every cut bounding the window must have been decided"
    );

    // Also verify METRIC watermarks award novelty when a new peak is observed.
    let mut nov = seedbox_search::signals::Novelty::new();
    let empty = std::collections::BTreeSet::new();
    let mut m1 = std::collections::BTreeMap::new();
    m1.insert("replica_lag".to_owned(), 10);
    let s1 = nov.observe_with_metrics(&empty, &m1);
    assert_eq!(s1.brand_new, 1);
    let s2 = nov.observe_with_metrics(&empty, &m1);
    assert_eq!(s2.brand_new, 0);
    m1.insert("replica_lag".to_owned(), 25);
    let s3 = nov.observe_with_metrics(&empty, &m1);
    assert_eq!(s3.brand_new, 1);
}

#[test]
fn crash_disk_modes_parse_and_roundtrip_reproducer() {
    use seedbox_driver::pv::{CrashDiskMode, DeviceFault};
    use seedbox_search::faults::{build_crash_disk_span, FaultKind};
    use seedbox_search::repro::SavedInput;

    let kinds =
        FaultKind::parse_list("crash-prefix,crash-suffix,crash-drop-window,crash-tear4k").unwrap();
    assert_eq!(
        kinds,
        vec![
            FaultKind::CrashPrefix,
            FaultKind::CrashSuffix,
            FaultKind::CrashDropWindow,
            FaultKind::CrashTear4k,
        ]
    );

    let mut driver = make_driver(BugMode::CrashDuringElection, None);
    let view = driver.with_barrier(|b| b.view()).unwrap();
    let svc_id = view.machines[1].id;
    let span = build_crash_disk_span(
        svc_id,
        CrashDiskMode::Tear4k { keep_upper: false },
        Timestamp::from_nanos(1_000_000),
        Duration::from_millis(50),
        "cd1",
    )
    .unwrap();
    let inputs = span.into_inputs();
    assert_eq!(inputs.len(), 4);
    let services = vec!["n1".to_owned(), "n2".to_owned()];
    let saved: Vec<SavedInput> = inputs
        .iter()
        .map(|i| SavedInput::from_input(i, &services).unwrap())
        .collect();
    let json = serde_json::to_string(&saved).unwrap();
    let decoded: Vec<SavedInput> = serde_json::from_str(&json).unwrap();
    let restored: Vec<Input> = decoded
        .iter()
        .map(|s| s.into_input(&services).unwrap())
        .collect();
    assert_eq!(restored.len(), 4);
    match &restored[0].what {
        seedbox_branch::What::Action {
            action:
                Action::DeviceFault {
                    fault: DeviceFault::CrashDisk { mode },
                    ..
                },
            ..
        } => assert_eq!(*mode, CrashDiskMode::Tear4k { keep_upper: false }),
        other => panic!("unexpected restored input: {other:?}"),
    }
}

#[test]
fn wire_coverage_footprint_and_pct_preempt_work_end_to_end() {
    use seedbox_driver::driver::WorldFootprint;
    use seedbox_search::faults::{build_fault, FaultKind};
    use seedbox_search::signals::Novelty;

    let parsed = FaultKind::parse_list("pct-preempt,pct").unwrap();
    assert_eq!(parsed, vec![FaultKind::PctPreempt, FaultKind::PctPreempt]);

    let mut driver = make_driver(BugMode::CrashDuringElection, None);
    let view = driver.with_barrier(|b| b.view()).unwrap();
    let svc_id = view.machines[1].id;
    let mut rng = seedbox_search::Rng::new(7);
    let span = build_fault(
        FaultKind::PctPreempt,
        svc_id,
        &[svc_id],
        Timestamp::from_nanos(1_000_000_000),
        Duration::from_millis(400),
        "pct1",
        &mut rng,
    )
    .unwrap();
    // A generated fault finishes when its own last input says so, not when the
    // duration it was asked for runs out: a PCT burst is milliseconds inside a
    // 400ms request, so anything watching for the recovery has to ask the span.
    assert!(
        span.ends_at() < Timestamp::from_nanos(1_000_000_000 + 400_000_000),
        "a pct-preempt span ends with its last burst, not at its nominal end: {:?}",
        span.ends_at()
    );
    let inputs = span.into_inputs();
    assert!(
        inputs.len() >= 2 && inputs.len().is_multiple_of(2) && inputs.len() <= 6,
        "PCT preempt must emit 2*d (d in 1..=3) paired install/heal inputs, got {}",
        inputs.len()
    );

    // A crash-recovery span can finish *after* its nominal end instead: two
    // downtimes and a boot window do not fit inside a 40ms request.
    let recovery = build_fault(
        FaultKind::CrashRecovery,
        svc_id,
        &[svc_id],
        Timestamp::from_nanos(1_000_000_000),
        Duration::from_millis(40),
        "cr1",
        &mut rng,
    )
    .unwrap();
    assert!(
        recovery.ends_at() > Timestamp::from_nanos(1_000_000_000 + 40_000_000),
        "a crash-recovery span reboots at its own pace, past its nominal end: {:?}",
        recovery.ends_at()
    );

    // Wire-protocol edge coverage & post-heal residual footprint IJON watermarks.
    let mut nov = Novelty::new();
    let empty_f = std::collections::BTreeSet::new();
    let empty_m = std::collections::BTreeMap::new();
    let fp1 = WorldFootprint {
        open_connections: 4,
        in_flight_frames: 2,
        total_delivered: 100,
        total_dropped: 1,
        per_machine_sent: vec![10, 40, 40, 38],
        wire_edges: vec![(0x1234, 1), (0x5678, 2)],
        ..WorldFootprint::default()
    };
    let s1 = nov.observe_with_footprint(&empty_f, &empty_m, Some(&fp1));
    assert!(s1.brand_new >= 5, "expected new edges + watermarks");
    assert_eq!(nov.unique_wire_edges(), 2);

    // Identical footprint yields zero new novelty.
    let s2 = nov.observe_with_footprint(&empty_f, &empty_m, Some(&fp1));
    assert_eq!(s2.brand_new, 0);

    // New hit-count bucket on an existing edge + higher open_connections watermark awards novelty.
    let fp2 = WorldFootprint {
        open_connections: 9,
        wire_edges: vec![(0x1234, 4), (0x9abc, 1)],
        ..fp1
    };
    let s3 = nov.observe_with_footprint(&empty_f, &empty_m, Some(&fp2));
    assert!(s3.brand_new >= 3);
    assert_eq!(nov.unique_wire_edges(), 3);
}

/// A finding only a runtime oracle can see must survive the whole reproducer
/// pipeline: the saved file has to carry the oracle configuration, shrinking
/// has to minimize against the same oracle, and a cold replay has to re-judge
/// it the same way. Using the bare detector anywhere in that chain reports the
/// finding as not reproduced.
#[test]
fn runtime_oracle_finding_is_shrunk_saved_and_replayed_with_its_own_oracles() {
    use seedbox_search::{general_oracles::GeneralOracleConfig, repro::Reproducer};

    let services = vec!["m1".to_owned(), "m2".to_owned()];
    let judging = Judging {
        oracles: GeneralOracleConfig {
            check_service_health: true,
            ..GeneralOracleConfig::default()
        },
        ..Judging::default()
    };

    let mut run = Run::new(
        make_driver(BugMode::SilentServiceCrash, None),
        Program::default(),
    )
    .unwrap();
    run.advance(at(30)).unwrap();
    let anchor = run.save().unwrap();
    drop(run);

    // Five fault pairs; only the m1 crash+reboot makes m1 panic in its log.
    let noisy = vec![
        Input::action(
            at(50),
            key("n1-start"),
            Action::Pause(Target::Name("m2".into())),
        ),
        Input::action(
            at(70),
            key("n1-end"),
            Action::Resume(Target::Name("m2".into())),
        ),
        Input::action(
            at(90),
            key("n2-start"),
            Action::Crash(Target::Name("m2".into())),
        ),
        Input::action(
            at(120),
            key("n2-end"),
            Action::Reboot(Target::Name("m2".into())),
        ),
        Input::action(
            at(180),
            key("causal-start"),
            Action::Crash(Target::Name("m1".into())),
        ),
        Input::action(
            at(260),
            key("causal-end"),
            Action::Reboot(Target::Name("m1".into())),
        ),
        Input::action(
            at(300),
            key("n4-start"),
            Action::Pause(Target::Name("m2".into())),
        ),
        Input::action(
            at(340),
            key("n4-end"),
            Action::Resume(Target::Name("m2".into())),
        ),
    ];

    let mut failing = anchor.restore(&mut restore_driver).unwrap();
    failing.replace_pending(noisy).unwrap();
    failing.advance(at(1100)).unwrap();
    assert!(
        seedbox_search::detect_failure(&failing).is_none(),
        "the oracle exits 0: only the service-health oracle sees this failure"
    );
    let failure = judging
        .detect(&mut failing)
        .unwrap()
        .0
        .expect("service health oracle fires");
    assert!(matches!(failure.kind, FailureKind::ServiceUnhealthy { .. }));
    drop(failing);

    let report = shrink(
        &anchor,
        &failure,
        &mut restore_driver,
        &ShrinkConfig {
            observation: Observation::at(at(1100)),
            judging: judging.clone(),
            min_duration: Duration::from_nanos(10),
            ..ShrinkConfig::default()
        },
    )
    .unwrap();
    assert_eq!(report.original_inputs, 8);
    assert_eq!(
        report.minimized_inputs, 2,
        "shrinking must evaluate candidates with the oracle that found the failure"
    );

    let repro = Reproducer::from_failure(1, false, &judging, &services, &report.failure).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("bucket-01.json");
    repro.write_json(&path).unwrap();
    let loaded = Reproducer::read_json(&path).unwrap();
    assert!(loaded.oracles.check_service_health);

    // Replay exactly as the `replay` tool does: cold boot, the saved program,
    // and the saved judging taking the run to its saved observation point.
    let mut cold = Run::new(
        make_driver(BugMode::SilentServiceCrash, None),
        loaded.to_program(&services).unwrap(),
    )
    .unwrap();
    let replayed = loaded
        .judging()
        .observe(&mut cold, loaded.observation())
        .unwrap()
        .failure
        .expect("saved reproducer must reproduce under its own oracles");
    assert!(
        seedbox_search::detect_failure(&cold).is_none(),
        "the bare detector is what made saved oracle findings look unreproducible"
    );
    assert!(loaded.matches(&replayed));
}

/// `--faults client-minority` partitions the oracle machine away from the
/// majority, so the saved program names machine index 0. A finding from that
/// fault is only reproducible if the file resolves index 0 back to the oracle,
/// which is what cold verification now replays.
#[test]
fn a_client_minority_reproducer_resolves_the_oracle_and_replays() {
    use seedbox_driver::driver::{MachineId, Target as DriverTarget};
    use seedbox_search::{
        faults::{build_fault_with_connections, FaultKind},
        repro::Reproducer,
    };

    let mut driver = make_driver(BugMode::CrashDuringElection, None);
    let view = driver.with_barrier(|b| b.view()).unwrap();
    let peers: Vec<_> = view.machines.iter().skip(1).map(|m| m.id).collect();
    let mut rng = seedbox_search::Rng::new(3);
    let span = build_fault_with_connections(
        FaultKind::ClientMinority,
        peers[0],
        &peers,
        &[],
        2_000_000,
        at(100),
        Duration::from_nanos(60),
        "cm1",
        &mut rng,
    )
    .expect("client-minority span");
    let program = Program::new(span.into_inputs()).unwrap();

    let services = vec!["m1".to_owned(), "m2".to_owned()];
    let failure = seedbox_search::Failure {
        at: at(200),
        kind: FailureKind::OracleFailed { code: 1 },
        program,
        detail: "client minority".into(),
        oracle_tail: Vec::new(),
        service_alerts: Vec::new(),
        oracle_class: None,
        observed: Observation::at(at(500)),
    };
    let repro =
        Reproducer::from_failure(4, false, &Judging::default(), &services, &failure).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("bucket-01.json");
    repro.write_json(&path).unwrap();
    let loaded = Reproducer::read_json(&path).expect("saved reproducer reads back");

    let replayed = loaded
        .to_program(&services)
        .expect("the saved partition must resolve against this project's services");
    let partition_targets: Vec<DriverTarget> = replayed
        .pending()
        .iter()
        .filter_map(|i| match &i.what {
            seedbox_branch::What::Action {
                action: Action::Partition { left, .. },
                ..
            } => Some(left.clone()),
            _ => None,
        })
        .next()
        .expect("a partition input");
    assert!(
        partition_targets.contains(&DriverTarget::Machine(MachineId::ORACLE)),
        "the oracle side of the partition must survive the file: {partition_targets:?}"
    );

    // The decoded program is the one every tool runs, so it has to drive a real
    // world from a cold boot.
    let mut cold = Run::new(make_driver(BugMode::CrashDuringElection, None), replayed).unwrap();
    cold.advance(loaded.until()).expect("decoded program runs");
}

/// A fault this world cannot make — here one that needs a third service — must
/// not use up the budget: every probe asked for is still run, with faults the
/// world can make.
#[test]
fn an_impossible_fault_does_not_spend_the_probe_budget() {
    // The clean run has one event, so there are two pairs and one is possible.
    for (reallocate, probes) in [(false, 1), (true, 24)] {
        for seed in 0..8 {
            let config = ScoutConfig {
                seed,
                reallocate,
                horizon: Duration::from_nanos(900),
                max_probes: probes,
                ..budget_config(vec![FaultKind::BridgePartition, FaultKind::Pause])
            };
            let driver = make_driver(BugMode::CrashDuringElection, None);
            let run = Run::new(driver, Program::default()).unwrap();
            let report = run_scout(run, &mut restore_driver, &config).unwrap();
            assert_eq!(report.events_detected, 1);
            // The clean walk is the first record.
            assert_eq!(report.outcome.probes.len() - 1, probes, "seed {seed}");
        }
    }
}

/// A budget smaller than the menu must still reach every fault over a few
/// seeds, and the same seed must probe the same ones in the same order.
#[test]
fn scout_reaches_the_whole_menu_across_seeds() {
    let menu = [FaultKind::Pause, FaultKind::Crash, FaultKind::Partition];
    let probed = |seed| {
        let config = ScoutConfig {
            seed,
            max_probes: 2,
            ..budget_config(menu.to_vec())
        };
        let driver = make_driver(BugMode::CrashDuringElection, None);
        let run = Run::new(driver, Program::default()).unwrap();
        let report = run_scout(run, &mut restore_driver, &config).unwrap();
        // The clean walk is the first record.
        report.outcome.probes[1..]
            .iter()
            .map(|probe| probe.fault_label.clone())
            .collect::<Vec<_>>()
    };
    // A label is the kind, then the machine it drew in parentheses.
    let first: std::collections::BTreeSet<String> = (0..8)
        .map(|seed| probed(seed)[0].split('(').next().unwrap().to_owned())
        .collect();
    assert_eq!(first.len(), menu.len(), "{first:?}");
    assert_eq!(probed(3), probed(3));
}

/// `plain` places faults across a horizon that can be much longer than the
/// workload. A fault placed after the workload's end is never injected, so a
/// probe with one is a clean run reported as a survived fault.
#[test]
fn plain_places_every_fault_while_the_workload_runs() {
    use seedbox_search::scout::run_plain;
    let config = ScoutConfig {
        // The oracle exits at t=1000, and the run ends at the barrier after.
        horizon: Duration::from_nanos(10_000),
        max_probes: 24,
        // The bridge partition needs a third service, and must cost no probe.
        ..budget_config(vec![FaultKind::BridgePartition, FaultKind::Pause])
    };
    let run = Run::new(
        make_driver(BugMode::CrashDuringElection, None),
        Program::default(),
    )
    .unwrap();
    let report = run_plain(run, &mut restore_driver, &config).unwrap();
    assert_eq!(report.outcome.probes.len() - 1, 24);
    for probe in &report.outcome.probes {
        assert!(probe.rewind_to < at(1010), "{probe:?}");
    }
    assert!(
        report.outcome.probes[0].verdict.decided,
        "the clean walk was seen to finish"
    );

    // A workload that fails with no fault at all is the clean walk's finding,
    // reported once however the later faults are placed.
    let mode = BugMode::NoisyLogThenOracleFailure;
    let run = Run::new(make_driver(mode, None), Program::default()).unwrap();
    let report = run_plain(run, &mut restore_driver, &config).unwrap();
    assert!(report.outcome.probes[0].failed());
    let failed = report.outcome.probes.iter().filter(|p| p.failed()).count();
    assert_eq!(report.outcome.failures.len(), failed);
}

fn budget_config(faults: Vec<FaultKind>) -> ScoutConfig {
    ScoutConfig {
        checkpoint_interval: Duration::from_nanos(100),
        lead_time: Duration::from_nanos(20),
        fault_duration: Duration::from_nanos(40),
        probe_window: Duration::from_nanos(2_000),
        faults,
        stop_on_first_failure: false,
        auto_shrink: false,
        judging: ready_within(Duration::from_nanos(50)),
        ..ScoutConfig::default()
    }
}

/// A document from another reproducer version is refused by its version, not by
/// whichever field a later version happened to add.
#[test]
fn a_reproducer_from_another_version_is_refused_by_version() {
    use seedbox_search::repro::Reproducer;

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("old.json");
    std::fs::write(&path, r#"{"version":2,"seed":1,"inputs":[]}"#).unwrap();
    let err = Reproducer::read_json(&path).unwrap_err();
    assert!(err.contains("version 2"), "{err}");
}

/// The same pipeline on an ordinary oracle-visible failure, so threading the
/// runtime oracles through has not disturbed the common case.
#[test]
fn property_violation_reproducer_round_trips_and_replays() {
    use seedbox_search::repro::Reproducer;

    let services = vec!["m1".to_owned(), "m2".to_owned()];
    let judging = Judging::default();
    let run = Run::new(
        make_driver(BugMode::CrashDuringElection, None),
        Program::default(),
    )
    .unwrap();
    let cfg = ScoutConfig {
        seed: 7,
        horizon: Duration::from_nanos(400),
        checkpoint_interval: Duration::from_nanos(100),
        lead_time: Duration::from_nanos(20),
        fault_duration: Duration::from_nanos(40),
        probe_window: Duration::from_nanos(120),
        max_probes: 8,
        faults: vec![FaultKind::Crash],
        detector: Detector {
            keywords: vec!["elect".into()],
            cooldown_ns: 50,
            after_ns: 0,
        },
        stop_on_first_failure: true,
        judging: ready_within(Duration::from_nanos(50)),
        ..ScoutConfig::default()
    };
    let report = run_scout(run, &mut restore_driver, &cfg).unwrap();
    let failure = report
        .outcome
        .failures
        .first()
        .expect("scout finds the bug");

    let repro = Reproducer::from_failure(cfg.seed, false, &judging, &services, failure).unwrap();
    // The file keeps the horizon the probe observed the failure at. A window
    // recomputed from the failure's timestamp would run seconds past the end of
    // the probe that found it, which is a different question.
    assert_eq!(repro.until_ns, failure.observed.until.as_nanos());
    assert!(!repro.judge_invoked, "this arm has no finish breakpoint");
    let probe_end = report
        .outcome
        .probes
        .iter()
        .map(|p| p.rewind_to.as_nanos() + cfg.probe_window.as_nanos() as u64)
        .max()
        .expect("a probe ran");
    assert!(
        repro.until_ns <= probe_end,
        "saved horizon {} must be a probe horizon, not {probe_end} plus a bolted-on window",
        repro.until_ns,
    );
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("repro.json");
    repro.write_json(&path).unwrap();
    let loaded = Reproducer::read_json(&path).unwrap();

    let mut cold = Run::new(
        make_driver(BugMode::CrashDuringElection, None),
        loaded.to_program(&services).unwrap(),
    )
    .unwrap();
    let replayed = loaded
        .judging()
        .observe(&mut cold, loaded.observation())
        .unwrap()
        .failure
        .expect("replays");
    assert_eq!(Some(&replayed.kind), loaded.failure_kind.as_ref());
}

/// A fault this world cannot make — here one that needs a third service — must
/// not use up either stage's budget.
#[test]
fn an_impossible_fault_does_not_spend_a_chains_budget() {
    for seed in 0..8 {
        let run = Run::new(make_driver(BugMode::MultiFault, None), Program::default()).unwrap();
        let cfg = seedbox_search::chain::ChainConfig {
            seed,
            horizon: Duration::from_nanos(300),
            checkpoint_interval: Duration::from_nanos(40),
            lead_time: Duration::from_nanos(10),
            fault_duration: Duration::from_nanos(20),
            recovery_window: Duration::from_nanos(120),
            probe_window: Duration::from_nanos(1_200),
            stage1_candidates: 1,
            stage2_probes: 24,
            faults: vec![FaultKind::BridgePartition, FaultKind::Crash],
            stop_on_first_failure: false,
            auto_shrink: false,
            judging: ready_within(Duration::from_nanos(50)),
            ..seedbox_search::chain::ChainConfig::default()
        };
        let report = seedbox_search::chain::run_chain(run, &mut restore_driver, &cfg).unwrap();
        assert_eq!(report.stage1_screened, 1, "seed {seed}");
        assert_eq!(report.stage2_probes, 24, "seed {seed}");
    }
}

/// A step whose first draw is a fault this world cannot make — here one that
/// needs a third service — still injects one it can.
#[test]
fn every_explore_step_injects_a_fault() {
    for seed in 0..8 {
        // The oracle fails in every run, so every step reports its program.
        let mode = BugMode::NoisyLogThenOracleFailure;
        let run = Run::new(make_driver(mode, None), Program::default()).unwrap();
        let cfg = ExploreConfig {
            seed,
            budget: 12,
            step_window: Duration::from_nanos(1_200),
            fault_duration_min: Duration::from_nanos(20),
            fault_duration_max: Duration::from_nanos(60),
            faults: vec![FaultKind::BridgePartition, FaultKind::Pause],
            stop_on_first_failure: false,
            auto_shrink: false,
            judging: ready_within(Duration::from_nanos(50)),
            ..ExploreConfig::default()
        };
        let report = explore(run, &mut restore_driver, &cfg).unwrap();
        // The first is the run without a fault.
        assert_eq!(report.outcome.failures.len(), 13);
        for failure in &report.outcome.failures[1..] {
            assert!(!failure.program.delivered().is_empty(), "seed {seed}");
        }
    }
}

/// `explore` over the scripted world whose oracle fails even without a fault.
fn explore_failing_world(
    coverage: CoverageConfig,
    stop_on_first_failure: bool,
) -> seedbox_search::explore::ExploreReport {
    let mode = BugMode::NoisyLogThenOracleFailure;
    let run = Run::new(make_driver(mode, None), Program::default()).unwrap();
    let cfg = ExploreConfig {
        budget: 6,
        max_depth: 2,
        step_window: Duration::from_nanos(600),
        fault_duration_min: Duration::from_nanos(20),
        fault_duration_max: Duration::from_nanos(60),
        faults: vec![FaultKind::Pause, FaultKind::Partition],
        stop_on_first_failure,
        auto_shrink: false,
        coverage,
        judging: ready_within(Duration::from_nanos(50)),
        ..ExploreConfig::default()
    };
    explore(run, &mut restore_driver, &cfg).unwrap()
}

/// Recording coverage without asking it to guide anything is only a report:
/// the same steps, scores and features as without it.
#[test]
fn a_coverage_dump_does_not_change_the_search() {
    let plain = explore_failing_world(CoverageConfig::default(), false);
    let dump = CoverageConfig {
        dump: true,
        ..Default::default()
    };
    let dumped = explore_failing_world(dump, false);
    assert!(dumped.outcome.coverage.blocks() > 0);
    let shape = |report: &seedbox_search::explore::ExploreReport| {
        let programs: Vec<_> = report
            .outcome
            .failures
            .iter()
            .map(|f| f.program.clone())
            .collect();
        let scores: Vec<_> = report
            .outcome
            .probes
            .iter()
            .map(|p| p.verdict.score)
            .collect();
        (programs, scores, report.outcome.unique_features)
    };
    assert_eq!(shape(&plain), shape(&dumped));
}

/// Learning what the unfaulted run covers can itself find a failure. That is
/// one attempt and one finding, and the budget is still spent unless the
/// search was told to stop there.
#[test]
fn a_failure_without_a_fault_does_not_end_a_guided_search() {
    let guided = [
        CoverageConfig {
            guidance: Guidance::LogAndPc,
            ..Default::default()
        },
        CoverageConfig {
            bandit: true,
            ..Default::default()
        },
    ];
    for coverage in guided {
        let report = explore_failing_world(coverage.clone(), false);
        assert_eq!(report.outcome.probes.len(), 7);
        assert!(report.outcome.failures[0].program.delivered().is_empty());
        assert!(report.outcome.failures.len() > 1);
        assert_eq!(report.outcome.failed(), report.outcome.failures.len());

        let report = explore_failing_world(coverage, true);
        assert_eq!(
            (report.outcome.probes.len(), report.outcome.failures.len()),
            (1, 1)
        );
    }
}

/// A step can look healthy at its own horizon and fail when it is judged.
/// Extending it would spend the rest of the budget finding that failure again.
#[test]
fn explore_does_not_extend_a_child_that_failed_when_judged() {
    let mode = BugMode::FailsLateAfterCrash;
    let run = Run::new(make_driver(mode, None), Program::default()).unwrap();
    let cfg = ExploreConfig {
        budget: 24,
        step_window: Duration::from_nanos(100),
        fault_duration_min: Duration::from_nanos(20),
        fault_duration_max: Duration::from_nanos(60),
        judge_every: 1,
        no_break_window: Duration::from_nanos(1_000),
        faults: vec![FaultKind::Crash],
        stop_on_first_failure: false,
        auto_shrink: false,
        judging: ready_within(Duration::from_nanos(50)),
        ..ExploreConfig::default()
    };
    let report = explore(run, &mut restore_driver, &cfg).unwrap();
    assert!(report.outcome.failures.len() > 1);
    // An input's key names the step that placed it: `e<step>-...`.
    let mut failed = std::collections::BTreeSet::new();
    for failure in &report.outcome.failures {
        let inputs = failure.program.delivered().iter();
        let steps = inputs.map(|input| input.key.as_str().split('-').next().unwrap().to_owned());
        let steps: std::collections::BTreeSet<String> = steps.collect();
        let again: Vec<_> = steps.intersection(&failed).cloned().collect();
        assert!(again.is_empty(), "extended the failed step {again:?}");
        failed.extend(
            failure
                .program
                .delivered()
                .last()
                .map(|input| input.key.as_str().split('-').next().unwrap().to_owned()),
        );
    }
}

/// A second fault aimed just after the first one's recovery rewinds to before
/// that recovery is over. The first fault must still finish exactly as its
/// screen ran it: a preemption burst that lost its heal stays in force for the
/// rest of the probe, and what it causes is reported as a two-fault bug.
#[test]
fn a_second_fault_inside_the_recovery_does_not_cut_the_first_one_short() {
    use seedbox_branch::What;
    use seedbox_driver::driver::HealTarget;
    let mut preempted = 0;
    for seed in 0..20 {
        let slice = Duration::from_millis(5);
        let mode = BugMode::RecoversWhilePeerIsFragile;
        let driver = make_driver_with_slice(mode, None, slice);
        let run = Run::new(driver, Program::default()).unwrap();
        let cfg = seedbox_search::chain::ChainConfig {
            seed,
            horizon: Duration::from_millis(300),
            checkpoint_interval: Duration::from_millis(10),
            lead_time: Duration::from_millis(50),
            recovery_window: Duration::from_millis(100),
            probe_window: Duration::from_millis(500),
            fault_duration: Duration::from_millis(40),
            stage1_candidates: 2,
            stage2_probes: 12,
            faults: vec![FaultKind::PctPreempt, FaultKind::Crash],
            stop_on_first_failure: false,
            auto_shrink: false,
            ..seedbox_search::chain::ChainConfig::default()
        };
        let report = seedbox_search::chain::run_chain(run, &mut restore_driver, &cfg).unwrap();
        for failure in &report.outcome.failures {
            let (mut begun, mut ended) = (Vec::new(), Vec::new());
            let inputs = failure.program.delivered().iter();
            let inputs = inputs.chain(failure.program.pending());
            for input in inputs.filter(|input| input.key.as_str().starts_with("c1-")) {
                match &input.what {
                    What::Action {
                        action: Action::Heal(HealTarget::Handle(handle)),
                        ..
                    } => ended.push(handle.clone()),
                    What::Action {
                        handle: Some(handle),
                        ..
                    } => begun.push(handle.clone()),
                    _ => {}
                }
            }
            preempted += usize::from(!begun.is_empty());
            assert_eq!(begun, ended, "seed {seed}: {:?}", failure.program);
        }
    }
    assert!(preempted > 0, "no preemption was followed by a failure");
}

/// A Stage-1 screen that neither fails nor finishes decides nothing, and chain
/// promotes such a root anyway: the screen's job is to avoid inheriting an
/// already-broken root, for which "did not fail" is the condition, and a
/// workload whose oracle does not conclude inside the screen window would
/// otherwise never produce a depth-2 probe at all. This pins that behaviour.
#[test]
fn chain_promotes_a_root_whose_screen_never_reached_a_verdict() {
    let run = Run::new(make_driver(BugMode::MultiFault, None), Program::default()).unwrap();
    let cfg = seedbox_search::chain::ChainConfig {
        seed: 5,
        horizon: Duration::from_nanos(300),
        checkpoint_interval: Duration::from_nanos(40),
        lead_time: Duration::from_nanos(10),
        fault_duration: Duration::from_nanos(20),
        recovery_window: Duration::from_nanos(120),
        // Far too short for the workload's clean exit at t=1000.
        probe_window: Duration::from_nanos(150),
        stage1_candidates: 4,
        max_stage1_roots: 2,
        stage2_probes: 16,
        faults: vec![FaultKind::Crash],
        detector: Detector {
            keywords: vec!["rare".into(), "recover".into()],
            cooldown_ns: 20,
            after_ns: 0,
        },
        stop_on_first_failure: true,
        auto_shrink: false,
        judging: ready_within(Duration::from_nanos(50)),
        ..seedbox_search::chain::ChainConfig::default()
    };

    let report = seedbox_search::chain::run_chain(run, &mut restore_driver, &cfg).unwrap();
    assert!(
        report
            .outcome
            .probes
            .iter()
            .any(|p| p.depth == 1 && !p.verdict.decided),
        "the screens here cannot reach a verdict: {:?}",
        report
            .outcome
            .probes
            .iter()
            .map(|p| (p.depth, p.verdict.decided, p.failed()))
            .collect::<Vec<_>>()
    );
    assert!(
        report.stage1_promoted >= 1,
        "an undecided root that did not fail is still promoted"
    );
    assert!(
        report.stage2_probes > 0,
        "and Stage 2 still gets to look back into its recovery"
    );
}

/// A Driver that cannot answer is not a run that passed. The runtime oracles
/// read the world's counters through a barrier, and swallowing that error
/// reported every broken world as a clean one.
#[test]
fn a_broken_driver_is_not_a_clean_verdict() {
    let mut run = Run::new(
        make_driver(BugMode::ErrorsOnDemand, None),
        Program::default(),
    )
    .unwrap();
    assert!(
        run.advance(at(200)).is_err(),
        "the scripted machine fails past t=100"
    );
    let judging = Judging {
        oracles: seedbox_search::general_oracles::GeneralOracleConfig {
            check_service_health: true,
            ..seedbox_search::general_oracles::GeneralOracleConfig::default()
        },
        ..Judging::default()
    };
    let err = judging
        .detect(&mut run)
        .expect_err("a poisoned Driver has to be reported, not read as no finding");
    assert!(!err.to_string().is_empty());
}

/// A failure that needs no faults at all has no safe lower bound to measure
/// from, which is a conclusion about the program rather than a cut that never
/// reached a verdict. The bisector has to tell the two apart.
#[test]
fn bisect_reports_no_safe_lower_bound_when_the_earliest_cut_is_broken() {
    // `m1` exits 143 on its own at t=300 whatever anyone does to it, and the
    // service-health oracle sees that.
    let run = Run::new(
        make_driver(BugMode::ExitOnShutdown, None),
        Program::new(vec![Input::action(
            at(100),
            key("p-start"),
            Action::Pause(Target::Name("m2".into())),
        )])
        .unwrap(),
    )
    .unwrap();
    let services = vec!["m1".to_owned(), "m2".to_owned()];
    let report = seedbox_search::bisect::bisect_point_of_no_return(
        run,
        &mut restore_driver,
        &services,
        &seedbox_search::bisect::BisectConfig {
            target: Observation::at(at(1_100)),
            checkpoint_interval: Duration::from_nanos(100),
            resolution: Duration::from_nanos(50),
            recover_settle: Duration::from_nanos(10),
            judging: Judging {
                oracles: seedbox_search::general_oracles::GeneralOracleConfig {
                    check_service_health: true,
                    ..seedbox_search::general_oracles::GeneralOracleConfig::default()
                },
                ..Judging::default()
            },
            max_steps: 6,
            ..seedbox_search::bisect::BisectConfig::default()
        },
    )
    .unwrap();
    assert_eq!(
        report.window,
        seedbox_search::bisect::Window::NoSafeLowerBound,
        "healing everything at the earliest cut still failed: {:?}",
        report.steps
    );
    assert!(!report.steps[0].undecided && !report.steps[0].recoverable);
}

/// A chain screen whose recovery walk runs past the probe window still has to
/// save the horizon it actually observed its finding at. Stamping the requested
/// window wrote a file whose failure timestamp was after the horizon the file
/// told every tool to stop at.
#[test]
fn a_chain_screen_saves_the_horizon_it_actually_reached() {
    use seedbox_search::repro::Reproducer;

    let run = Run::new(
        make_driver(BugMode::CrashDuringElection, None),
        Program::default(),
    )
    .unwrap();
    let cfg = seedbox_search::chain::ChainConfig {
        seed: 3,
        horizon: Duration::from_nanos(400),
        checkpoint_interval: Duration::from_nanos(40),
        lead_time: Duration::from_nanos(30),
        fault_duration: Duration::from_nanos(60),
        // The recovery walk runs far past the screen's own window.
        recovery_window: Duration::from_nanos(400),
        probe_window: Duration::from_nanos(20),
        stage1_candidates: 4,
        max_stage1_roots: 2,
        stage2_probes: 0,
        faults: vec![FaultKind::Crash],
        detector: Detector {
            keywords: vec!["elect".into()],
            cooldown_ns: 50,
            after_ns: 0,
        },
        stop_on_first_failure: true,
        auto_shrink: false,
        judging: ready_within(Duration::from_nanos(50)),
        ..seedbox_search::chain::ChainConfig::default()
    };

    let report = seedbox_search::chain::run_chain(run, &mut restore_driver, &cfg).unwrap();
    let failure = report
        .outcome
        .failures
        .first()
        .expect("crashing m1 inside the election window fails the screen");
    let screen = report
        .outcome
        .probes
        .iter()
        .find(|p| p.depth == 1 && p.failed())
        .expect("a failing depth-1 screen");
    let requested = screen.rewind_to.as_nanos() + cfg.probe_window.as_nanos() as u64;
    assert!(
        failure.observed.until.as_nanos() > requested,
        "the recovery walk passed the requested horizon {requested}, so the finding was observed \
         later than that: {:?}",
        failure.observed
    );
    assert!(
        failure.observed.until >= failure.at,
        "a finding cannot be observed before it happened: {:?} at {:?}",
        failure.observed,
        failure.at
    );
    let repro =
        Reproducer::from_failure(cfg.seed, false, &Judging::default(), &[], failure).unwrap();
    assert!(
        repro.until_ns >= repro.failure_at_ns.unwrap(),
        "the saved horizon must not precede the saved failure: {} < {:?}",
        repro.until_ns,
        repro.failure_at_ns
    );
}

/// A damaged control has to be judged the way an attempt is, finish breakpoint
/// included. This workload's oracle only concludes after the control window has
/// passed, so only a control that invokes the judge sees its verdict: without
/// that, a project whose oracle works perfectly is reported as one the campaign
/// is blind to.
#[test]
fn a_damaged_control_is_caught_only_because_the_judge_runs() {
    use seedbox_search::{hunt::evaluate_control, repro::Judging};

    let judging = Judging {
        finish_break: Some("done".into()),
        settle: Duration::from_nanos(50),
        patience: Duration::from_nanos(800),
        ..Judging::default()
    };
    let advance = |run: &mut Run<BuggyNode>, _ready: Timestamp, until: Timestamp| {
        run.advance(until).map_err(|e| e.to_string())?;
        Ok(())
    };

    // The control window ends at t=60, long before the oracle's verdict at 300;
    // the judge then advances up to its patience and sees it.
    let mut run = Run::new(
        make_driver(BugMode::OracleFailsOnlyAtTheBreak, None),
        Program::default(),
    )
    .unwrap();
    let caught = evaluate_control(
        &mut run,
        &judging,
        Duration::from_nanos(50),
        Duration::from_nanos(50),
        advance,
    )
    .expect("control evaluates");
    assert!(
        caught.failure.is_some(),
        "the damaged control's oracle only reports at the break (exit {:?}, finished at {:?})",
        caught.exit,
        caught.finished_at
    );
    // With no breakpoint configured there is nothing to judge at, and the same
    // window shows nothing: that is the case the judge is there for.
    let mut blind = Run::new(
        make_driver(BugMode::OracleFailsOnlyAtTheBreak, None),
        Program::default(),
    )
    .unwrap();
    let missed = evaluate_control(
        &mut blind,
        &Judging {
            finish_break: None,
            ..judging.clone()
        },
        Duration::from_nanos(50),
        Duration::from_nanos(50),
        advance,
    )
    .expect("control evaluates");
    assert!(missed.failure.is_none());
}

/// The clean baseline walk is an evaluated world: its findings are reported, so
/// it has to be counted as an attempt, counted once however many checkpoints
/// re-detect the same persistent failure, and any shrink result has to stay
/// attached to the failure it minimized.
#[test]
fn the_baseline_walk_is_one_attempt_and_shrinking_keeps_its_own_failure() {
    use seedbox_search::general_oracles::GeneralOracleConfig;

    let run = Run::new(
        make_driver(BugMode::NoisyLogThenOracleFailure, None),
        Program::default(),
    )
    .unwrap();
    let cfg = ScoutConfig {
        seed: 11,
        horizon: Duration::from_nanos(400),
        checkpoint_interval: Duration::from_nanos(40),
        lead_time: Duration::from_nanos(20),
        fault_duration: Duration::from_nanos(40),
        // Long enough for a probe to reach the oracle's own failure at t=1000.
        probe_window: Duration::from_nanos(1_200),
        max_probes: 1,
        faults: vec![FaultKind::Crash],
        detector: Detector {
            keywords: vec!["compaction".into()],
            cooldown_ns: 20,
            after_ns: 0,
        },
        stop_on_first_failure: false,
        auto_shrink: true,
        judging: Judging {
            ready_timeout: Duration::from_nanos(50),
            oracles: GeneralOracleConfig {
                check_service_health: true,
                ..GeneralOracleConfig::default()
            },
            ..Judging::default()
        },
        ..ScoutConfig::default()
    };
    let report = run_scout(run, &mut restore_driver, &cfg).unwrap();
    assert_eq!(
        report.outcome.failures.len(),
        2,
        "the persistent baseline panic is one finding, plus the probe's own: {:?}",
        report
            .outcome
            .failures
            .iter()
            .map(|f| &f.kind)
            .collect::<Vec<_>>()
    );
    assert!(matches!(
        report.outcome.failures[0].kind,
        FailureKind::ServiceUnhealthy { .. }
    ));
    assert_eq!(
        report.outcome.failures[1].kind,
        FailureKind::OracleFailed { code: 1 }
    );
    assert_eq!(report.outcome.probes[0].event.reason, "baseline");
    assert!(report.outcome.probes[0].failed());
    assert!(
        report.outcome.probes.len() >= report.outcome.probes.iter().filter(|p| p.failed()).count(),
        "every failing attempt is an attempt"
    );
    assert_eq!(
        report.outcome.shrunk.first().and_then(|s| s.source_index),
        Some(1),
        "the shrink result belongs to the probe's failure, not to the baseline's"
    );
}

/// The bisector must isolate the saved finding. A service-health oracle sees a
/// panic line at the first checkpoint of the initial replay, long before the
/// oracle's own failure at the horizon: stopping the walk there would bisect
/// the panic instead, and which one got bisected would depend on the checkpoint
/// interval.
#[test]
fn bisect_targets_the_saved_finding_not_the_first_thing_an_oracle_sees() {
    use seedbox_search::general_oracles::GeneralOracleConfig;

    let prog = Program::new(vec![
        Input::action(
            at(180),
            key("c-start"),
            Action::Crash(Target::Name("m1".into())),
        ),
        Input::action(
            at(240),
            key("c-end"),
            Action::Reboot(Target::Name("m1".into())),
        ),
    ])
    .unwrap();
    let run = Run::new(make_driver(BugMode::NoisyLogThenOracleFailure, None), prog).unwrap();
    let services = vec!["m1".to_owned(), "m2".to_owned()];
    let cfg = seedbox_search::bisect::BisectConfig {
        target: Observation::at(at(1100)),
        checkpoint_interval: Duration::from_nanos(40),
        resolution: Duration::from_nanos(10),
        recover_settle: Duration::from_nanos(10),
        judging: Judging {
            oracles: GeneralOracleConfig {
                check_service_health: true,
                ..GeneralOracleConfig::default()
            },
            ..Judging::default()
        },
        expect_kind: Some(FailureKind::OracleFailed { code: 1 }),
        max_steps: 8,
        ..seedbox_search::bisect::BisectConfig::default()
    };
    let report = seedbox_search::bisect::bisect_point_of_no_return(
        run,
        &mut restore_driver,
        &services,
        &cfg,
    )
    .expect("the saved finding is reachable at the saved horizon");
    assert_eq!(
        report.failure.kind,
        FailureKind::OracleFailed { code: 1 },
        "the cut search must be about the saved finding"
    );
}

/// With a horizon too short for a healed branch to finish, and a completion
/// allowance too short to carry it there either, every recovery check is
/// undecided. The bisector must say so rather than reporting the undecided cuts
/// as safe and printing a window it never measured.
#[test]
fn bisect_reports_an_undecided_window_instead_of_a_fabricated_one() {
    let prog = Program::new(vec![
        Input::action(
            at(180),
            key("c-start"),
            Action::Crash(Target::Name("m1".into())),
        ),
        Input::action(
            at(240),
            key("c-end"),
            Action::Reboot(Target::Name("m1".into())),
        ),
    ])
    .unwrap();
    let run = Run::new(make_driver(BugMode::CrashDuringElection, None), prog).unwrap();
    let services = vec!["m1".to_owned(), "m2".to_owned()];
    let cfg = seedbox_search::bisect::BisectConfig {
        // The oracle only exits at t=1000, so no healed branch completes by the
        // horizon, and the allowance a healed cut gets — the judge's patience —
        // does not reach it either.
        target: Observation::at(at(400)),
        checkpoint_interval: Duration::from_nanos(40),
        resolution: Duration::from_nanos(10),
        recover_settle: Duration::from_nanos(10),
        max_steps: 12,
        judging: Judging {
            patience: Duration::from_nanos(20),
            ..Judging::default()
        },
        ..seedbox_search::bisect::BisectConfig::default()
    };
    let report = seedbox_search::bisect::bisect_point_of_no_return(
        run,
        &mut restore_driver,
        &services,
        &cfg,
    )
    .unwrap();
    assert_eq!(
        report.window,
        seedbox_search::bisect::Window::Undecided,
        "an undecided recovery check cannot bound the point of no return"
    );
    assert!(
        report.steps.iter().any(|s| s.undecided),
        "the recovery checks here neither fail nor finish"
    );
    assert!(report.steps.iter().all(|s| !s.recoverable));
}

/// The crash-disk sweep must fork every configured mode at every sampled
/// timestamp, rotate the target across timestamps, and report a failing world
/// with the mode that produced it.
#[test]
fn crash_sweep_forks_every_mode_at_every_sampled_point() {
    use seedbox_driver::pv::CrashDiskMode;
    use seedbox_search::crash_sweep::{crash_sweep, CrashSweepConfig};

    let modes = vec![
        CrashDiskMode::AllLost,
        CrashDiskMode::Tear4k { keep_upper: false },
    ];
    // A crash-disk span reboots at least a millisecond after it crashes, so this
    // scenario spans milliseconds and uses a 10us slice to stay cheap.
    let run = Run::new(
        make_driver_with_slice(BugMode::CrashDiskRecovery, None, Duration::from_micros(10)),
        Program::default(),
    )
    .unwrap();
    let cfg = CrashSweepConfig {
        horizon: Duration::from_micros(400),
        probe_window: Duration::from_millis(2),
        checkpoint_interval: Duration::from_micros(40),
        crash_points: 5,
        crash_duration: Duration::from_micros(20),
        double_crash: false,
        modes: modes.clone(),
        judging: ready_within(Duration::from_micros(50)),
        ..CrashSweepConfig::default()
    };

    let report = crash_sweep(run, &mut restore_driver, &cfg).unwrap();
    assert!(report.checkpoints_taken >= 2);
    assert_eq!(
        report.probes_run,
        cfg.crash_points * modes.len(),
        "every mode must be forked at every sampled timestamp"
    );
    // Every mode at every sampled timestamp, with the target rotating between
    // timestamps: the sequence itself, not a total that repeating one mode
    // could satisfy.
    let points = seedbox_search::crash_sweep::sample_crash_points(
        report.probes[0].at,
        report.probes[report.probes.len() - 1].at,
        1,
    );
    assert_eq!(
        points.len(),
        1,
        "the sampler is the one under test elsewhere"
    );
    let sequence: Vec<(u64, usize, CrashDiskMode)> = report
        .probes
        .iter()
        .map(|p| (p.at.as_nanos(), p.target.index(), p.mode))
        .collect();
    let timestamps: Vec<u64> = {
        let mut seen: Vec<u64> = sequence.iter().map(|(at, _, _)| *at).collect();
        seen.dedup();
        seen
    };
    assert_eq!(timestamps.len(), cfg.crash_points);
    let mut expected = Vec::new();
    for (idx, at) in timestamps.iter().enumerate() {
        for mode in &modes {
            // Two services, rotating by timestamp index.
            expected.push((*at, 1 + idx % 2, *mode));
        }
    }
    assert_eq!(
        sequence, expected,
        "every mode at every point, target rotating"
    );
    // Only `m1` carries the recovery bug, so only the points that target it
    // fail, each in both modes.
    assert_eq!(
        report.hits_by_mode,
        [("all-lost".to_owned(), 3), ("tear4k-lower".to_owned(), 3)]
            .into_iter()
            .collect::<std::collections::BTreeMap<_, _>>(),
    );
    assert!(report
        .probes
        .iter()
        .all(|p| p.failed == (p.target.index() == 1)));
    assert!(
        !report.unique_hits.is_empty(),
        "crashing m1 inside the election window must be found (probes={}, decided={})",
        report.probes_run,
        report.decided
    );
    for hit in &report.unique_hits {
        assert_eq!(
            hit.failure.kind,
            FailureKind::PropertyViolated {
                property: "crash_disk_bug".into()
            }
        );
        assert!(modes.contains(&hit.mode));
        assert!(!hit.double_crash);
    }
}

/// A workload that fails on its own fails in every fork too. Reporting those
/// as hits blames each power-loss mode for a bug that needs no crash.
#[test]
fn crash_sweep_refuses_a_workload_that_fails_without_a_crash() {
    use seedbox_search::crash_sweep::{crash_sweep, CrashSweepConfig};
    let mode = BugMode::NoisyLogThenOracleFailure;
    let run = Run::new(make_driver(mode, None), Program::default()).unwrap();
    let cfg = CrashSweepConfig {
        horizon: Duration::from_nanos(2_000),
        probe_window: Duration::from_nanos(2_000),
        checkpoint_interval: Duration::from_nanos(200),
        judging: ready_within(Duration::from_nanos(50)),
        ..CrashSweepConfig::default()
    };
    match crash_sweep(run, &mut restore_driver, &cfg) {
        Err(error) => assert!(error.to_string().contains("no crash"), "{error}"),
        Ok(report) => panic!("blamed the modes: {:?}", report.hits_by_mode),
    }
}

/// The service-health oracle must not call a requested shutdown a failure. A
/// `Stop`/`Shutdown` fault is exactly how the search asks a service to exit, so
/// charging its non-zero exit to the service would report every such probe.
#[test]
fn service_health_suppresses_a_requested_shutdown_but_not_a_spontaneous_exit() {
    use seedbox_search::general_oracles::check_service_health;

    let mut asked = Run::new(
        make_driver(BugMode::ExitOnShutdown, None),
        Program::new(vec![Input::action(
            at(100),
            key("stop-m1"),
            Action::Shutdown(Target::Name("m1".into())),
        )])
        .unwrap(),
    )
    .unwrap();
    asked.advance(at(1100)).unwrap();
    assert!(
        check_service_health(&mut asked).is_none(),
        "a service that exited because it was asked to is not unhealthy"
    );

    let mut unprompted = Run::new(
        make_driver(BugMode::ExitOnShutdown, None),
        Program::default(),
    )
    .unwrap();
    unprompted.advance(at(1100)).unwrap();
    let failure = check_service_health(&mut unprompted)
        .expect("an unrequested non-zero exit is a silent service failure");
    match failure.kind {
        FailureKind::ServiceUnhealthy { machine, reason } => {
            assert_eq!(machine, "m1");
            assert!(reason.contains("143"), "{reason}");
        }
        other => panic!("unexpected kind: {other:?}"),
    }
}

/// A search that fails on its own boot, before it extends anything, still
/// evaluated a world: reporting the finding with no attempt behind it is what
/// made a campaign show more hits than attempts.
#[test]
fn a_failure_on_the_boot_itself_is_still_one_attempt() {
    let run = Run::new(
        make_driver(BugMode::ExitOnShutdown, None),
        Program::default(),
    )
    .unwrap();
    let cfg = ExploreConfig {
        seed: 2,
        budget: 4,
        step_window: Duration::from_nanos(100),
        faults: vec![FaultKind::Crash],
        stop_on_first_failure: true,
        auto_shrink: false,
        judging: Judging {
            // The service exits 143 on its own at t=300, so waiting for readiness
            // already carries the boot past its failure.
            ready_timeout: Duration::from_nanos(1_100),
            oracles: seedbox_search::general_oracles::GeneralOracleConfig {
                check_service_health: true,
                ..seedbox_search::general_oracles::GeneralOracleConfig::default()
            },
            ..Judging::default()
        },
        ..ExploreConfig::default()
    };
    let report = explore(run, &mut restore_driver, &cfg).unwrap();
    assert_eq!(
        report.outcome.failures.len(),
        1,
        "the boot failed on its own"
    );
    assert_eq!(
        report.outcome.probes.len(),
        1,
        "and that boot was an evaluated world"
    );
    assert_eq!(report.outcome.failed(), 1);
}

/// An evaluation that already stands past the horizon it has to be judged at is
/// refused rather than silently extended: the saved finding was observed at that
/// point, and so was every measurement behind it.
#[test]
fn an_evaluation_past_its_horizon_is_refused() {
    let mut run = Run::new(
        make_driver(BugMode::CrashDuringElection, None),
        Program::default(),
    )
    .unwrap();
    run.advance(at(300)).unwrap();
    let err = Judging::default()
        .observe(&mut run, Observation::at(at(200)))
        .expect_err("a run past the horizon cannot be judged at it");
    assert!(err.to_string().contains("past the 200ns horizon"), "{err}");
    // At or before the horizon it evaluates as usual.
    assert!(Judging::default()
        .observe(&mut run, Observation::at(at(300)))
        .is_ok());
}

/// A clean control of the busy world, and the campaign judging whose run-wide
/// busy oracle compares against it.
fn busy_control() -> (seedbox_search::general_oracles::CleanBaseline, Judging) {
    busy_control_for(BugMode::BusyAfterCrash, ms(3_500))
}
fn busy_control_for(
    mode: BugMode,
    horizon: Timestamp,
) -> (seedbox_search::general_oracles::CleanBaseline, Judging) {
    use seedbox_search::{
        general_oracles::{CleanBaseline, GeneralOracleConfig},
        Readiness,
    };

    let judging = Judging {
        oracles: GeneralOracleConfig {
            idle_threshold: Some(0.5),
            ..GeneralOracleConfig::default()
        },
        // Long enough for a cluster whose services report ready at different
        // times, and longer than the workload, as a real one often is.
        ready_timeout: Duration::from_millis(1_500),
        ..Judging::default()
    };
    let mut clean = Run::new(busy_driver_for(mode), Program::default()).unwrap();
    let (readiness, mark) = judging.acquire_ready(&mut clean).unwrap();
    assert_eq!(readiness, Readiness::Ready);
    assert!(
        mark.is_none(),
        "the control measures the baseline; it has none to compare against"
    );
    let ready_at = clean.now();
    let ready_fp = clean.barrier(|b| b.world_footprint()).unwrap();
    clean.advance(horizon).unwrap();
    let finish_fp = clean.barrier(|b| b.world_footprint()).unwrap();
    let baseline = CleanBaseline::measure(&ready_fp, ready_at, &finish_fp, clean.now());
    assert!(
        baseline.busy_fraction(1) < 0.01,
        "the clean control parks: {:?}",
        baseline.busy_fraction(1)
    );
    let judging = Judging {
        baseline: Some(baseline.clone()),
        ..judging
    };
    (baseline, judging)
}

fn busy_driver() -> Driver<BuggyNode> {
    busy_driver_for(BugMode::BusyAfterCrash)
}
fn busy_driver_for(mode: BugMode) -> Driver<BuggyNode> {
    make_driver_with_slice(mode, None, Duration::from_millis(1))
}

fn ms(n: u64) -> Timestamp {
    Timestamp::from_nanos(n * 1_000_000)
}

/// The crash that makes `m1` spin, and the horizon the finding is observed at.
fn busy_program() -> Program {
    Program::new(vec![
        Input::action(
            ms(1_000),
            key("busy-start"),
            Action::Crash(Target::Name("m1".into())),
        ),
        Input::action(
            ms(1_050),
            key("busy-end"),
            Action::Reboot(Target::Name("m1".into())),
        ),
    ])
    .unwrap()
}

/// Find the busy-spin, the way an arm does: its own boot, its own `ready` mark.
fn busy_finding(judging: &Judging) -> seedbox_search::Failure {
    busy_finding_for(BugMode::BusyAfterCrash, judging, busy_program(), ms(3_500))
}
fn busy_finding_for(
    mode: BugMode,
    judging: &Judging,
    program: Program,
    horizon: Timestamp,
) -> seedbox_search::Failure {
    let mut judging = judging.clone();
    let mut run = Run::new(busy_driver_for(mode), program).unwrap();
    let (_, mark) = judging.acquire_ready(&mut run).unwrap();
    assert!(mark.is_some(), "a baseline-backed arm takes its own mark");
    judging.ready = mark;
    let found = judging
        .observe(&mut run, seedbox_search::Observation::at(horizon))
        .unwrap()
        .failure
        .expect("only the run-wide busy oracle sees this");
    assert!(
        matches!(found.kind, FailureKind::BusySpin { ref machine, .. } if machine == "m1"),
        "{:?}",
        found.kind
    );
    assert!(
        seedbox_search::detect_failure(&run).is_none(),
        "the workload's own oracle exits 0"
    );
    found
}

/// A finding only the baseline-backed busy oracle can see has to survive every
/// path that re-evaluates it: a cold boot, an anchor taken after the world was
/// ready, an anchor taken before it was, and a candidate check at the saved
/// timing. Each of those restores a world whose measurement window starts at
/// readiness, and measuring from wherever the restore happened to land instead
/// drops the window's first part — enough to make the finding vanish and a
/// candidate check pass against the unchanged project.
#[test]
fn a_busy_spin_finding_survives_cold_replay_and_both_anchors() {
    use seedbox_search::repro::{mutate_for_sweep, Reproducer, SweepParam};

    let (_, judging) = busy_control();
    let failure = busy_finding(&judging);
    let services = vec!["m1".to_owned(), "m2".to_owned()];
    let repro = Reproducer::from_failure(1, false, &judging, &services, &failure)
        .unwrap()
        .round_trip()
        .unwrap();
    assert!(
        repro.baseline.is_some(),
        "the control travels with the file"
    );

    // Cold boot, exactly as `replay` evaluates a saved file.
    let replayed = seedbox_search::test_support::replay_in_world(
        &mut ScriptedWorld::new(BugMode::BusyAfterCrash),
        &repro,
        &services,
        None,
        Default::default(),
    )
    .unwrap();
    assert!(
        replayed.reproduced && replayed.matched_kind,
        "the saved finding reproduces from a cold boot: {replayed:?}"
    );
    assert!(replayed.unmeasured.is_none(), "{replayed:?}");

    // An anchor taken after readiness, as `shrink`, `sweep` and `verify-fix`
    // take theirs, and the candidate check at the saved timing: the program is
    // unchanged, so a sweep of the same project through the production entry
    // point must still see the finding, and its measurement boundary must be
    // the cold one.
    use seedbox_search::test_support::sweep_in_world;
    let mut world = ScriptedWorld::new(BugMode::BusyAfterCrash);
    let swept = sweep_in_world(
        &mut world,
        &repro,
        &services,
        SweepParam::OffsetMs,
        0,
        &[0],
        Duration::ZERO,
    )
    .unwrap();
    assert!(
        swept.shared_anchor,
        "this cluster is ready long before the first fault"
    );
    assert!(
        swept.points[0].matched,
        "the finding has to survive the shared anchor: {:?}",
        swept.points[0]
    );
    let _ = mutate_for_sweep(&repro, SweepParam::OffsetMs, 0, 0).unwrap();
}

/// The same finding has to be minimizable and bisectable. Both tools restore an
/// anchor of their own, and the bisector also has to be able to confirm a
/// baseline-backed target before it starts cutting.
#[test]
fn a_busy_spin_finding_shrinks_and_bisects() {
    use seedbox_search::{
        bisect::{bisect_point_of_no_return, BisectConfig},
        repro::Reproducer,
    };

    let (_, judging) = busy_control();
    let failure = busy_finding(&judging);
    let services = vec!["m1".to_owned(), "m2".to_owned()];
    let repro = Reproducer::from_failure(1, false, &judging, &services, &failure).unwrap();

    // Standalone shrink from an anchor just before the crash.
    let mut run = Run::new(busy_driver(), Program::default()).unwrap();
    let (_, mark) = judging.anchor_ready_mark(&mut run, ms(990)).unwrap();
    let anchored = Judging {
        ready: mark,
        ..judging.clone()
    };
    assert!(anchored.ready.is_some());
    let anchor = run.save().unwrap();
    drop(run);
    let report = shrink(
        &anchor,
        &failure,
        &mut restore_driver,
        &ShrinkConfig {
            observation: failure.observed,
            judging: anchored,
            min_duration: Duration::from_millis(10),
            max_evaluations: 6,
            ..ShrinkConfig::default()
        },
    )
    .unwrap();
    assert_eq!(
        report.minimized_inputs, 2,
        "the crash and its reboot are both causal"
    );
    assert!(
        matches!(report.failure.kind, FailureKind::BusySpin { .. }),
        "shrinking must keep measuring the same thing: {:?}",
        report.failure.kind
    );

    // Bisect: the initial confirmation needs the same measurement boundary, and
    // every recovery cut needs one of its own.
    let run = Run::new(busy_driver(), busy_program()).unwrap();
    let bisected = bisect_point_of_no_return(
        run,
        &mut restore_driver,
        &services,
        &BisectConfig {
            target: repro.observation(),
            checkpoint_interval: Duration::from_millis(250),
            resolution: Duration::from_millis(100),
            recover_settle: Duration::from_millis(10),
            judging: repro.judging(),
            expect_kind: repro.failure_kind.clone(),
            max_steps: 6,
            ..BisectConfig::default()
        },
    )
    .expect("a saved busy-spin finding must be confirmable");
    assert!(
        matches!(bisected.failure.kind, FailureKind::BusySpin { .. }),
        "{:?}",
        bisected.failure.kind
    );
    assert!(
        bisected.safe_at <= ms(1_050) && bisected.broken_at >= ms(1_000),
        "the point of no return brackets the crash: [{:?}, {:?}]",
        bisected.safe_at,
        bisected.broken_at
    );
}

/// The scripted cluster as a world the reproducer tools evaluate in.
///
/// The tools are generic over [`BranchWorld`], so these tests drive the same
/// code a prepared Docker project drives and assert the verdict the tool
/// itself reports, rather than a hand-assembled copy of its steps.
struct ScriptedWorld {
    mode: BugMode,
    /// The service names this world's cluster boots with, which a candidate can
    /// have renamed.
    names: Vec<String>,
}

impl ScriptedWorld {
    fn new(mode: BugMode) -> Self {
        Self {
            mode,
            names: vec!["m1".to_owned(), "m2".to_owned()],
        }
    }

    fn renaming(mode: BugMode, names: &[&str]) -> Self {
        Self {
            mode,
            names: names.iter().map(|n| (*n).to_owned()).collect(),
        }
    }
}

impl seedbox_search::test_support::BranchWorld for ScriptedWorld {
    type Machine = BuggyNode;

    fn service_names(&self) -> Vec<String> {
        self.names.clone()
    }

    fn boot(&mut self) -> Result<Run<BuggyNode>, String> {
        let driver = make_driver_named(
            self.mode,
            Duration::from_millis(1),
            &self.names.iter().map(String::as_str).collect::<Vec<_>>(),
        );
        Run::new(driver, Program::default()).map_err(|e| e.to_string())
    }

    fn restore(
        &mut self,
        branch: &seedbox_branch::Branch<BuggySnapshot>,
    ) -> Result<Run<BuggyNode>, String> {
        branch
            .restore(&mut restore_driver)
            .map_err(|e| e.to_string())
    }
}

/// A saved busy-spin finding, its control and the services it was found on.
fn busy_reproducer(
    mode: BugMode,
    program: Program,
    horizon: Timestamp,
) -> (seedbox_search::repro::Reproducer, Vec<String>) {
    busy_reproducer_with_control(mode, mode, program, horizon)
}
/// The same, with the clean control measured in another world — a finding whose
/// faults start at or before readiness has no control of its own, because that
/// control would show the same spin.
fn busy_reproducer_with_control(
    mode: BugMode,
    control_mode: BugMode,
    program: Program,
    horizon: Timestamp,
) -> (seedbox_search::repro::Reproducer, Vec<String>) {
    let (_, judging) = busy_control_for(control_mode, horizon);
    let failure = busy_finding_for(mode, &judging, program, horizon);
    let services = vec!["m1".to_owned(), "m2".to_owned()];
    let repro =
        seedbox_search::repro::Reproducer::from_failure(1, false, &judging, &services, &failure)
            .unwrap()
            .round_trip()
            .unwrap();
    assert!(
        repro.baseline.is_some(),
        "the control travels with the file"
    );
    (repro, services)
}

/// Verify a saved finding against a candidate world, through the entry point
/// `verify-fix` itself uses.
fn verify_against(
    repro: &seedbox_search::repro::Reproducer,
    services: &[String],
    baseline_mode: BugMode,
    candidate: ScriptedWorld,
) -> seedbox_search::runner::VerifyFixReport {
    let mut baseline = ScriptedWorld::new(baseline_mode);
    let mut candidate = candidate;
    let _ = services;
    seedbox_search::test_support::verify_fix_in_worlds(
        &mut baseline,
        &mut candidate,
        repro,
        0,
        0,
        1,
        false,
    )
    .expect("verify-fix reaches a verdict")
}

/// An anchor that splits the cluster's readiness must not change what a
/// candidate is measured over.
///
/// Here `m2` only reports ready at 900ms, after the point every tool would take
/// its anchor. The project is unchanged, so `verify-fix` has to report the
/// finding is still there; if the anchor moved the measurement boundary — or
/// lost it — the busy window would shrink or vanish and the unchanged project
/// would be called FIXED.
#[test]
fn an_unchanged_candidate_with_staggered_readiness_is_not_fixed() {
    use seedbox_search::{
        runner::FixVerdict,
        test_support::{prepare_evaluation_plan, BranchWorld},
    };

    let mode = BugMode::StaggeredReadyBusyAfterCrash;
    // The faults land just after `m2` reports ready at 900ms, so the anchor a
    // tool would take — ten milliseconds before the first of them — falls
    // inside the cluster's startup, between one service's ready and the other's.
    let program = Program::new(vec![
        Input::action(
            ms(905),
            key("busy-start"),
            Action::Crash(Target::Name("m1".into())),
        ),
        Input::action(
            ms(955),
            key("busy-end"),
            Action::Reboot(Target::Name("m1".into())),
        ),
    ])
    .unwrap();
    let (repro, services) = busy_reproducer(mode, program, ms(3_500));

    // The boundary a cold replay takes, and the boundary the plan shares.
    let mut world = ScriptedWorld::new(mode);
    let mut cold = world.boot().unwrap();
    let (cold_readiness, cold_mark) = repro.judging().acquire_ready(&mut cold).unwrap();
    assert_eq!(cold_readiness, seedbox_search::Readiness::Ready);
    drop(cold);
    let plan = prepare_evaluation_plan(&mut world, &repro.judging(), ms(895)).unwrap();
    assert_eq!(
        plan.judging.ready, cold_mark,
        "the measurement boundary has to be the cold one, wherever the anchor fell"
    );
    assert!(
        !plan.shares_an_anchor(),
        "an anchor inside the cluster's startup cannot be shared"
    );

    let report = verify_against(&repro, &services, mode, ScriptedWorld::new(mode));
    assert_eq!(
        report.verdict,
        FixVerdict::NotFixed,
        "the unchanged project still has the bug: {report:?}"
    );
    assert_eq!(report.matching_hits, 1, "and it is the saved finding");
}

/// A candidate whose cluster never comes up cannot be measured, and an
/// unmeasurable candidate is not a fixed one.
#[test]
fn a_candidate_whose_readiness_times_out_is_never_fixed() {
    use seedbox_search::runner::FixVerdict;

    let (repro, services) = busy_reproducer(BugMode::BusyAfterCrash, busy_program(), ms(3_500));
    let report = verify_against(
        &repro,
        &services,
        BugMode::BusyAfterCrash,
        ScriptedWorld::new(BugMode::NeverReadyBusyAfterCrash),
    );
    assert_eq!(
        report.verdict,
        FixVerdict::Indeterminate,
        "a world that never reported ready has not shown anything: {report:?}"
    );
    assert!(
        report
            .unmeasured
            .iter()
            .any(|m| m.contains("ready") || m.contains("boundary")),
        "and it says what was missing: {:?}",
        report.unmeasured
    );
}

/// A candidate that renames the service the finding was measured on leaves the
/// comparison with nothing to compare, which is not a pass either.
#[test]
fn a_candidate_that_renames_the_busy_service_is_never_fixed() {
    use seedbox_search::{repro::SavedTarget, runner::FixVerdict};

    let (mut repro, services) = busy_reproducer(BugMode::BusyAfterCrash, busy_program(), ms(3_500));
    // Target the machine by position, as a fault on a service whose name the
    // candidate changed still resolves.
    for input in repro.inputs.iter_mut() {
        match &mut input.what {
            seedbox_search::repro::SavedWhat::Crash { target }
            | seedbox_search::repro::SavedWhat::Reboot { target } => {
                *target = SavedTarget::MachineIndex { index: 1 };
            }
            _ => {}
        }
    }
    let report = verify_against(
        &repro,
        &services,
        BugMode::BusyAfterCrash,
        ScriptedWorld::renaming(BugMode::BusyAfterCrash, &["store", "m2"]),
    );
    assert_eq!(
        report.verdict,
        FixVerdict::Indeterminate,
        "the busy comparison had no counterpart for the renamed service: {report:?}"
    );
    assert!(
        report.unmeasured.iter().any(|m| m.contains("store")),
        "and it names it: {:?}",
        report.unmeasured
    );
}

/// A repair that lets the workload finish later than the finding did is still a
/// repair. The bounded completion allowance decides such a candidate, in both
/// directions, without stretching the window the finding was measured over.
#[test]
fn the_completion_allowance_decides_a_candidate_that_finishes_late() {
    use seedbox_search::{runner::FixVerdict, test_support::sweep_in_world};

    // A horizon inside the workload: the clean world exits at 3s.
    let horizon = ms(2_500);
    let (repro, services) = busy_reproducer(BugMode::BusyAfterCrash, busy_program(), horizon);

    // Without an allowance the repaired candidate is still going at the saved
    // horizon, so the sweep's point reaches no verdict.
    let mut repaired = ScriptedWorld::new(BugMode::ParkedAfterCrash);
    let plain = sweep_in_world(
        &mut repaired,
        &repro,
        &services,
        seedbox_search::repro::SweepParam::OffsetMs,
        0,
        &[0],
        Duration::ZERO,
    )
    .unwrap();
    assert!(
        !plain.points[0].decided,
        "at the saved horizon the repaired world has not concluded: {:?}",
        plain.points[0]
    );

    // With it, the repair is confirmed...
    let fixed = verify_against(
        &repro,
        &services,
        BugMode::BusyAfterCrash,
        ScriptedWorld::new(BugMode::ParkedAfterCrash),
    );
    assert_eq!(fixed.verdict, FixVerdict::Fixed, "{fixed:?}");
    assert!(
        fixed.candidate_sweep.points[0].allowance_used > Duration::ZERO,
        "the allowance is what let it conclude: {:?}",
        fixed.candidate_sweep.points[0]
    );
    assert!(
        fixed.candidate_sweep.points[0].ran_to_ns > horizon.as_nanos(),
        "and the extended horizon is reported"
    );

    // ...and the unchanged world is still not fixed: the allowance delivers no
    // further inputs and never re-measures the busy window, so it cannot dilute
    // the finding away.
    let not_fixed = verify_against(
        &repro,
        &services,
        BugMode::BusyAfterCrash,
        ScriptedWorld::new(BugMode::BusyAfterCrash),
    );
    assert_eq!(not_fixed.verdict, FixVerdict::NotFixed, "{not_fixed:?}");
    assert_eq!(
        not_fixed.candidate_sweep.points[0].allowance_used,
        Duration::ZERO,
        "a decided point never uses it"
    );
}

/// Bisect has to confirm a baseline-backed target whose faults begin at or
/// before the cluster is ready — including one with no faults at all, where the
/// answer is that nothing later caused it.
#[test]
fn bisect_confirms_a_target_whose_faults_start_at_readiness() {
    use seedbox_search::bisect::{bisect_point_of_no_return, BisectConfig, Window};

    for (name, mode, control, program) in [
        (
            "zero inputs",
            BugMode::BusyFromBoot,
            BugMode::ParkedAfterCrash,
            Program::default(),
        ),
        (
            "first fault just after ready",
            BugMode::StaggeredReadyBusyAfterCrash,
            BugMode::StaggeredReadyBusyAfterCrash,
            Program::new(vec![
                Input::action(
                    ms(905),
                    key("busy-start"),
                    Action::Crash(Target::Name("m1".into())),
                ),
                Input::action(
                    ms(955),
                    key("busy-end"),
                    Action::Reboot(Target::Name("m1".into())),
                ),
            ])
            .unwrap(),
        ),
    ] {
        let (repro, services) =
            busy_reproducer_with_control(mode, control, program.clone(), ms(3_500));
        let run = Run::new(busy_driver_for(mode), program).unwrap();
        let report = bisect_point_of_no_return(
            run,
            &mut restore_driver,
            &services,
            &BisectConfig {
                target: repro.observation(),
                checkpoint_interval: Duration::from_millis(250),
                resolution: Duration::from_millis(100),
                recover_settle: Duration::from_millis(10),
                judging: repro.judging(),
                expect_kind: repro.failure_kind.clone(),
                expect_tag: None,
                ..BisectConfig::default()
            },
        )
        .unwrap_or_else(|e| panic!("{name}: bisect has to confirm this target: {e}"));
        match report.window {
            Window::NoSafeLowerBound | Window::Measured => {}
            other => panic!("{name}: {other:?}"),
        }
    }
}

/// A judged finding is seen after its horizon, once the judge has healed the
/// cluster and waited. The cuts still belong before the horizon: past it, the
/// history already holds the judge's inputs and cannot be judged again.
#[test]
fn bisect_cuts_a_judged_finding_before_its_horizon() {
    use seedbox_search::bisect::{bisect_point_of_no_return, BisectConfig, Window};

    let (_, judging) = busy_control();
    let mut judging = Judging {
        finish_break: Some("never-declared".to_owned()),
        settle: Duration::from_millis(100),
        patience: Duration::from_millis(1_200),
        ..judging
    };
    let observation = Observation {
        until: ms(1_900),
        judged: true,
    };
    let mut run = Run::new(busy_driver(), busy_program()).unwrap();
    judging.ready = judging.acquire_ready(&mut run).unwrap().1;
    let failure = judging.observe(&mut run, observation).unwrap().failure;
    let failure = failure.expect("m1 spins after its crash");
    assert!(failure.at > observation.until, "{:?}", failure.at);

    let services = vec!["m1".to_owned(), "m2".to_owned()];
    let run = Run::new(busy_driver(), busy_program()).unwrap();
    let report = bisect_point_of_no_return(
        run,
        &mut restore_driver,
        &services,
        &BisectConfig {
            target: observation,
            checkpoint_interval: Duration::from_millis(250),
            resolution: Duration::from_millis(20),
            recover_settle: Duration::from_millis(10),
            judging,
            expect_kind: Some(failure.kind),
            ..BisectConfig::default()
        },
    )
    .expect("a judged finding is bisected like any other");
    assert_eq!(report.window, Window::Measured, "{:?}", report.steps);
    assert!(
        report.safe_at < ms(1_000) && report.broken_at >= ms(1_000),
        "the crash is the point of no return: [{:?}, {:?}]",
        report.safe_at,
        report.broken_at
    );
}

/// A reproducer judged with the service-health check, saved from a world whose
/// property breaks after a crash.
fn late_panic_reproducer(
    mode: BugMode,
    horizon: Timestamp,
) -> (seedbox_search::repro::Reproducer, Vec<String>, Judging) {
    use seedbox_search::general_oracles::GeneralOracleConfig;

    let judging = Judging {
        oracles: GeneralOracleConfig {
            check_service_health: true,
            ..GeneralOracleConfig::default()
        },
        ready_timeout: Duration::from_millis(500),
        ..Judging::default()
    };
    let program = Program::new(vec![
        Input::action(
            ms(1_000),
            key("p-start"),
            Action::Crash(Target::Name("m1".into())),
        ),
        Input::action(
            ms(1_050),
            key("p-end"),
            Action::Reboot(Target::Name("m1".into())),
        ),
    ])
    .unwrap();
    let mut run = Run::new(busy_driver_for(mode), program).unwrap();
    let failure = judging
        .observe(&mut run, seedbox_search::Observation::at(horizon))
        .unwrap()
        .failure
        .expect("the crash breaks the property before the horizon");
    let services = vec!["m1".to_owned(), "m2".to_owned()];
    let repro =
        seedbox_search::repro::Reproducer::from_failure(1, false, &judging, &services, &failure)
            .unwrap()
            .round_trip()
            .unwrap();
    (repro, services, judging)
}

/// A candidate passes a point by surviving the fault there. One whose fault
/// never happened has survived nothing, and a clean exit without it must not
/// confirm a fix.
#[test]
fn a_point_whose_fault_never_happened_is_not_a_pass() {
    use seedbox_search::{
        repro::{SavedInput, SavedWhat},
        runner::FixVerdict,
        test_support::verify_fix_in_worlds,
    };

    let verify = |repro: &seedbox_search::repro::Reproducer, candidate, range| {
        verify_fix_in_worlds(
            &mut ScriptedWorld::new(BugMode::FailsOnCrashAndPanicsLate),
            &mut ScriptedWorld::new(candidate),
            repro,
            0,
            range,
            100,
            false,
        )
        .unwrap()
    };
    // The crash is at 1s and the finding was observed at 1.1s.
    let (repro, ..) = late_panic_reproducer(BugMode::FailsOnCrashAndPanicsLate, ms(1_100));

    // This candidate is repaired, and at the saved timing that is confirmed.
    let report = verify(&repro, BugMode::ParkedAfterCrash, 0);
    assert_eq!(report.verdict, FixVerdict::Fixed, "{report:?}");
    // 200ms later the crash falls past the horizon, so nothing was tested there.
    let report = verify(&repro, BugMode::ParkedAfterCrash, 200);
    assert_eq!(report.verdict, FixVerdict::Indeterminate, "{report:?}");
    let undecided: Vec<_> = report
        .candidate_sweep
        .points
        .iter()
        .filter(|p| !p.decided)
        .collect();
    assert_eq!(undecided.len(), 1, "{undecided:?}");
    assert_eq!(undecided[0].value_ms, 200);
    let why = undecided[0].undecided_because.as_deref().unwrap();
    assert!(why.contains("never delivered"), "{why}");

    // This candidate's workload is over long before the crash is due.
    let report = verify(&repro, BugMode::CrashDuringElection, 0);
    assert_eq!(report.verdict, FixVerdict::Indeterminate, "{report:?}");

    // A fault the candidate's cluster refuses did not happen either: it has no
    // such connection to drop.
    let mut refused = repro.clone();
    refused.inputs.insert(
        0,
        SavedInput {
            at_ns: ms(990).as_nanos(),
            key: "d-start".into(),
            what: SavedWhat::DropConnection {
                connection: seedbox_driver::driver::Connection {
                    from: "m1".into(),
                    src_addr: [10, 0, 0, 2].into(),
                    src_port: 40_000,
                    to: "m2".into(),
                    dst_addr: [10, 0, 0, 3].into(),
                    dst_port: 80,
                    incarnation: 1,
                },
                handle: Some("h-d".into()),
            },
        },
    );
    let report = verify(&refused, BugMode::ParkedAfterCrash, 0);
    assert_eq!(report.verdict, FixVerdict::Indeterminate, "{report:?}");
}

/// The completion allowance is the execution a candidate is certified by, so a
/// failure inside it counts. A candidate whose service panics between the saved
/// horizon and its clean exit is not a fixed candidate.
#[test]
fn a_candidate_that_fails_during_the_allowance_is_not_fixed() {
    use seedbox_search::runner::FixVerdict;

    let (repro, services, _) = late_panic_reproducer(BugMode::FailsOnCrashAndPanicsLate, ms(2_500));
    let report = verify_against(
        &repro,
        &services,
        BugMode::FailsOnCrashAndPanicsLate,
        ScriptedWorld::new(BugMode::PanicsLateOnly),
    );
    assert_eq!(
        report.verdict,
        FixVerdict::NotFixed,
        "the candidate panicked inside the very execution that certified it: {report:?}"
    );
    let point = &report.candidate_sweep.points[0];
    assert!(
        point.ran_to_ns > ms(2_500).as_nanos(),
        "the allowance is where it was seen: {point:?}"
    );
}

/// The same for a healed bisect cut: a cut that recovers and then panics on the
/// way to its clean exit has not shown the program is safe there.
#[test]
fn a_bisect_cut_that_fails_during_the_allowance_is_not_safe() {
    use seedbox_search::bisect::{bisect_point_of_no_return, BisectConfig};

    let (repro, services, _) = late_panic_reproducer(BugMode::FailsOnCrashAndPanicsLate, ms(2_500));
    let run = Run::new(
        busy_driver_for(BugMode::FailsOnCrashAndPanicsLate),
        repro.to_program(&services).unwrap(),
    )
    .unwrap();
    let report = bisect_point_of_no_return(
        run,
        &mut restore_driver,
        &services,
        &BisectConfig {
            target: repro.observation(),
            checkpoint_interval: Duration::from_millis(250),
            resolution: Duration::from_millis(100),
            recover_settle: Duration::from_millis(10),
            judging: repro.judging(),
            expect_kind: repro.failure_kind.clone(),
            expect_tag: None,
            max_steps: 4,
        },
    )
    .expect("the saved finding is confirmed at its horizon");
    assert!(
        report.steps.iter().all(|s| !s.recoverable),
        "a cut that panics inside its allowance is not safe: {:?}",
        report.steps
    );
}

/// An oracle that does not conclude when the judge asks it is an ordinary
/// timeout, not a broken invocation: the evaluation says it reached no verdict.
/// Asking a second time during the completion allowance reuses the judge's own
/// input keys, which the branch API rejects, and that aborted the whole tool.
#[test]
fn a_judge_timeout_is_a_verdict_not_a_refused_evaluation() {
    use seedbox_search::general_oracles::GeneralOracleConfig;

    let judging = Judging {
        oracles: GeneralOracleConfig {
            check_service_health: true,
            ..GeneralOracleConfig::default()
        },
        ready_timeout: Duration::from_millis(500),
        // A breakpoint this workload never declares, so the judge asks, waits
        // and gives up.
        finish_break: Some("never-declared".to_owned()),
        settle: Duration::from_millis(10),
        patience: Duration::from_millis(50),
        baseline: None,
        ready: None,
    };
    let mut run = Run::new(busy_driver_for(BugMode::PanicsLateOnly), Program::default()).unwrap();
    let evaluation = judging
        .observe_to_completion(
            &mut run,
            seedbox_search::Observation {
                until: ms(2_000),
                judged: true,
            },
            Duration::from_millis(200),
        )
        .expect("a judge that timed out is a verdict about the run, not an error");
    assert!(
        !evaluation.decided(),
        "nothing failed and nothing concluded: {evaluation:?}"
    );
}

/// A boot whose oracle has already failed is an attempt with a finding, even
/// when the cluster never came up far enough for the run-wide checks to have a
/// window. Refusing it first threw away a real failure: the campaign recorded
/// no attempt and saved no reproducer.
#[test]
fn a_failed_boot_is_reported_even_when_it_cannot_be_measured() {
    use seedbox_search::{
        chain::{run_chain, ChainConfig},
        explore::{explore, ExploreConfig},
        general_oracles::{CleanBaseline, GeneralOracleConfig},
        scout::{run_plain, run_scout, ScoutConfig},
    };

    // A control measured on a world that does come up, so the busy check is
    // configured exactly as `hunt --check-idle` configures it.
    let (baseline, _) = busy_control();
    let oracles = GeneralOracleConfig {
        idle_threshold: Some(0.5),
        ..GeneralOracleConfig::default()
    };
    let probe_window = Duration::from_millis(200);
    let fresh = || {
        Run::new(
            busy_driver_for(BugMode::OracleFailsBeforeReady),
            Program::default(),
        )
        .unwrap()
    };
    let scout_config = |baseline: &CleanBaseline| ScoutConfig {
        horizon: Duration::from_secs(3),
        probe_window,
        judging: Judging {
            // Longer than the oracle takes to fail, so the failure lands while
            // the wait for the last service is still running.
            ready_timeout: Duration::from_secs(1),
            oracles: oracles.clone(),
            baseline: Some(baseline.clone()),
            ..Judging::default()
        },
        ..ScoutConfig::default()
    };

    let plain = run_plain(fresh(), &mut restore_driver, &scout_config(&baseline))
        .expect("the oracle's exit decides this attempt");
    assert_eq!(
        plain.outcome.failures.len(),
        1,
        "{:?}",
        plain.outcome.failures
    );
    assert_eq!(plain.outcome.first_hit.map(|hit| hit.step), Some(0));
    assert_eq!(plain.outcome.decided(), 1);

    let scouted = run_scout(fresh(), &mut restore_driver, &scout_config(&baseline))
        .expect("the oracle's exit decides this attempt");
    assert_eq!(
        scouted.outcome.failures.len(),
        1,
        "{:?}",
        scouted.outcome.failures
    );
    assert_eq!(scouted.outcome.first_hit.map(|hit| hit.step), Some(0));

    let chained = run_chain(
        fresh(),
        &mut restore_driver,
        &ChainConfig {
            horizon: Duration::from_secs(3),
            probe_window,
            judging: Judging {
                // Longer than the oracle takes to fail, so the failure lands while
                // the wait for the last service is still running.
                ready_timeout: Duration::from_secs(1),
                oracles: oracles.clone(),
                baseline: Some(baseline.clone()),
                ..Judging::default()
            },
            ..ChainConfig::default()
        },
    )
    .expect("the oracle's exit decides this attempt");
    assert_eq!(
        chained.outcome.failures.len(),
        1,
        "{:?}",
        chained.outcome.failures
    );
    assert_eq!(chained.outcome.first_hit.map(|hit| hit.step), Some(0));

    let explored = explore(
        fresh(),
        &mut restore_driver,
        &ExploreConfig {
            budget: 4,
            step_window: Duration::from_millis(200),
            judging: Judging {
                // Longer than the oracle takes to fail, so the failure lands while
                // the wait for the last service is still running.
                ready_timeout: Duration::from_secs(1),
                oracles,
                baseline: Some(baseline),
                ..Judging::default()
            },
            ..ExploreConfig::default()
        },
    )
    .expect("the oracle's exit decides this attempt");
    assert_eq!(
        explored.outcome.failures.len(),
        1,
        "{:?}",
        explored.outcome.failures
    );
    let hit = explored.outcome.first_hit.expect("a failed boot is a hit");
    assert_eq!(hit.step, 0);
    assert!(hit.wall <= explored.boot_wall);
}

#[test]
fn explore_stamps_first_hit_step_and_wall_on_genuine_failures() {
    // 1. Clean fault-free run leaves first_hit_* unset.
    let clean_cfg = ExploreConfig {
        seed: 7,
        budget: 6,
        max_depth: 3,
        step_window: Duration::from_millis(50),
        faults: FaultKind::parse_list("none").unwrap(),
        stop_on_first_failure: false,
        auto_shrink: false,
        judge_every: 0,
        no_break_window: Duration::ZERO,
        judging: ready_within(Duration::from_millis(100)),
        ..ExploreConfig::default()
    };
    let clean_run = Run::new(
        make_driver_with_slice(BugMode::ParkedAfterCrash, None, Duration::from_millis(10)),
        Program::default(),
    )
    .unwrap();
    let clean_report = explore(clean_run, &mut restore_driver, &clean_cfg).unwrap();
    assert!(clean_report.outcome.failures.is_empty());
    assert_eq!(clean_report.outcome.first_hit, None);

    // 2. Genuine search-step failure stamps 1-based first_hit_step and
    // pre-shrink first_hit_wall, and does not overwrite them on later failures.
    let hit_cfg = ExploreConfig {
        seed: 13,
        budget: 40,
        max_depth: 4,
        max_frontier: 4,
        step_window: Duration::from_nanos(100),
        fault_duration_min: Duration::from_nanos(20),
        fault_duration_max: Duration::from_nanos(40),
        max_faults_per_step: 1,
        faults: vec![FaultKind::Crash],
        stop_on_first_failure: false,
        auto_shrink: true,
        judging: ready_within(Duration::from_nanos(50)),
        ..ExploreConfig::default()
    };
    let hit_run = Run::new(make_driver(BugMode::MultiFault, None), Program::default()).unwrap();
    let hit_report = explore(hit_run, &mut restore_driver, &hit_cfg).unwrap();
    assert!(!hit_report.outcome.failures.is_empty());
    assert!(!hit_report.outcome.shrunk.is_empty());
    let first_failed_step = hit_report
        .outcome
        .probes
        .iter()
        .find(|probe| probe.failed())
        .expect("at least one step recorded a failure")
        .step;
    let hit = hit_report
        .outcome
        .first_hit
        .expect("a failed step is a hit");
    assert_eq!(hit.step, first_failed_step);
    let hit_wall = hit.wall;
    assert!(
        hit_wall <= hit_report.boot_wall + hit_report.search_wall,
        "first_hit_wall ({hit_wall:?}) cannot exceed total run wall ({:?})",
        hit_report.boot_wall + hit_report.search_wall
    );
}

/// Stopping on an injected I/O error is what a service should do. It is still
/// reported, but it is not what a search that stops on the first failure is
/// looking for, and it must not look like a quick hit.
#[test]
fn an_expected_stop_on_a_disk_error_is_not_a_hit() {
    use seedbox_search::{
        chain::{run_chain, ChainConfig},
        general_oracles::GeneralOracleConfig,
        scout::run_plain,
    };

    let fresh = || {
        Run::new(
            make_driver(BugMode::StopsOnDiskError, None),
            Program::default(),
        )
        .unwrap()
    };
    let oracles = GeneralOracleConfig {
        check_service_health: true,
        ..GeneralOracleConfig::default()
    };
    let faults = vec![FaultKind::DiskEio];
    let detector = Detector {
        keywords: vec!["elect".into()],
        cooldown_ns: 50,
        after_ns: 0,
    };
    let scout = ScoutConfig {
        horizon: Duration::from_nanos(400),
        checkpoint_interval: Duration::from_nanos(100),
        lead_time: Duration::from_nanos(20),
        fault_duration: Duration::from_nanos(40),
        probe_window: Duration::from_nanos(120),
        max_probes: 6,
        faults: faults.clone(),
        detector: detector.clone(),
        stop_on_first_failure: true,
        auto_shrink: false,
        reallocate: true,
        judging: Judging {
            ready_timeout: Duration::from_nanos(50),
            oracles: oracles.clone(),
            ..Judging::default()
        },
        ..ScoutConfig::default()
    };
    let plain = run_plain(fresh(), &mut restore_driver, &scout).unwrap();
    let scouted = run_scout(fresh(), &mut restore_driver, &scout).unwrap();
    for report in [plain, scouted] {
        assert!(!report.outcome.failures.is_empty());
        assert_eq!(report.outcome.first_hit, None);
        assert_eq!(report.outcome.probes.len(), 1 + scout.max_probes);
    }

    let chained = run_chain(
        fresh(),
        &mut restore_driver,
        &ChainConfig {
            horizon: Duration::from_nanos(400),
            checkpoint_interval: Duration::from_nanos(100),
            lead_time: Duration::from_nanos(20),
            fault_duration: Duration::from_nanos(40),
            probe_window: Duration::from_nanos(120),
            faults: faults.clone(),
            detector,
            stop_on_first_failure: true,
            auto_shrink: false,
            judging: Judging {
                ready_timeout: Duration::from_nanos(50),
                oracles: oracles.clone(),
                ..Judging::default()
            },
            ..ChainConfig::default()
        },
    )
    .unwrap();
    assert!(!chained.outcome.failures.is_empty());
    assert_eq!(chained.outcome.first_hit, None);

    let explore_config = ExploreConfig {
        budget: 12,
        step_window: Duration::from_nanos(100),
        fault_duration_min: Duration::from_nanos(20),
        fault_duration_max: Duration::from_nanos(40),
        faults,
        stop_on_first_failure: true,
        auto_shrink: false,
        judging: Judging {
            ready_timeout: Duration::from_nanos(50),
            oracles,
            ..Judging::default()
        },
        ..ExploreConfig::default()
    };
    let explored = explore(fresh(), &mut restore_driver, &explore_config).unwrap();
    assert!(!explored.outcome.failures.is_empty());
    assert_eq!(explored.outcome.first_hit, None);
    assert_eq!(explored.outcome.probes.len(), explore_config.budget);
}

/// The log says which fault each attempt made, on what, from which state and
/// how that came out, for every arm in the same terms.
#[test]
fn every_attempt_is_logged_with_its_faults_and_its_verdict() {
    use seedbox_search::{
        chain::{run_chain, ChainConfig},
        outcome::{FaultTally, Outcome},
    };
    let services = ["m1", "m2"].map(str::to_owned);
    let logged = |outcome: &Outcome| -> Vec<serde_json::Value> {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("probes.jsonl");
        outcome.write_probes(&path, &services).unwrap();
        let text = std::fs::read_to_string(path).unwrap();
        (text.lines().map(|line| serde_json::from_str(line).unwrap())).collect()
    };

    let run = Run::new(make_driver(BugMode::MultiFault, None), Program::default()).unwrap();
    let config = ChainConfig {
        seed: 5,
        horizon: Duration::from_nanos(300),
        checkpoint_interval: Duration::from_nanos(40),
        lead_time: Duration::from_nanos(10),
        fault_duration: Duration::from_nanos(20),
        recovery_window: Duration::from_nanos(120),
        probe_window: Duration::from_nanos(1_200),
        stage1_candidates: 4,
        stage2_probes: 16,
        faults: vec![FaultKind::Crash],
        detector: Detector {
            keywords: vec!["rare".into(), "recover".into()],
            cooldown_ns: 20,
            after_ns: 0,
        },
        stop_on_first_failure: false,
        auto_shrink: false,
        judging: ready_within(Duration::from_nanos(50)),
        ..ChainConfig::default()
    };
    let chained = run_chain(run, &mut restore_driver, &config)
        .unwrap()
        .outcome;
    let explored = explore_failing_world(CoverageConfig::default(), false).outcome;
    for outcome in [&chained, &explored] {
        let lines = logged(outcome);
        assert_eq!(lines.len(), outcome.probes.len());
        let failed = lines.iter().filter(|line| !line["failure"].is_null());
        assert_eq!(failed.count(), outcome.failed());
        assert!(outcome.failed() > 0);
        for line in lines.iter().filter(|line| line["step"] != 0) {
            assert!(line["parent"].as_u64() < line["step"].as_u64(), "{line}");
            let kind = line["faults"][0]["kind"].as_str().unwrap();
            let kind = FaultKind::parse_list(kind).unwrap()[0];
            assert!(outcome.faults()[&kind].tried > 0, "{line}");
            let service = line["faults"][0]["service"].as_str().unwrap();
            assert!(services.iter().any(|name| name == service), "{line}");
        }
    }
    let crashes = FaultTally {
        tried: chained.probes.len() - 1,
        failed: chained.failed(),
    };
    assert_eq!(chained.faults()[&FaultKind::Crash], crashes);

    // A second fault names the attempt that made the first.
    let second = chained.probes.iter().find(|p| p.depth == 2).unwrap();
    let first = &chained.probes[second.parent];
    assert_eq!((first.step, first.depth), (second.parent, 1));
    assert!(first.verdict.kept && !first.failed());

    // Only the roots still there for the second faults were kept.
    let kept = |max_stage1_roots| {
        let run = Run::new(make_driver(BugMode::MultiFault, None), Program::default()).unwrap();
        let config = ChainConfig {
            max_stage1_roots,
            stage1_candidates: 8,
            faults: vec![FaultKind::Crash, FaultKind::CrashRecovery, FaultKind::Pause],
            detector: Detector {
                keywords: vec!["rare".into(), "recover".into(), "elect".into()],
                ..config.detector.clone()
            },
            ..config.clone()
        };
        let chained = run_chain(run, &mut restore_driver, &config).unwrap();
        let kept = (chained.outcome.probes.iter()).filter(|p| p.depth == 1 && p.verdict.kept);
        kept.count()
    };
    assert_eq!((kept(1), kept(2)), (1, 2));

    // A split of the whole cluster is not made to the service it was aimed at.
    let run = Run::new(make_driver(BugMode::MultiFault, None), Program::default()).unwrap();
    let config = ExploreConfig {
        budget: 2,
        faults: vec![FaultKind::QuorumSplit],
        step_window: Duration::from_nanos(100),
        judging: ready_within(Duration::from_nanos(50)),
        ..ExploreConfig::default()
    };
    let split = explore(run, &mut restore_driver, &config).unwrap().outcome;
    for line in logged(&split).iter().filter(|line| line["step"] != 0) {
        assert_eq!(line["faults"][0]["kind"], "quorum-split", "{line}");
        assert!(line["faults"][0]["service"].is_null(), "{line}");
        assert!(line["detail"].as_str().unwrap().contains("1v1"), "{line}");
    }
}

/// A step can choose a fault for a time its run never reaches.
#[test]
fn explore_records_only_the_faults_a_step_got_to() {
    let mode = BugMode::NoisyLogThenOracleFailure;
    let run = Run::new(make_driver(mode, None), Program::default()).unwrap();
    // The oracle fails at 1000, and faults are placed up to 1000 after ready.
    let config = ExploreConfig {
        budget: 12,
        max_depth: 1,
        step_window: Duration::from_nanos(4_000),
        max_faults_per_step: 2,
        faults: vec![FaultKind::Pause],
        stop_on_first_failure: false,
        auto_shrink: false,
        judging: ready_within(Duration::from_nanos(900)),
        ..ExploreConfig::default()
    };
    let outcome = explore(run, &mut restore_driver, &config).unwrap().outcome;
    let failed: Vec<_> = (outcome.probes.iter())
        .filter(|probe| probe.step > 0 && probe.failed())
        .collect();
    // The first is the run without a fault.
    let failures = &outcome.failures[1..];
    assert_eq!(failed.len(), failures.len());
    let starts = |inputs: &[Input]| {
        let starts = inputs.iter().filter(|i| i.key.as_str().ends_with("-start"));
        starts.count()
    };
    let mut never_reached = 0;
    for (probe, failure) in failed.iter().zip(failures) {
        let made = starts(failure.program.delivered());
        assert_eq!(probe.faults.len(), made, "step {}", probe.step);
        let labels = probe.fault_label.split(" + ").filter(|l| !l.is_empty());
        assert_eq!(labels.count(), made, "step {}", probe.step);
        never_reached += starts(failure.program.pending());
    }
    assert!(never_reached > 0, "no step chose a fault it never reached");
}

#[test]
fn zero_checkpoint_interval_returns_error_in_all_library_entry_points() {
    use seedbox_search::{
        atlas::{run_atlas, AtlasConfig},
        bisect::{bisect_point_of_no_return, BisectConfig},
        chain::{run_chain, ChainConfig},
        crash_sweep::{crash_sweep, CrashSweepConfig},
    };

    let fresh = || {
        Run::new(
            make_driver(BugMode::CrashDuringElection, None),
            Program::default(),
        )
        .unwrap()
    };

    let err = run_scout(
        fresh(),
        &mut restore_driver,
        &ScoutConfig {
            checkpoint_interval: Duration::ZERO,
            ..ScoutConfig::default()
        },
    )
    .expect_err("run_scout must reject zero checkpoint_interval");
    assert!(err.to_string().contains("checkpoint_interval"), "{err}");

    let err = run_chain(
        fresh(),
        &mut restore_driver,
        &ChainConfig {
            checkpoint_interval: Duration::ZERO,
            ..ChainConfig::default()
        },
    )
    .expect_err("run_chain must reject zero checkpoint_interval");
    assert!(err.to_string().contains("checkpoint_interval"), "{err}");

    let err = run_atlas(
        fresh(),
        &mut restore_driver,
        &AtlasConfig {
            checkpoint_interval: Duration::ZERO,
            ..AtlasConfig::default()
        },
    )
    .expect_err("run_atlas must reject zero checkpoint_interval");
    assert!(err.to_string().contains("checkpoint_interval"), "{err}");

    let err = crash_sweep(
        fresh(),
        &mut restore_driver,
        &CrashSweepConfig {
            checkpoint_interval: Duration::ZERO,
            ..CrashSweepConfig::default()
        },
    )
    .expect_err("crash_sweep must reject zero checkpoint_interval");
    assert!(err.to_string().contains("checkpoint_interval"), "{err}");

    let err = bisect_point_of_no_return(
        fresh(),
        &mut restore_driver,
        &["m1".into(), "m2".into()],
        &BisectConfig {
            checkpoint_interval: Duration::ZERO,
            ..BisectConfig::default()
        },
    )
    .expect_err("bisect must reject zero checkpoint_interval");
    assert!(err.to_string().contains("checkpoint_interval"), "{err}");
}

#[test]
fn expected_eio_fail_stop_does_not_consume_auto_shrink_slot() {
    use seedbox_search::{
        chain::{run_chain, ChainConfig},
        general_oracles::GeneralOracleConfig,
        scout::run_plain,
        triage_failure, FailureClass,
    };

    let fresh_eio_only = || {
        Run::new(
            make_driver(BugMode::StopsOnDiskError, None),
            Program::default(),
        )
        .unwrap()
    };
    let fresh_mixed = || {
        Run::new(
            make_driver(BugMode::StopsOnDiskErrorAndViolatesOnCrash, None),
            Program::default(),
        )
        .unwrap()
    };
    let judging = Judging {
        oracles: GeneralOracleConfig {
            check_service_health: true,
            ..GeneralOracleConfig::default()
        },
        ..ready_within(Duration::from_nanos(50))
    };
    let detector = Detector {
        keywords: vec!["elect".into()],
        cooldown_ns: 50,
        after_ns: 0,
    };

    // Pure EIO fail-stop must never be auto-shrunk in any arm.
    let eio_scout = ScoutConfig {
        seed: 1,
        horizon: Duration::from_nanos(400),
        checkpoint_interval: Duration::from_nanos(100),
        lead_time: Duration::from_nanos(20),
        fault_duration: Duration::from_nanos(40),
        probe_window: Duration::from_nanos(120),
        max_probes: 8,
        faults: vec![FaultKind::DiskEio],
        detector: detector.clone(),
        stop_on_first_failure: true,
        auto_shrink: true,
        reallocate: false,
        judging: judging.clone(),
        ..ScoutConfig::default()
    };
    let plain_eio = run_plain(fresh_eio_only(), &mut restore_driver, &eio_scout).unwrap();
    assert!(!plain_eio.outcome.failures.is_empty());
    assert!(plain_eio.outcome.shrunk.is_empty());

    let scout_eio = run_scout(fresh_eio_only(), &mut restore_driver, &eio_scout).unwrap();
    assert!(!scout_eio.outcome.failures.is_empty());
    assert!(scout_eio.outcome.shrunk.is_empty());

    let chain_eio = run_chain(
        fresh_eio_only(),
        &mut restore_driver,
        &ChainConfig {
            seed: 1,
            horizon: Duration::from_nanos(400),
            checkpoint_interval: Duration::from_nanos(100),
            lead_time: Duration::from_nanos(20),
            fault_duration: Duration::from_nanos(40),
            probe_window: Duration::from_nanos(120),
            stage1_candidates: 4,
            stage2_probes: 4,
            faults: vec![FaultKind::DiskEio],
            detector: detector.clone(),
            stop_on_first_failure: true,
            auto_shrink: true,
            judging: judging.clone(),
            ..ChainConfig::default()
        },
    )
    .unwrap();
    assert!(!chain_eio.outcome.failures.is_empty());
    assert!(chain_eio.outcome.shrunk.is_empty());

    let explore_eio = explore(
        fresh_eio_only(),
        &mut restore_driver,
        &ExploreConfig {
            seed: 1,
            budget: 6,
            step_window: Duration::from_nanos(100),
            fault_duration_min: Duration::from_nanos(20),
            fault_duration_max: Duration::from_nanos(40),
            faults: vec![FaultKind::DiskEio],
            stop_on_first_failure: true,
            auto_shrink: true,
            judging: judging.clone(),
            ..ExploreConfig::default()
        },
    )
    .unwrap();
    assert!(!explore_eio.outcome.failures.is_empty());
    assert!(explore_eio.outcome.shrunk.is_empty());

    // When an ExpectedFailStopOnEio happens before a genuine PropertyViolation,
    // the genuine bug still gets auto-shrunk.
    let mixed_faults = vec![FaultKind::DiskEio, FaultKind::Crash];
    let mut saw_eio_before_genuine_in_scout = false;
    for seed in 1..=20 {
        let cfg = ScoutConfig {
            seed,
            faults: mixed_faults.clone(),
            max_probes: 8,
            ..eio_scout.clone()
        };
        let rep = run_scout(fresh_mixed(), &mut restore_driver, &cfg).unwrap();
        let classes: Vec<_> = rep
            .outcome
            .failures
            .iter()
            .map(|f| triage_failure(f).class)
            .collect();
        if classes.len() >= 2
            && classes[0] == FailureClass::ExpectedFailStopOnEio
            && classes.contains(&FailureClass::PropertyViolation)
        {
            assert_eq!(rep.outcome.shrunk.len(), 1);
            assert_eq!(
                triage_failure(&rep.outcome.shrunk[0].failure).class,
                FailureClass::PropertyViolation
            );
            saw_eio_before_genuine_in_scout = true;
            break;
        }
    }
    assert!(
        saw_eio_before_genuine_in_scout,
        "expected a seed where EIO fail-stop precedes the genuine bug in scout"
    );

    let mut saw_eio_before_genuine_in_chain = false;
    for seed in 1..=20 {
        let cfg = ChainConfig {
            seed,
            horizon: Duration::from_nanos(400),
            checkpoint_interval: Duration::from_nanos(100),
            lead_time: Duration::from_nanos(20),
            fault_duration: Duration::from_nanos(40),
            probe_window: Duration::from_nanos(120),
            stage1_candidates: 8,
            stage2_probes: 4,
            faults: mixed_faults.clone(),
            detector: detector.clone(),
            stop_on_first_failure: true,
            auto_shrink: true,
            judging: judging.clone(),
            ..ChainConfig::default()
        };
        let rep = run_chain(fresh_mixed(), &mut restore_driver, &cfg).unwrap();
        let classes: Vec<_> = rep
            .outcome
            .failures
            .iter()
            .map(|f| triage_failure(f).class)
            .collect();
        if classes.len() >= 2
            && classes[0] == FailureClass::ExpectedFailStopOnEio
            && classes.contains(&FailureClass::PropertyViolation)
        {
            assert_eq!(rep.outcome.shrunk.len(), 1);
            assert_eq!(
                triage_failure(&rep.outcome.shrunk[0].failure).class,
                FailureClass::PropertyViolation
            );
            saw_eio_before_genuine_in_chain = true;
            break;
        }
    }
    assert!(
        saw_eio_before_genuine_in_chain,
        "expected a seed where EIO fail-stop precedes the genuine bug in chain"
    );
}

#[test]
fn sweep_catches_a_shifted_fault_refused_inside_the_window() {
    use seedbox_search::{
        repro::{SavedInput, SavedWhat, SweepParam},
        runner::completion_allowance,
        test_support::sweep_in_world,
    };

    // Original reproducer crashes at 1.0s and failed at 1.1s. Append a second
    // fault (dropping a nonexistent connection) at 1.2s — past `reached` (1.1s)
    // in the original reproducer.
    let (mut repro, services, _) =
        late_panic_reproducer(BugMode::FailsOnCrashAndPanicsLate, ms(1_100));
    let drop_idx = repro.inputs.len();
    repro.inputs.push(SavedInput {
        at_ns: ms(1_200).as_nanos(),
        key: "late-drop-start".into(),
        what: SavedWhat::DropConnection {
            connection: seedbox_driver::driver::Connection {
                from: "m1".into(),
                src_addr: [10, 0, 0, 2].into(),
                src_port: 40_000,
                to: "m2".into(),
                dst_addr: [10, 0, 0, 3].into(),
                dst_port: 80,
                incarnation: 1,
            },
            handle: Some("h-late-drop".into()),
        },
    });

    // Shifting that second fault by -200ms moves it to 1.0s (<= reached), where
    // the Driver refuses it (`InputRejected`). `sweep_in_world` must mark that
    // point undecided instead of silently passing it.
    let mut world = ScriptedWorld::new(BugMode::ParkedAfterCrash);
    let report = sweep_in_world(
        &mut world,
        &repro,
        &services,
        SweepParam::OffsetMs,
        drop_idx,
        &[0, -200],
        completion_allowance(&repro),
    )
    .unwrap();
    assert_eq!(report.points.len(), 2);
    assert!(report.points[0].decided, "{:?}", report.points[0]);
    assert!(
        !report.points[1].decided,
        "a shifted fault refused inside the window must not be decided: {:?}",
        report.points[1]
    );
    let why = report.points[1].undecided_because.as_deref().unwrap();
    assert!(
        why.contains("late-drop-start") && why.contains("refused"),
        "{why}"
    );
}

#[test]
fn search_arms_respect_high_global_network_latency() {
    use seedbox_search::{
        chain::{run_chain, ChainConfig},
        explore::{explore, ExploreConfig},
        faults::FaultKind,
        scout::{run_plain, run_scout, ScoutConfig},
    };

    let slice = Duration::from_millis(5);
    let fresh = || {
        Run::new(
            make_driver_with_slice(BugMode::RecoversWhilePeerIsFragile, None, slice),
            Program::default(),
        )
        .unwrap()
    };
    let faults = vec![
        FaultKind::AsymPartition,
        FaultKind::TcpReset,
        FaultKind::NetShape,
        FaultKind::PeerDelay,
    ];

    let scout_cfg = ScoutConfig {
        seed: 7,
        judging: ready_within(Duration::from_millis(100)),
        horizon: Duration::from_millis(300),
        checkpoint_interval: Duration::from_millis(100),
        lead_time: Duration::from_millis(20),
        fault_duration: Duration::from_millis(100),
        probe_window: Duration::from_millis(200),
        max_probes: 8,
        faults: faults.clone(),
        stop_on_first_failure: false,
        auto_shrink: false,
        ..ScoutConfig::default()
    };
    let scout = run_scout(fresh(), &mut restore_driver, &scout_cfg)
        .expect("run_scout must succeed on a 5ms-latency cluster");
    assert!(scout.outcome.probes.len() > 1, "expected probes to run");

    let plain = run_plain(fresh(), &mut restore_driver, &scout_cfg)
        .expect("run_plain must succeed on a 5ms-latency cluster");
    assert!(
        plain.outcome.probes.len() > 1,
        "expected plain probes to run"
    );

    let chain_cfg = ChainConfig {
        seed: 7,
        judging: ready_within(Duration::from_millis(100)),
        horizon: Duration::from_millis(300),
        checkpoint_interval: Duration::from_millis(100),
        lead_time: Duration::from_millis(20),
        fault_duration: Duration::from_millis(100),
        recovery_window: Duration::from_millis(150),
        probe_window: Duration::from_millis(200),
        stage1_candidates: 4,
        max_stage1_roots: 2,
        stage2_probes: 4,
        faults: faults.clone(),
        stop_on_first_failure: false,
        auto_shrink: false,
        ..ChainConfig::default()
    };
    let chain = run_chain(fresh(), &mut restore_driver, &chain_cfg)
        .expect("run_chain must succeed on a 5ms-latency cluster");
    assert!(chain.stage1_screened > 0, "expected stage1 screening");

    let explore_cfg = ExploreConfig {
        seed: 7,
        judging: ready_within(Duration::from_millis(100)),
        budget: 8,
        max_depth: 3,
        max_frontier: 4,
        step_window: Duration::from_millis(100),
        fault_duration_min: Duration::from_millis(50),
        fault_duration_max: Duration::from_millis(150),
        max_faults_per_step: 2,
        faults,
        stop_on_first_failure: false,
        auto_shrink: false,
        judge_every: 0,
        no_break_window: Duration::ZERO,
        ..ExploreConfig::default()
    };
    let explored = explore(fresh(), &mut restore_driver, &explore_cfg)
        .expect("explore must succeed on a 5ms-latency cluster");
    assert_eq!(explored.outcome.probes.len(), explore_cfg.budget);
}

/// Waiting for readiness during `replay`, `verify-fix` or `bisect` must never
/// overshoot the saved finding's `until` horizon when a candidate world boots
/// slower than `until` (even though `ready_timeout` is much larger).
#[test]
fn readiness_wait_never_overshoots_observation_horizon_on_slow_candidate() {
    use seedbox_search::{
        bisect::{bisect_point_of_no_return, BisectConfig},
        repro::Reproducer,
        runner::FixVerdict,
        test_support::{replay_in_world, verify_fix_in_worlds},
    };

    let (baseline, _) = busy_control();
    let mut judging = Judging {
        oracles: seedbox_search::general_oracles::GeneralOracleConfig {
            idle_threshold: Some(0.5),
            ..Default::default()
        },
        baseline: Some(baseline),
        // Default 15s timeout: far larger than the 150ms finding horizon.
        ready_timeout: Duration::from_secs(15),
        ..Judging::default()
    };
    let program = Program::new(vec![
        Input::action(
            ms(60),
            key("slow-start"),
            Action::Crash(Target::Name("m1".into())),
        ),
        Input::action(
            ms(80),
            key("slow-end"),
            Action::Reboot(Target::Name("m1".into())),
        ),
    ])
    .unwrap();
    let horizon = ms(150);
    let mut run = Run::new(busy_driver_for(BugMode::FailsOnCrashAndPanicsLate), program).unwrap();
    let (_, mark) = judging.acquire_ready_before(&mut run, horizon).unwrap();
    assert!(mark.is_some(), "baseline world is ready well before 150ms");
    judging.ready = mark;
    let failure = judging
        .observe(&mut run, Observation::at(horizon))
        .unwrap()
        .failure
        .expect("crash+reboot violates property before 150ms");
    let services = vec!["m1".to_owned(), "m2".to_owned()];
    let repro = Reproducer::from_failure(1, false, &judging, &services, &failure)
        .unwrap()
        .round_trip()
        .unwrap();
    assert_eq!(repro.until(), horizon);

    // 1. Cold replay against a candidate ready at 400ms (> 150ms) returns Ok
    // without overshooting `until`.
    let replayed = replay_in_world(
        &mut ScriptedWorld::new(BugMode::SlowReadyParked),
        &repro,
        &services,
        None,
        Default::default(),
    )
    .expect("cold replay must cap readiness wait at `until`");
    assert!(!replayed.reproduced);
    assert!(
        replayed.unmeasured.is_some(),
        "readiness was not reached before 150ms: {replayed:?}"
    );

    // 2. `verify-fix` against the same slow-ready candidate returns Ok with an
    // Indeterminate verdict instead of failing with a past-horizon error.
    let verified = verify_fix_in_worlds(
        &mut ScriptedWorld::new(BugMode::FailsOnCrashAndPanicsLate),
        &mut ScriptedWorld::new(BugMode::SlowReadyParked),
        &repro,
        0,
        0,
        1,
        false,
    )
    .expect("verify-fix must cap readiness wait at `until`");
    assert!(verified.baseline_reproduced, "{verified:?}");
    assert_eq!(verified.verdict, FixVerdict::Indeterminate, "{verified:?}");
    assert!(!verified.unmeasured.is_empty(), "{verified:?}");

    // 3. `bisect` caps its readiness wait at `config.target.until` as well,
    // refusing the unready world rather than overshooting the horizon to 400ms.
    let bisect_run = Run::new(
        busy_driver_for(BugMode::SlowReadyParked),
        repro.to_program(&services).unwrap(),
    )
    .unwrap();
    let err = bisect_point_of_no_return(
        bisect_run,
        &mut restore_driver,
        &services,
        &BisectConfig {
            target: repro.observation(),
            checkpoint_interval: Duration::from_millis(50),
            resolution: Duration::from_millis(25),
            recover_settle: Duration::from_millis(10),
            judging: repro.judging(),
            expect_kind: repro.failure_kind.clone(),
            ..BisectConfig::default()
        },
    )
    .unwrap_err()
    .to_string();
    assert!(
        err.contains("never reported every service ready (TimedOut)"),
        "expected bounded readiness timeout, got: {err}"
    );
}

#[test]
fn scout_walk_handles_snapshot_store_full_by_thinning_checkpoints() {
    // Allow at most 2 snapshots per machine (8 leases across 4 machines): the
    // walk spans 5 checkpoint intervals so naive saving would fail with store
    // full, whereas thinning lets `run_scout` finish and still find the bug.
    let quota = Arc::new(LiveQuota {
        live: AtomicUsize::new(0),
        limit: 8,
    });
    let driver = make_driver(BugMode::CrashDuringElection, Some(quota.clone()));
    let run = Run::new(driver, Program::default()).unwrap();
    let report = run_scout(
        run,
        &mut restore_driver,
        &ScoutConfig {
            seed: 1,
            horizon: Duration::from_nanos(500),
            checkpoint_interval: Duration::from_nanos(50),
            lead_time: Duration::from_nanos(20),
            fault_duration: Duration::from_nanos(40),
            probe_window: Duration::from_nanos(200),
            max_probes: 8,
            faults: vec![FaultKind::Crash],
            reallocate: true,
            auto_shrink: false,
            judging: ready_within(Duration::from_nanos(100)),
            ..ScoutConfig::default()
        },
    )
    .expect("scout walk must survive snapshot store quota via thinning");
    assert!(!report.outcome.failures.is_empty());
    assert!(report.checkpoints_taken >= 1);
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum F123Scenario {
    /// Clean walk emits `METRIC baseline_depth=42` and clean logs; no faults
    /// fail. Used to verify clean-baseline signals do not leak into Probe #1.
    CleanMetricBaseline,
    /// `m1` logs `"starting compact"` at 500ms; only crashing `m1` *inside* the
    /// active compaction window `[510ms, 560ms]` (after the log line!) triggers
    /// `compact_mid_kill`. Aiming 45ms before `500ms` misses completely.
    InPhaseCompactCrash,
    /// Only leader `m1` logs transitions (`"electing leader"` / `"commit"`),
    /// while quiet follower `m2` logs nothing; crashing or pausing `m2`
    /// triggers `quiet_follower_bug`.
    QuietFollowerBug,
    /// `m1` triggers two distinct bugs: `bug_crash` when crashed and
    /// `bug_pause` when paused, to verify signature-deduplicated shrinking
    /// under `--keep-going`.
    TwoDistinctBugs,
}

#[derive(Clone)]
struct F123Node {
    role: Role,
    scenario: F123Scenario,
    crashed: bool,
    boot: u64,
    last_now: u64,
    emitted_ready: bool,
    emitted_clean: bool,
    next_commit_ns: u64,
    hit_compact_crash: bool,
    paused_at_some_point: bool,
    emitted_bug: bool,
}

impl F123Node {
    fn new(role: Role, scenario: F123Scenario) -> Self {
        Self {
            role,
            scenario,
            crashed: false,
            boot: 0,
            last_now: 0,
            emitted_ready: false,
            emitted_clean: false,
            next_commit_ns: 100_000_000,
            hit_compact_crash: false,
            paused_at_some_point: false,
            emitted_bug: false,
        }
    }
}

impl Machine for F123Node {
    type Context = ();
    type Error = String;
    type Snapshot = Self;

    fn run(
        &mut self,
        context: &mut RunContext<'_, ()>,
        upto: Timestamp,
    ) -> Result<StopReason, Self::Error> {
        let now = context.clock.now();
        let mut just_rebooted = false;
        while let Some(input) = context.inbox.take() {
            match input.payload {
                Request::Crash => {
                    self.crashed = true;
                    if self.scenario == F123Scenario::InPhaseCompactCrash
                        && self.role == Role::Service(1)
                        && (505_000_000..=565_000_000).contains(&now)
                    {
                        self.hit_compact_crash = true;
                    }
                }
                Request::Reboot => {
                    self.crashed = false;
                    self.boot += 1;
                    self.emitted_ready = false;
                    just_rebooted = true;
                }
                _ => {}
            }
        }
        if !self.crashed
            && !just_rebooted
            && self.last_now > 0
            && now.saturating_sub(self.last_now) >= 15_000_000
        {
            self.paused_at_some_point = true;
        }
        self.last_now = upto.as_nanos();
        if self.crashed {
            return Ok(StopReason::Exited {
                reached: at(now),
                reason: ExitReason::Crashed,
            });
        }
        let mut emit = |time: u64, payload| {
            context
                .outbox
                .emit(Output {
                    at: at(time),
                    payload,
                })
                .unwrap();
        };
        if !self.emitted_ready && upto.as_nanos() >= 10_000_000 {
            self.emitted_ready = true;
            emit(10_000_000u64.max(now), Response::Ready);
        }
        let stdout = |s: &[u8]| Response::ApplicationOutput {
            stream: Stream::Stdout,
            bytes: s.to_vec(),
        };
        let prop = |id: &str| Response::Property {
            frame: seedbox_engine_protocol::property::Frame {
                session: 1,
                seq: 1,
                payload: format!(r#"{{"assert":{{"id":"{id}","kind":"never","condition":true}}}}"#)
                    .into_bytes(),
            },
        };

        match (self.role, self.scenario) {
            (Role::Service(1), F123Scenario::CleanMetricBaseline) => {
                if !self.emitted_clean && upto.as_nanos() >= 100_000_000 {
                    self.emitted_clean = true;
                    emit(
                        100_000_000u64.max(now),
                        stdout(b"electing leader term=1\nMETRIC baseline_depth=42\n"),
                    );
                }
            }
            (Role::Service(1), F123Scenario::InPhaseCompactCrash) => {
                while self.next_commit_ns <= upto.as_nanos() && self.next_commit_ns < 900_000_000 {
                    let t = self.next_commit_ns;
                    self.next_commit_ns += 100_000_000;
                    if t == 500_000_000 {
                        emit(t.max(now), stdout(b"starting compact wal\n"));
                    } else {
                        emit(t.max(now), stdout(b"commit applied\n"));
                    }
                }
                if self.hit_compact_crash && self.boot >= 1 && !self.emitted_bug {
                    self.emitted_bug = true;
                    emit(now, prop("compact_mid_kill"));
                }
            }
            (Role::Service(1), F123Scenario::QuietFollowerBug) => {
                if !self.emitted_clean && upto.as_nanos() >= 200_000_000 {
                    self.emitted_clean = true;
                    emit(200_000_000u64.max(now), stdout(b"electing leader term=1\n"));
                }
            }
            (Role::Service(2), F123Scenario::QuietFollowerBug) => {
                if (self.boot >= 1 || self.paused_at_some_point) && !self.emitted_bug {
                    self.emitted_bug = true;
                    emit(now, prop("quiet_follower_bug"));
                }
            }
            (Role::Service(1), F123Scenario::TwoDistinctBugs) => {
                if !self.emitted_clean && upto.as_nanos() >= 150_000_000 {
                    self.emitted_clean = true;
                    emit(150_000_000u64.max(now), stdout(b"electing leader term=1\n"));
                }
                if self.boot >= 1 && !self.emitted_bug {
                    self.emitted_bug = true;
                    emit(now, prop("bug_crash"));
                } else if self.paused_at_some_point && !self.emitted_bug {
                    self.emitted_bug = true;
                    emit(now, prop("bug_pause"));
                }
            }
            (Role::Oracle, _) if upto.as_nanos() >= 1_200_000_000 => {
                emit(
                    1_200_000_000u64.max(now),
                    Response::ApplicationOutcome { code: 0 },
                );
            }
            _ => {}
        }
        Ok(StopReason::BoundaryReached)
    }

    fn snapshot(&mut self) -> Result<Self::Snapshot, Self::Error> {
        Ok(self.clone())
    }
}

fn make_f123_driver(scenario: F123Scenario) -> Driver<F123Node> {
    let slice = Duration::from_millis(5);
    let mut nodes = vec![
        F123Node::new(Role::Oracle, scenario),
        F123Node::new(Role::Service(1), scenario),
        F123Node::new(Role::Service(2), scenario),
    ]
    .into_iter();
    let mut driver = Driver::new_seeded(
        at(0),
        slice,
        77,
        || Ok(()),
        definition("oracle"),
        vec![definition("m1"), definition("m2")],
        vec![],
        seedbox_driver::test_support::floor(slice),
        move |_| Ok(nodes.next().unwrap()),
    )
    .unwrap();
    driver.set_engine(engine());
    driver
}

fn restore_f123_driver(
    cp: &Checkpoint<F123Node>,
) -> Result<Driver<F123Node>, seedbox_driver::driver::Error<String>> {
    let mut driver = Driver::from_checkpoint(
        cp,
        || Ok(()),
        |saved: &F123Node| Ok(saved.clone()),
        |_| unreachable!("no spawns"),
    )?;
    driver.set_engine(engine());
    Ok(driver)
}

#[test]
fn f1_clean_baseline_metrics_do_not_leak_into_first_probe() {
    let run = Run::new(
        make_f123_driver(F123Scenario::CleanMetricBaseline),
        Program::default(),
    )
    .unwrap();
    let cfg = ScoutConfig {
        seed: 3,
        horizon: Duration::from_millis(400),
        checkpoint_interval: Duration::from_millis(100),
        lead_time: Duration::from_millis(20),
        fault_duration: Duration::from_millis(30),
        probe_window: Duration::from_millis(300),
        max_probes: 2,
        // ClockSkew on an idle service emits no new log/transition/metric beyond clean run.
        faults: vec![FaultKind::ClockSkew],
        stop_on_first_failure: false,
        auto_shrink: false,
        reallocate: false,
        judging: ready_within(Duration::from_millis(100)),
        ..ScoutConfig::default()
    };
    let report = run_scout(run, &mut restore_f123_driver, &cfg).unwrap();
    assert!(report.outcome.probes.len() >= 2);
    // Probe #1 must NOT absorb the clean-run `METRIC baseline_depth=42` watermark
    // (which awards +6.0 / log_new += 1 if unprimed) or baseline WorldView.
    let probe1 = &report.outcome.probes[1];
    assert_eq!(
        probe1.verdict.log_new, 0,
        "clean-baseline metrics and view must be primed before Probe #1: {probe1:?}"
    );
    assert_eq!(probe1.verdict.wire_new, 0);
}

#[test]
fn f1_signature_deduplicated_shrinking_shrinks_each_distinct_bug_once() {
    // 1. Under `--keep-going` (`stop_on_first_failure: false`), `run_scout`
    // shrinks both distinct bug signatures (`bug_crash` and `bug_pause`) once
    // each instead of skipping the 2nd bug or re-shrinking duplicates.
    let run = Run::new(
        make_f123_driver(F123Scenario::TwoDistinctBugs),
        Program::default(),
    )
    .unwrap();
    let cfg = ScoutConfig {
        seed: 5,
        horizon: Duration::from_millis(300),
        checkpoint_interval: Duration::from_millis(100),
        lead_time: Duration::from_millis(20),
        fault_duration: Duration::from_millis(30),
        probe_window: Duration::from_millis(200),
        max_probes: 8,
        faults: vec![FaultKind::Crash, FaultKind::Pause],
        stop_on_first_failure: false,
        auto_shrink: true,
        reallocate: true,
        judging: ready_within(Duration::from_millis(100)),
        ..ScoutConfig::default()
    };
    let report = run_scout(run, &mut restore_f123_driver, &cfg).unwrap();
    let shrunk_kinds: std::collections::BTreeSet<_> = report
        .outcome
        .shrunk
        .iter()
        .map(|s| format!("{:?}", s.failure.kind))
        .collect();
    assert_eq!(
        report.outcome.shrunk.len(),
        2,
        "expected both distinct bugs shrunk once each, got {:?}",
        report
            .outcome
            .shrunk
            .iter()
            .map(|s| &s.failure.kind)
            .collect::<Vec<_>>()
    );
    assert_eq!(shrunk_kinds.len(), 2);

    // 2. In `explore` (`Shrink::Every`), multiple hits of the SAME signature
    // only shrink that signature ONCE instead of re-shrinking every duplicate.
    let exp_run = Run::new(make_driver(BugMode::MultiFault, None), Program::default()).unwrap();
    let exp_cfg = ExploreConfig {
        seed: 13,
        budget: 40,
        max_depth: 4,
        max_frontier: 4,
        step_window: Duration::from_nanos(100),
        fault_duration_min: Duration::from_nanos(20),
        fault_duration_max: Duration::from_nanos(40),
        max_faults_per_step: 1,
        faults: vec![FaultKind::Crash],
        stop_on_first_failure: false,
        auto_shrink: true,
        judging: ready_within(Duration::from_nanos(50)),
        ..ExploreConfig::default()
    };
    let exp_report = explore(exp_run, &mut restore_driver, &exp_cfg).unwrap();
    assert!(
        exp_report.outcome.failures.len() > 1,
        "expected multiple hits of the same signature"
    );
    assert_eq!(
        exp_report.outcome.shrunk.len(),
        1,
        "Shrink::Every must not waste evaluations re-shrinking duplicate signatures"
    );
}

#[test]
fn f2_f3_reallocate_catches_in_phase_point_crash_and_quiet_follower_bugs() {
    // 1. In-phase point-crash bug (`[505ms, 565ms]` AFTER `"starting compact"`
    // at 500ms) buried among 7 noisy `log:commit` events across 5 fault kinds
    // (40 cells > 16 probes): rarity-weighted factorized bandit + positive
    // point-fault offsets find `compact_mid_kill` within 16 probes!
    let run = Run::new(
        make_f123_driver(F123Scenario::InPhaseCompactCrash),
        Program::default(),
    )
    .unwrap();
    let cfg = ScoutConfig {
        seed: 7,
        horizon: Duration::from_millis(900),
        checkpoint_interval: Duration::from_millis(200),
        lead_time: Duration::from_millis(45),
        fault_duration: Duration::from_millis(50),
        probe_window: Duration::from_millis(250),
        max_probes: 16,
        faults: vec![
            FaultKind::Crash,
            FaultKind::Pause,
            FaultKind::Partition,
            FaultKind::ClockSkew,
            FaultKind::Throttle,
        ],
        detector: Detector {
            cooldown_ns: 50_000_000,
            ..Detector::default()
        },
        stop_on_first_failure: true,
        auto_shrink: false,
        reallocate: true,
        judging: ready_within(Duration::from_millis(100)),
        ..ScoutConfig::default()
    };
    let compact = run_scout(run, &mut restore_f123_driver, &cfg).unwrap();
    assert!(
        compact.events_detected >= 6,
        "expected noisy commits + rare compact, got {}",
        compact.events_detected
    );
    assert!(
        compact.outcome.failures.iter().any(|f| {
            f.kind
                == FailureKind::PropertyViolated {
                    property: "compact_mid_kill".into(),
                }
        }),
        "reallocate must catch the in-phase point-crash bug even when budget < events*faults (probes={})",
        compact.outcome.probes.len()
    );

    // 2. Quiet-follower bug: only `m1` emits logs, `m2` is silent. Peer-replica
    // role mixing in `reallocate` faults `m2` and catches `quiet_follower_bug`.
    let q_run = Run::new(
        make_f123_driver(F123Scenario::QuietFollowerBug),
        Program::default(),
    )
    .unwrap();
    let q_cfg = ScoutConfig {
        seed: 11,
        horizon: Duration::from_millis(400),
        checkpoint_interval: Duration::from_millis(100),
        lead_time: Duration::from_millis(30),
        fault_duration: Duration::from_millis(40),
        probe_window: Duration::from_millis(200),
        max_probes: 8,
        faults: vec![FaultKind::Crash, FaultKind::Pause],
        stop_on_first_failure: true,
        auto_shrink: false,
        reallocate: true,
        judging: ready_within(Duration::from_millis(100)),
        ..ScoutConfig::default()
    };
    let follower = run_scout(q_run, &mut restore_f123_driver, &q_cfg).unwrap();
    assert_eq!(follower.events_detected, 1);
    assert!(
        follower.outcome.failures.iter().any(|f| {
            f.kind
                == FailureKind::PropertyViolated {
                    property: "quiet_follower_bug".into(),
                }
        }),
        "reallocate peer-replica mixing must catch quiet-follower bugs"
    );
}

// ============================================================================
// F4 (Chain+) and F5 (Explore+) targeted state-space search tests
// ============================================================================

#[derive(Clone, Copy, PartialEq, Eq)]
enum TreeSearchScenario {
    /// Fault #1 (`Pause`, 80ms) heals well before a 1s `checkpoint_interval`.
    /// `m1` emits an early recovery milestone 40ms after heal; a second fault
    /// arriving strictly before that milestone triggers `early_recovery_race`.
    EarlyRecoveryShortFault,
    /// While `m1` is paused by Fault #1 (400ms), peer `m2` emits a degraded
    /// quorum failover event *before* `healed_at` and nothing after. Pausing
    /// `m2` concurrently while `m1` is still paused triggers
    /// `degraded_quorum_overlap`.
    DegradedQuorumOverlap,
    /// After Fault #1 heals, `m1` emits no recovery log keywords at all — only
    /// an HTTP/1 `PUT /tier/snap-1` over real TCP frames to silent `s3`. If
    /// Fault #2 drops/blocks that upload during recovery, `m1` triggers
    /// `silent_link_lost`.
    SilentHttpLinkRecovery,
    /// Cluster only enters its late clean checkpoint-rotation phase at
    /// `t >= 300ms` if zero faults struck before `300ms`. A fault in
    /// `[300ms, 400ms]` after a clean prefix triggers `late_clean_phase_bug`.
    LateCleanPhase,
    /// Any fault on `m1` silently corrupts state with zero new log lines; the
    /// oracle only detects and fails with exit code 1 when the host invokes
    /// the `done` finish breakpoint.
    SilentFinishBreakOnly,
}

#[derive(Clone)]
struct TreeSearchBoard {
    scenario: TreeSearchScenario,
    paused: [bool; 3],
    crashed: [bool; 3],
    m1_fault1_healed_at: Option<u64>,
    m1_early_event_at: Option<u64>,
    m1_second_fault_before_event: bool,
    degraded_overlap_triggered: bool,
    early_fault_before_300ms: bool,
    late_clean_bug_triggered: bool,
    silent_corrupted: bool,
    s3_got_recovery_put: bool,
    m1_sent_recovery_put_at: Option<u64>,
}

impl TreeSearchBoard {
    fn new(scenario: TreeSearchScenario) -> Self {
        Self {
            scenario,
            paused: [false; 3],
            crashed: [false; 3],
            m1_fault1_healed_at: None,
            m1_early_event_at: None,
            m1_second_fault_before_event: false,
            degraded_overlap_triggered: false,
            early_fault_before_300ms: false,
            late_clean_bug_triggered: false,
            silent_corrupted: false,
            s3_got_recovery_put: false,
            m1_sent_recovery_put_at: None,
        }
    }
}

#[derive(Clone)]
struct TreeSearchSnapshot {
    node: TreeSearchNode,
    board_copy: TreeSearchBoard,
    _lease: Option<Arc<QuotaLease>>,
}

#[derive(Clone)]
struct TreeSearchNode {
    idx: usize,
    boot: u64,
    emitted_ready: bool,
    emitted_stage0: bool,
    emitted_recovery: bool,
    emitted_bug: bool,
    sent_http_recovery: bool,
    replied_http: bool,
    board: Arc<std::sync::Mutex<TreeSearchBoard>>,
    quota: Option<Arc<LiveQuota>>,
}

fn ts_mac(idx: usize) -> [u8; 6] {
    [0x02, 0x00, 0x00, 0x00, 0x00, (idx as u8) + 1]
}

fn ts_ip(idx: usize) -> [u8; 4] {
    [10, 0, 0, (idx as u8) + 1]
}

fn ts_ipv4_checksum(header: &[u8]) -> u16 {
    let mut sum = 0u32;
    for chunk in header.as_chunks::<2>().0 {
        sum += u32::from(u16::from_be_bytes(*chunk));
    }
    while (sum >> 16) != 0 {
        sum = (sum & 0xffff) + (sum >> 16);
    }
    !(sum as u16)
}

fn ts_tcp_frame(
    from: usize,
    to: usize,
    sport: u16,
    dport: u16,
    seq: u32,
    payload: &[u8],
) -> Vec<u8> {
    let ip_total = 40 + payload.len();
    let frame_len = (14 + ip_total).max(60);
    let mut buf = vec![0u8; frame_len];
    buf[0..6].copy_from_slice(&ts_mac(to));
    buf[6..12].copy_from_slice(&ts_mac(from));
    buf[12..14].copy_from_slice(&[0x08, 0x00]);
    let ip = &mut buf[14..34];
    ip[0] = 0x45;
    ip[2..4].copy_from_slice(&(ip_total as u16).to_be_bytes());
    ip[4..6].copy_from_slice(&(seq as u16).to_be_bytes());
    ip[6..8].copy_from_slice(&0x4000u16.to_be_bytes());
    ip[8] = 64;
    ip[9] = 6;
    ip[12..16].copy_from_slice(&ts_ip(from));
    ip[16..20].copy_from_slice(&ts_ip(to));
    let csum = ts_ipv4_checksum(ip);
    ip[10..12].copy_from_slice(&csum.to_be_bytes());
    let tcp = &mut buf[34..54];
    tcp[0..2].copy_from_slice(&sport.to_be_bytes());
    tcp[2..4].copy_from_slice(&dport.to_be_bytes());
    tcp[4..8].copy_from_slice(&seq.to_be_bytes());
    tcp[8..12].copy_from_slice(&1u32.to_be_bytes());
    tcp[12] = 0x50;
    tcp[13] = 0x18; // PSH|ACK
    tcp[14..16].copy_from_slice(&4096u16.to_be_bytes());
    buf[54..54 + payload.len()].copy_from_slice(payload);
    buf
}

impl Machine for TreeSearchNode {
    type Context = ();
    type Error = String;
    type Snapshot = TreeSearchSnapshot;

    fn run(
        &mut self,
        context: &mut RunContext<'_, ()>,
        upto: Timestamp,
    ) -> Result<StopReason, Self::Error> {
        use seedbox_driver::pv::{ApplicationCommand, CommandResult};
        const MS: u64 = 1_000_000;
        let now = context.clock.now();
        let mut received_http_put = false;
        let mut acks = Vec::new();

        while let Some(input) = context.inbox.take() {
            match input.payload {
                Request::Crash => {
                    let mut b = self.board.lock().unwrap();
                    b.crashed[self.idx] = true;
                    if b.scenario == TreeSearchScenario::LateCleanPhase {
                        if now < 300 * MS {
                            b.early_fault_before_300ms = true;
                        } else if !b.early_fault_before_300ms && now <= 400 * MS {
                            b.late_clean_bug_triggered = true;
                        }
                    }
                    if b.scenario == TreeSearchScenario::SilentFinishBreakOnly && self.idx == 1 {
                        b.silent_corrupted = true;
                    }
                    if b.scenario == TreeSearchScenario::EarlyRecoveryShortFault
                        && self.idx == 1
                        && b.m1_fault1_healed_at.is_some()
                        && b.m1_early_event_at.is_none()
                    {
                        b.m1_second_fault_before_event = true;
                    }
                    if b.scenario == TreeSearchScenario::DegradedQuorumOverlap
                        && self.idx == 2
                        && (b.paused[1] || b.crashed[1])
                    {
                        b.degraded_overlap_triggered = true;
                    }
                }
                Request::Reboot => {
                    self.boot += 1;
                    self.emitted_ready = false;
                    let mut b = self.board.lock().unwrap();
                    b.crashed[self.idx] = false;
                    if self.idx == 1 && b.m1_fault1_healed_at.is_none() {
                        b.m1_fault1_healed_at = Some(now);
                    }
                }
                Request::Application { id, command } => {
                    acks.push(id);
                    match command {
                        ApplicationCommand::Pause => {
                            let mut b = self.board.lock().unwrap();
                            b.paused[self.idx] = true;
                            if b.scenario == TreeSearchScenario::LateCleanPhase {
                                if now < 300 * MS {
                                    b.early_fault_before_300ms = true;
                                } else if !b.early_fault_before_300ms && now <= 400 * MS {
                                    b.late_clean_bug_triggered = true;
                                }
                            }
                            if b.scenario == TreeSearchScenario::SilentFinishBreakOnly
                                && self.idx == 1
                            {
                                b.silent_corrupted = true;
                            }
                            if b.scenario == TreeSearchScenario::EarlyRecoveryShortFault
                                && self.idx == 1
                                && b.m1_fault1_healed_at.is_some()
                                && b.m1_early_event_at.is_none()
                            {
                                b.m1_second_fault_before_event = true;
                            }
                            if b.scenario == TreeSearchScenario::DegradedQuorumOverlap
                                && self.idx == 2
                                && (b.paused[1] || b.crashed[1])
                            {
                                b.degraded_overlap_triggered = true;
                            }
                        }
                        ApplicationCommand::Resume => {
                            let mut b = self.board.lock().unwrap();
                            b.paused[self.idx] = false;
                            if self.idx == 1 && b.m1_fault1_healed_at.is_none() {
                                b.m1_fault1_healed_at = Some(now);
                            }
                        }
                        _ => {}
                    }
                }
                Request::ReceiveFrame { bytes }
                    if self.idx == 2
                        && bytes.len() > 54
                        && bytes[54..].starts_with(b"PUT /tier/") =>
                {
                    received_http_put = true;
                }
                _ => {}
            }
        }

        let scenario = {
            let b = self.board.lock().unwrap();
            if b.crashed[self.idx] {
                return Ok(StopReason::Exited {
                    reached: at(now),
                    reason: ExitReason::Crashed,
                });
            }
            b.scenario
        };

        let mut emit = |time: u64, payload| {
            context
                .outbox
                .emit(Output {
                    at: at(time),
                    payload,
                })
                .unwrap();
        };
        for id in acks {
            emit(
                now,
                Response::CommandAcknowledged {
                    id,
                    result: CommandResult::Completed,
                },
            );
        }
        let prop = |id: &str| Response::Property {
            frame: seedbox_engine_protocol::property::Frame {
                session: 1,
                seq: 1,
                payload: format!(r#"{{"assert":{{"id":"{id}","kind":"never","condition":true}}}}"#)
                    .into_bytes(),
            },
        };

        if !self.emitted_ready && upto.as_nanos() >= 10 * MS {
            self.emitted_ready = true;
            emit((10 * MS).max(now), Response::Ready);
        }

        match scenario {
            TreeSearchScenario::EarlyRecoveryShortFault => {
                if self.idx == 1 && !self.emitted_stage0 && upto.as_nanos() >= 200 * MS {
                    self.emitted_stage0 = true;
                    emit(
                        (200 * MS).max(now),
                        Response::ApplicationOutput {
                            stream: Stream::Stdout,
                            bytes: b"electing leader term=1\n".to_vec(),
                        },
                    );
                }
                if self.idx == 1 {
                    let mut b = self.board.lock().unwrap();
                    if let Some(healed) = b.m1_fault1_healed_at {
                        let ev_at = healed + 40 * MS;
                        if !self.emitted_recovery && upto.as_nanos() >= ev_at {
                            self.emitted_recovery = true;
                            b.m1_early_event_at = Some(ev_at.max(now));
                            let hit = b.m1_second_fault_before_event;
                            drop(b);
                            emit(
                                ev_at.max(now),
                                Response::ApplicationOutput {
                                    stream: Stream::Stdout,
                                    bytes: b"recovering snapshot epoch=2\n".to_vec(),
                                },
                            );
                            if hit && !self.emitted_bug {
                                self.emitted_bug = true;
                                emit(ev_at.max(now), prop("early_recovery_race"));
                            }
                        } else if b.m1_second_fault_before_event && !self.emitted_bug {
                            self.emitted_bug = true;
                            drop(b);
                            emit(now, prop("early_recovery_race"));
                        }
                    }
                }
                if self.idx == 0 && upto.as_nanos() >= 2_500 * MS {
                    emit(
                        (2_500 * MS).max(now),
                        Response::ApplicationOutcome { code: 0 },
                    );
                }
            }
            TreeSearchScenario::DegradedQuorumOverlap => {
                if self.idx == 1 && !self.emitted_stage0 && upto.as_nanos() >= 200 * MS {
                    self.emitted_stage0 = true;
                    emit(
                        (200 * MS).max(now),
                        Response::ApplicationOutput {
                            stream: Stream::Stdout,
                            bytes: b"electing leader term=1\n".to_vec(),
                        },
                    );
                }
                if self.idx == 2 {
                    let b = self.board.lock().unwrap();
                    if (b.paused[1] || b.crashed[1])
                        && !self.emitted_recovery
                        && upto.as_nanos() >= 320 * MS
                    {
                        self.emitted_recovery = true;
                        drop(b);
                        emit(
                            (320 * MS).max(now),
                            Response::ApplicationOutput {
                                stream: Stream::Stdout,
                                bytes: b"degraded quorum failover started\n".to_vec(),
                            },
                        );
                    } else if b.degraded_overlap_triggered && !self.emitted_bug {
                        self.emitted_bug = true;
                        drop(b);
                        emit(now, prop("degraded_quorum_overlap"));
                    }
                }
                if self.idx == 0 && upto.as_nanos() >= 2_000 * MS {
                    emit(
                        (2_000 * MS).max(now),
                        Response::ApplicationOutcome { code: 0 },
                    );
                }
            }
            TreeSearchScenario::SilentHttpLinkRecovery => {
                if self.idx == 1 && !self.emitted_stage0 && upto.as_nanos() >= 200 * MS {
                    self.emitted_stage0 = true;
                    emit(
                        (200 * MS).max(now),
                        Response::ApplicationOutput {
                            stream: Stream::Stdout,
                            bytes: b"electing leader term=1\n".to_vec(),
                        },
                    );
                }
                if self.idx == 1 {
                    let mut b = self.board.lock().unwrap();
                    if let Some(healed) = b.m1_fault1_healed_at {
                        let send_at = healed + 40 * MS;
                        if !self.sent_http_recovery && upto.as_nanos() >= send_at {
                            self.sent_http_recovery = true;
                            let t = send_at.max(now);
                            b.m1_sent_recovery_put_at = Some(t);
                            drop(b);
                            let bytes = ts_tcp_frame(
                                1,
                                2,
                                41001,
                                9000,
                                10,
                                b"PUT /tier/snap-1 HTTP/1.1\r\nHost: s3\r\n\r\n",
                            );
                            emit(t, Response::TransmitFrame { bytes });
                        } else if let Some(sent_at) = b.m1_sent_recovery_put_at {
                            if !b.s3_got_recovery_put
                                && !self.emitted_bug
                                && upto.as_nanos() >= sent_at + 60 * MS
                            {
                                self.emitted_bug = true;
                                drop(b);
                                emit((sent_at + 60 * MS).max(now), prop("silent_link_lost"));
                            }
                        }
                    }
                }
                if self.idx == 2 && received_http_put && !self.replied_http {
                    self.replied_http = true;
                    self.board.lock().unwrap().s3_got_recovery_put = true;
                    let bytes = ts_tcp_frame(
                        2,
                        1,
                        9000,
                        41001,
                        20,
                        b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n",
                    );
                    emit(now, Response::TransmitFrame { bytes });
                }
                if self.idx == 0 && upto.as_nanos() >= 2_000 * MS {
                    emit(
                        (2_000 * MS).max(now),
                        Response::ApplicationOutcome { code: 0 },
                    );
                }
            }
            TreeSearchScenario::LateCleanPhase => {
                if self.idx == 1 {
                    let b = self.board.lock().unwrap();
                    if b.late_clean_bug_triggered && !self.emitted_bug {
                        self.emitted_bug = true;
                        drop(b);
                        emit(now, prop("late_clean_phase_bug"));
                    }
                }
                if self.idx == 0 && upto.as_nanos() >= 600 * MS {
                    emit(
                        (600 * MS).max(now),
                        Response::ApplicationOutcome { code: 0 },
                    );
                }
            }
            TreeSearchScenario::SilentFinishBreakOnly => {
                // Step 0 ends at `ready_at + step_window = 110ms`; the oracle
                // reports its corruption verdict at 150ms (inside the judge's
                // patience window), so only judging the unkept interior step
                // catches it.
                if self.idx == 0 && upto.as_nanos() >= 150 * MS {
                    let corrupted = self.board.lock().unwrap().silent_corrupted;
                    if corrupted {
                        emit(
                            (150 * MS).max(now),
                            Response::ApplicationOutcome { code: 1 },
                        );
                    }
                }
                if self.idx == 0 && upto.as_nanos() >= 2_000 * MS {
                    emit(
                        (2_000 * MS).max(now),
                        Response::ApplicationOutcome { code: 0 },
                    );
                }
            }
        }

        Ok(StopReason::BoundaryReached)
    }

    fn snapshot(&mut self) -> Result<Self::Snapshot, Self::Error> {
        let lease = if let Some(quota) = &self.quota {
            let current = quota.live.load(Ordering::SeqCst);
            if current >= quota.limit {
                return Err("PV snapshot store is full (quota exceeded)".into());
            }
            quota.live.fetch_add(1, Ordering::SeqCst);
            Some(Arc::new(QuotaLease(quota.clone())))
        } else {
            None
        };
        Ok(TreeSearchSnapshot {
            node: self.clone(),
            board_copy: self.board.lock().unwrap().clone(),
            _lease: lease,
        })
    }
}

fn make_tree_search_driver(
    scenario: TreeSearchScenario,
    names: [&str; 2],
    quota: Option<Arc<LiveQuota>>,
) -> Driver<TreeSearchNode> {
    use seedbox_driver::driver::NetworkConfig;
    use seedbox_machine::definition::{MacAddress, NetworkInterface};
    use std::net::Ipv4Addr;

    let board = Arc::new(std::sync::Mutex::new(TreeSearchBoard::new(scenario)));
    let mk_def = |idx: usize, name: &str| {
        let mut def = definition(name);
        def.network = Some(
            NetworkInterface::new(
                MacAddress::new(ts_mac(idx)).unwrap(),
                Ipv4Addr::from(ts_ip(idx)),
                24,
            )
            .unwrap(),
        );
        def
    };
    let mut nodes = (0..3)
        .map(|idx| TreeSearchNode {
            idx,
            boot: 0,
            emitted_ready: false,
            emitted_stage0: false,
            emitted_recovery: false,
            emitted_bug: false,
            sent_http_recovery: false,
            replied_http: false,
            board: board.clone(),
            quota: if idx == 0 { None } else { quota.clone() },
        })
        .collect::<Vec<_>>()
        .into_iter();

    let slice = Duration::from_millis(5);
    let net = NetworkConfig::new(Duration::from_millis(5), Duration::ZERO, 0).unwrap();
    let mut driver = Driver::new_seeded(
        at(0),
        slice,
        42,
        || Ok(()),
        mk_def(0, "oracle"),
        vec![mk_def(1, names[0]), mk_def(2, names[1])],
        vec![],
        net,
        move |_| Ok(nodes.next().unwrap()),
    )
    .unwrap();
    driver.set_engine(engine());
    driver
}

fn restore_tree_search_driver(
    cp: &Checkpoint<TreeSearchSnapshot>,
) -> Result<Driver<TreeSearchNode>, seedbox_driver::driver::Error<String>> {
    let shared: Arc<std::sync::Mutex<Option<Arc<std::sync::Mutex<TreeSearchBoard>>>>> =
        Arc::new(std::sync::Mutex::new(None));
    let mut driver = Driver::from_checkpoint(
        cp,
        || Ok(()),
        move |saved: &TreeSearchSnapshot| {
            let mut slot = shared.lock().unwrap();
            let board = slot
                .get_or_insert_with(|| Arc::new(std::sync::Mutex::new(saved.board_copy.clone())))
                .clone();
            let mut node = saved.node.clone();
            node.board = board;
            Ok(node)
        },
        |_| unreachable!("no spawns"),
    )?;
    driver.set_engine(engine());
    Ok(driver)
}

#[test]
fn chain_stage2_rewinds_before_early_recovery_when_fault_shorter_than_checkpoint_interval() {
    use seedbox_search::chain::{run_chain, ChainConfig};

    let run = Run::new(
        make_tree_search_driver(
            TreeSearchScenario::EarlyRecoveryShortFault,
            ["n1", "n2"],
            None,
        ),
        Program::default(),
    )
    .unwrap();
    // `fault_duration` (80ms) is far shorter than `checkpoint_interval` (1s).
    // Without initial post-injection and pre-heal anchors, Stage-2 rewinds
    // would clamp forward to ~1.17s, far past the 40ms post-heal recovery event.
    let cfg = ChainConfig {
        seed: 7,
        horizon: Duration::from_millis(400),
        checkpoint_interval: Duration::from_secs(1),
        lead_time: Duration::from_millis(30),
        fault_duration: Duration::from_millis(80),
        recovery_window: Duration::from_millis(500),
        probe_window: Duration::from_millis(400),
        stage1_candidates: 2,
        max_stage1_roots: 2,
        stage2_probes: 12,
        faults: vec![FaultKind::FreezeProcess],
        detector: Detector {
            keywords: vec!["elect".into(), "recover".into(), "snapshot".into()],
            cooldown_ns: 20_000_000,
            after_ns: 0,
        },
        stop_on_first_failure: true,
        auto_shrink: false,
        judging: ready_within(Duration::from_millis(100)),
        ..ChainConfig::default()
    };

    let report = run_chain(run, &mut restore_tree_search_driver, &cfg).unwrap();
    assert!(
        report.stage1_promoted >= 1,
        "expected promoted Stage-1 root"
    );
    let stage2_probes: Vec<_> = report
        .outcome
        .probes
        .iter()
        .filter(|p| p.depth == 2)
        .collect();
    assert!(!stage2_probes.is_empty(), "expected Stage-2 probes to run");
    for probe in &stage2_probes {
        // A freeze lands up to 4/3 of the lead time into its event.
        assert!(
            probe.rewind_to <= Timestamp::from_nanos(probe.event.at.as_nanos() + 40_000_000),
            "Stage-2 rewind {:?} must not forward-clamp past early recovery event {:?}",
            probe.rewind_to,
            probe.event.at
        );
    }
    assert!(
        report.outcome.failures.iter().any(|f| {
            f.kind
                == FailureKind::PropertyViolated {
                    property: "early_recovery_race".into(),
                }
        }),
        "Stage 2 must catch early_recovery_race: {:?}",
        report.outcome.failures
    );
}

#[test]
fn chain_stage2_catches_active_degraded_quorum_overlap_bug() {
    use seedbox_search::chain::{run_chain, ChainConfig};

    let run = Run::new(
        make_tree_search_driver(
            TreeSearchScenario::DegradedQuorumOverlap,
            ["n1", "n2"],
            None,
        ),
        Program::default(),
    )
    .unwrap();
    let cfg = ChainConfig {
        seed: 11,
        horizon: Duration::from_millis(400),
        checkpoint_interval: Duration::from_millis(600),
        lead_time: Duration::from_millis(30),
        fault_duration: Duration::from_millis(400),
        recovery_window: Duration::from_millis(400),
        probe_window: Duration::from_millis(800),
        stage1_candidates: 2,
        max_stage1_roots: 2,
        stage2_probes: 12,
        faults: vec![FaultKind::FreezeProcess],
        detector: Detector {
            keywords: vec!["elect".into(), "failover".into(), "quorum".into()],
            cooldown_ns: 20_000_000,
            after_ns: 0,
        },
        stop_on_first_failure: true,
        auto_shrink: false,
        judging: ready_within(Duration::from_millis(100)),
        ..ChainConfig::default()
    };

    let report = run_chain(run, &mut restore_tree_search_driver, &cfg).unwrap();
    assert!(
        report.stage1_promoted >= 1,
        "degraded-quorum event during [save_from, healed_at] must promote Stage-1 root"
    );
    assert!(
        report.outcome.failures.iter().any(|f| {
            f.kind
                == FailureKind::PropertyViolated {
                    property: "degraded_quorum_overlap".into(),
                }
        }),
        "Stage 2 must catch concurrent degraded-quorum bug: {:?}",
        report.outcome.failures
    );
}

#[test]
fn chain_promotes_silent_http_link_roots_and_finds_depth2_link_bug() {
    use seedbox_search::chain::{run_chain, ChainConfig};

    let run = Run::new(
        make_tree_search_driver(
            TreeSearchScenario::SilentHttpLinkRecovery,
            ["n1", "s3"],
            None,
        ),
        Program::default(),
    )
    .unwrap();
    let cfg = ChainConfig {
        seed: 5,
        horizon: Duration::from_millis(400),
        checkpoint_interval: Duration::from_millis(500),
        lead_time: Duration::from_millis(30),
        fault_duration: Duration::from_millis(80),
        recovery_window: Duration::from_millis(400),
        probe_window: Duration::from_millis(500),
        stage1_candidates: 2,
        max_stage1_roots: 2,
        stage2_probes: 16,
        faults: vec![FaultKind::Crash],
        detector: Detector {
            keywords: vec!["elect".into()],
            cooldown_ns: 20_000_000,
            after_ns: 0,
        },
        coverage: CoverageConfig {
            links: true,
            ..CoverageConfig::default()
        },
        stop_on_first_failure: true,
        auto_shrink: false,
        judging: ready_within(Duration::from_millis(100)),
    };

    let report = run_chain(run, &mut restore_tree_search_driver, &cfg).unwrap();
    assert!(
        report.stage1_promoted >= 1,
        "silent HTTP recovery link must promote Stage-1 root even with zero recovery log keywords"
    );
    assert!(
        !report.outcome.links.listed().is_empty(),
        "prefix frames passed to judge must preserve recovery HTTP links"
    );
    assert!(
        report
            .outcome
            .probes
            .iter()
            .any(|p| p.depth == 2 && p.event.exact && p.event.reason.starts_with("sent:")),
        "Stage 2 must generate exact HTTP link events: {:?}",
        report
            .outcome
            .probes
            .iter()
            .filter(|p| p.depth == 2)
            .map(|p| &p.event)
            .collect::<Vec<_>>()
    );
    assert!(
        report.outcome.failures.iter().any(|f| {
            f.kind
                == FailureKind::PropertyViolated {
                    property: "silent_link_lost".into(),
                }
        }),
        "Stage 2 must hit silent HTTP link recovery bug: {:?}",
        report.outcome.failures
    );
}

#[test]
fn explore_clean_spine_reaches_late_clean_horizon_bug() {
    let run = Run::new(
        make_tree_search_driver(TreeSearchScenario::LateCleanPhase, ["n1", "n2"], None),
        Program::default(),
    )
    .unwrap();
    let cfg = ExploreConfig {
        seed: 9,
        budget: 24,
        max_depth: 4,
        max_frontier: 8,
        step_window: Duration::from_millis(100),
        fault_duration_min: Duration::from_millis(20),
        fault_duration_max: Duration::from_millis(40),
        max_faults_per_step: 1,
        faults: vec![FaultKind::FreezeProcess],
        stop_on_first_failure: true,
        auto_shrink: false,
        judge_every: 4,
        no_break_window: Duration::ZERO,
        coverage: CoverageConfig {
            guidance: Guidance::LogAndWire,
            bandit: false,
            ..CoverageConfig::default()
        },
        judging: ready_within(Duration::from_millis(100)),
    };

    let report = explore(run, &mut restore_tree_search_driver, &cfg).unwrap();
    assert!(
        report.outcome.failures.iter().any(|f| {
            f.kind
                == FailureKind::PropertyViolated {
                    property: "late_clean_phase_bug".into(),
                }
        }),
        "clean-spine seeding must let explore reach late clean phase at depth 1: {:?}",
        report.outcome.probes
    );
    let hit = report
        .outcome
        .probes
        .iter()
        .find(|p| p.failed())
        .expect("a failing probe");
    assert_eq!(
        hit.depth, 1,
        "hit should branch directly from the clean spine"
    );
    assert!(
        hit.rewind_to >= at(300_000_000),
        "hit must start from late clean-spine checkpoint: {:?}",
        hit.rewind_to
    );
}

#[test]
fn explore_judges_unkept_interior_steps_at_finish_break() {
    // Allow only 2 live service snapshots (1 branch = root only), guaranteeing
    // every depth-1 interior child is unkept (`!saved_child`). With
    // `judge_every = 10 > budget = 4` and `max_depth = 4`, an unjudged drop
    // would miss the `finish_break`-only oracle failure completely.
    let quota = Arc::new(LiveQuota {
        live: AtomicUsize::new(0),
        limit: 2,
    });
    let run = Run::new(
        make_tree_search_driver(
            TreeSearchScenario::SilentFinishBreakOnly,
            ["n1", "n2"],
            Some(quota),
        ),
        Program::default(),
    )
    .unwrap();
    let cfg = ExploreConfig {
        seed: 3,
        budget: 4,
        max_depth: 4,
        max_frontier: 4,
        step_window: Duration::from_millis(100),
        fault_duration_min: Duration::from_millis(20),
        fault_duration_max: Duration::from_millis(40),
        max_faults_per_step: 1,
        faults: vec![FaultKind::FreezeProcess],
        stop_on_first_failure: true,
        auto_shrink: false,
        judge_every: 10,
        no_break_window: Duration::ZERO,
        coverage: CoverageConfig::default(),
        judging: Judging {
            ready_timeout: Duration::from_millis(100),
            finish_break: Some("done".into()),
            settle: Duration::from_millis(10),
            patience: Duration::from_millis(100),
            ..Judging::default()
        },
    };

    let report = explore(run, &mut restore_tree_search_driver, &cfg).unwrap();
    assert!(
        report
            .outcome
            .failures
            .iter()
            .any(|f| f.kind == FailureKind::OracleFailed { code: 1 }),
        "unkept interior step must still be judged at finish_break: {:?}",
        report.outcome.probes
    );
    assert!(
        report
            .outcome
            .probes
            .iter()
            .any(|p| p.failed() && p.depth == 1 && !p.verdict.kept),
        "finding must come from an unkept interior depth-1 step: {:?}",
        report.outcome.probes
    );
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CrashSweepScenario {
    /// `m1` has a disk where several `CrashDiskMode`s collapse to identical
    /// surviving digests while `Tear4k { keep_upper: true }` produces a unique
    /// torn digest that fails on reboot; `m2` is stateless (`disk: None`).
    DigestDedupAndStateless,
    /// Workload spans 5s, but `m2` performs a single WAL write burst in
    /// `[200ms, 400ms]` followed by 4.6s of idle tail; crashing `m2` inside
    /// that burst triggers a property violation.
    ActivityWriteBurst,
    /// `m1` takes 125ms to boot on every start/reboot and performs non-idempotent
    /// WAL recovery in `[135ms, 280ms]` after reboot; a second crash in that
    /// post-boot recovery window (missed by a hardcoded 40ms window) triggers
    /// a property violation.
    PostReadyWalDoubleCrash,
}

#[derive(Clone)]
struct CrashSweepTestNode {
    role: Role,
    scenario: CrashSweepScenario,
    boot: u64,
    boot_started_ns: u64,
    crashed: bool,
    emitted_ready: bool,
    emitted_burst_steps: u64,
    emitted_bug: bool,
    active_crash_mode: Option<seedbox_driver::pv::CrashDiskMode>,
    surviving_disk_digest: Option<String>,
    bug_latched: bool,
    reboots_counter: Arc<AtomicUsize>,
}

impl CrashSweepTestNode {
    fn new(role: Role, scenario: CrashSweepScenario, reboots_counter: Arc<AtomicUsize>) -> Self {
        let has_disk = match (scenario, role) {
            (CrashSweepScenario::DigestDedupAndStateless, Role::Service(1)) => true,
            (CrashSweepScenario::DigestDedupAndStateless, Role::Service(2)) => false,
            (_, Role::Service(_)) => true,
            (_, Role::Oracle) => false,
        };
        Self {
            role,
            scenario,
            boot: 0,
            boot_started_ns: 0,
            crashed: false,
            emitted_ready: false,
            emitted_burst_steps: 0,
            emitted_bug: false,
            active_crash_mode: None,
            surviving_disk_digest: has_disk.then(|| "0".repeat(64)),
            bug_latched: false,
            reboots_counter,
        }
    }

    fn hex_digest(tag: char) -> String {
        std::iter::repeat_n(tag, 64).collect()
    }
}

impl Machine for CrashSweepTestNode {
    type Context = ();
    type Error = String;
    type Snapshot = Self;

    fn execution_evidence(
        &mut self,
    ) -> Result<Option<seedbox_machine::machine::ExecutionEvidence>, Self::Error> {
        use seedbox_machine::machine::{EvidenceDisposition, ExecutionEvidence};
        let disposition = if self.crashed {
            EvidenceDisposition::Crashed
        } else {
            EvidenceDisposition::Live
        };
        Ok(Some(ExecutionEvidence {
            boot: self.boot,
            disposition,
            witness: Self::hex_digest('a'),
            disk: self.surviving_disk_digest.clone(),
        }))
    }

    fn run(
        &mut self,
        context: &mut RunContext<'_, ()>,
        upto: Timestamp,
    ) -> Result<StopReason, Self::Error> {
        use seedbox_driver::pv::{CrashDiskMode, DeviceFault};

        let now = context.clock.now();
        while let Some(input) = context.inbox.take() {
            match input.payload {
                Request::InstallFault {
                    fault: DeviceFault::CrashDisk { mode },
                    ..
                } => {
                    self.active_crash_mode = Some(mode);
                }
                Request::HealFault { .. } => {
                    self.active_crash_mode = None;
                }
                Request::Crash => {
                    self.crashed = true;
                    match self.scenario {
                        CrashSweepScenario::DigestDedupAndStateless => {
                            if self.role == Role::Service(1) {
                                // Only 3 distinct post-crash surviving disks across all 8 modes:
                                // - AllLost / Prefix(250) / DropWindow -> '1' * 64
                                // - Prefix(500) / Prefix(750) / Suffix(500) / Tear4k(false) -> '2' * 64
                                // - Tear4k(true) -> '3' * 64 (and latches torn-page bug)
                                let tag = match self.active_crash_mode {
                                    Some(CrashDiskMode::AllLost)
                                    | Some(CrashDiskMode::PrefixPermille { permille: 250 })
                                    | Some(CrashDiskMode::DropWindowPermille { .. })
                                    | None => '1',
                                    Some(CrashDiskMode::Tear4k { keep_upper: true }) => {
                                        self.bug_latched = true;
                                        '3'
                                    }
                                    Some(_) => '2',
                                };
                                self.surviving_disk_digest = Some(Self::hex_digest(tag));
                            }
                        }
                        CrashSweepScenario::ActivityWriteBurst => {
                            if self.role == Role::Service(2)
                                && (200_000_000..=400_000_000).contains(&now)
                            {
                                self.bug_latched = true;
                            }
                        }
                        CrashSweepScenario::PostReadyWalDoubleCrash => {
                            if self.role == Role::Service(1) && self.boot >= 1 {
                                let since_reboot = now.saturating_sub(self.boot_started_ns);
                                // Bug only manifests when the second crash strikes during
                                // post-boot WAL recovery [135ms, 280ms], after 125ms startup.
                                if (135_000_000..=280_000_000).contains(&since_reboot) {
                                    self.bug_latched = true;
                                }
                            }
                        }
                    }
                }
                Request::Reboot => {
                    self.crashed = false;
                    self.boot += 1;
                    self.boot_started_ns = now;
                    self.emitted_ready = false;
                    if matches!(self.role, Role::Service(_)) {
                        self.reboots_counter.fetch_add(1, Ordering::SeqCst);
                    }
                }
                _ => {}
            }
        }

        if self.crashed {
            return Ok(StopReason::Exited {
                reached: at(now),
                reason: ExitReason::Crashed,
            });
        }

        let mut emit = |time: u64, payload| {
            context
                .outbox
                .emit(Output {
                    at: at(time),
                    payload,
                })
                .unwrap();
        };

        let boot_delay = match self.scenario {
            CrashSweepScenario::PostReadyWalDoubleCrash => 125_000_000,
            _ => 10_000_000,
        };
        let ready_at = self.boot_started_ns.saturating_add(boot_delay);
        if !self.emitted_ready && upto.as_nanos() >= ready_at {
            self.emitted_ready = true;
            emit(ready_at.max(now), Response::Ready);
        }

        if self.scenario == CrashSweepScenario::ActivityWriteBurst && self.role == Role::Service(2)
        {
            while self.emitted_burst_steps < 8 {
                let step = self.emitted_burst_steps;
                let ts = (200 + step * 25) * 1_000_000;
                if ts > upto.as_nanos() {
                    break;
                }
                self.emitted_burst_steps += 1;
                emit(
                    ts.max(now),
                    Response::ApplicationOutput {
                        stream: Stream::Stdout,
                        bytes: format!("wal flush batch={step}\n").into_bytes(),
                    },
                );
            }
        }

        if self.bug_latched && self.emitted_ready && !self.emitted_bug {
            self.emitted_bug = true;
            let prop = match self.scenario {
                CrashSweepScenario::DigestDedupAndStateless => "torn_4k_upper_bug",
                CrashSweepScenario::ActivityWriteBurst => "burst_crash_bug",
                CrashSweepScenario::PostReadyWalDoubleCrash => "wal_recovery_double_crash",
            };
            let payload =
                format!(r#"{{"assert":{{"id":"{prop}","kind":"never","condition":true}}}}"#)
                    .into_bytes();
            emit(
                now,
                Response::Property {
                    frame: seedbox_engine_protocol::property::Frame {
                        session: 1,
                        seq: 1,
                        payload,
                    },
                },
            );
        }

        if self.role == Role::Oracle && upto.as_nanos() >= 8_000_000_000 {
            emit(
                8_000_000_000u64.max(now),
                Response::ApplicationOutcome { code: 0 },
            );
        }

        Ok(StopReason::BoundaryReached)
    }

    fn snapshot(&mut self) -> Result<Self::Snapshot, Self::Error> {
        Ok(self.clone())
    }
}

fn make_crash_sweep_test_driver(
    scenario: CrashSweepScenario,
    reboots: Arc<AtomicUsize>,
) -> Driver<CrashSweepTestNode> {
    let slice = Duration::from_millis(5);
    let mut nodes = vec![
        CrashSweepTestNode::new(Role::Oracle, scenario, reboots.clone()),
        CrashSweepTestNode::new(Role::Service(1), scenario, reboots.clone()),
        CrashSweepTestNode::new(Role::Service(2), scenario, reboots),
    ]
    .into_iter();
    let mut driver = Driver::new_seeded(
        at(0),
        slice,
        7,
        || Ok(()),
        definition("oracle"),
        vec![definition("m1"), definition("m2")],
        vec![],
        seedbox_driver::test_support::floor(slice),
        move |_| Ok(nodes.next().unwrap()),
    )
    .unwrap();
    driver.set_engine(engine());
    driver
}

fn restore_crash_sweep_test_driver(
    cp: &Checkpoint<CrashSweepTestNode>,
) -> Result<Driver<CrashSweepTestNode>, seedbox_driver::driver::Error<String>> {
    let mut driver = Driver::from_checkpoint(
        cp,
        || Ok(()),
        |saved: &CrashSweepTestNode| Ok(saved.clone()),
        |_| unreachable!("no spawns"),
    )?;
    driver.set_engine(engine());
    Ok(driver)
}

#[test]
fn crash_sweep_deduplicates_identical_surviving_disk_digests_and_skips_stateless_tears() {
    use seedbox_driver::pv::CrashDiskMode;
    use seedbox_search::crash_sweep::{crash_sweep, default_crash_modes, CrashSweepConfig};

    let reboots = Arc::new(AtomicUsize::new(0));
    let run = Run::new(
        make_crash_sweep_test_driver(CrashSweepScenario::DigestDedupAndStateless, reboots.clone()),
        Program::default(),
    )
    .unwrap();
    let cfg = CrashSweepConfig {
        horizon: Duration::from_millis(600),
        probe_window: Duration::from_millis(400),
        checkpoint_interval: Duration::from_millis(150),
        crash_points: 2,
        crash_duration: Duration::from_millis(20),
        double_crash: false,
        modes: default_crash_modes(), // 8 modes
        judging: ready_within(Duration::from_millis(100)),
        ..CrashSweepConfig::default()
    };

    let report = crash_sweep(run, &mut restore_crash_sweep_test_driver, &cfg).unwrap();
    // Point 0 targets stateful `m1` (8 modes collapse to 3 distinct surviving
    // digests -> 3 probes); point 1 targets stateless `m2` (disk == None -> 1
    // single crash, 7 sector-slice modes skipped). Total = 4 probes instead of 16!
    assert_eq!(
        report.probes_run, 4,
        "expected 3 distinct stateful digests on m1 + 1 stateless crash on m2, got {:?}",
        report.probes
    );
    assert_eq!(
        reboots.load(Ordering::SeqCst),
        4,
        "skipped duplicate modes must never reboot and run the full recovery window"
    );
    assert!(
        report.unique_hits.iter().any(|h| {
            h.mode == CrashDiskMode::Tear4k { keep_upper: true }
                && h.failure.kind
                    == FailureKind::PropertyViolated {
                        property: "torn_4k_upper_bug".into(),
                    }
        }),
        "distinct Tear4k(true) digest must still run and trigger the torn-page bug: {:?}",
        report.unique_hits
    );
}

#[test]
fn crash_sweep_targets_active_write_burst_over_idle_tail() {
    use seedbox_driver::pv::CrashDiskMode;
    use seedbox_search::crash_sweep::{crash_sweep, CrashSweepConfig};

    let reboots = Arc::new(AtomicUsize::new(0));
    let run = Run::new(
        make_crash_sweep_test_driver(CrashSweepScenario::ActivityWriteBurst, reboots),
        Program::default(),
    )
    .unwrap();
    // Over a 5s horizon, blind uniform sampling for 2 points lands at ~850ms
    // and ~4.15s — completely missing the [200ms, 400ms] WAL burst on m2.
    let cfg = CrashSweepConfig {
        horizon: Duration::from_secs(5),
        probe_window: Duration::from_millis(400),
        checkpoint_interval: Duration::from_millis(500),
        crash_points: 2,
        crash_duration: Duration::from_millis(20),
        double_crash: false,
        modes: vec![CrashDiskMode::AllLost],
        judging: ready_within(Duration::from_millis(100)),
        ..CrashSweepConfig::default()
    };

    let report = crash_sweep(run, &mut restore_crash_sweep_test_driver, &cfg).unwrap();
    assert!(
        report
            .probes
            .iter()
            .all(|p| (200_000_000..=400_000_000).contains(&p.at.as_nanos())),
        "activity-aware crash points must land inside the [200ms, 400ms] write burst: {:?}",
        report.probes
    );
    assert!(
        report.unique_hits.iter().any(|h| {
            h.target.index() == 2
                && h.failure.kind
                    == FailureKind::PropertyViolated {
                        property: "burst_crash_bug".into(),
                    }
        }),
        "target de-aliasing must crash active writer m2 inside its burst: {:?}",
        report.unique_hits
    );
}

#[test]
fn crash_sweep_calibrates_double_crash_to_post_ready_wal_recovery() {
    use seedbox_driver::pv::CrashDiskMode;
    use seedbox_search::crash_sweep::{crash_sweep, CrashSweepConfig};

    let reboots = Arc::new(AtomicUsize::new(0));
    let run = Run::new(
        make_crash_sweep_test_driver(CrashSweepScenario::PostReadyWalDoubleCrash, reboots),
        Program::default(),
    )
    .unwrap();
    let cfg = CrashSweepConfig {
        horizon: Duration::from_millis(600),
        probe_window: Duration::from_millis(600),
        checkpoint_interval: Duration::from_millis(200),
        crash_points: 1,
        crash_duration: Duration::from_millis(20),
        double_crash: true,
        modes: vec![CrashDiskMode::AllLost],
        judging: ready_within(Duration::from_millis(300)),
        ..CrashSweepConfig::default()
    };

    let report = crash_sweep(run, &mut restore_crash_sweep_test_driver, &cfg).unwrap();
    assert!(
        report.unique_hits.iter().any(|h| {
            h.double_crash
                && h.failure.kind
                    == FailureKind::PropertyViolated {
                        property: "wal_recovery_double_crash".into(),
                    }
        }),
        "125ms boot must calibrate double-crash to 165ms post-reboot WAL replay: {:?}",
        report.unique_hits
    );
}

#[test]
fn atlas_unifies_depth1_point_link_late_spine_and_depth2_cascade_bugs() {
    use seedbox_search::{
        atlas::{run_atlas, AtlasConfig},
        repro::Reproducer,
        test_support::{replay_in_world, BranchWorld},
    };

    // 1. Depth-1 exact guest breakpoint (`Happening::on`) + in-phase crash bug
    //    verified through cold-boot `Reproducer` replay!
    #[derive(Clone)]
    struct BreakPointNode {
        idx: usize,
        emitted_ready: bool,
        declared: bool,
        emitted_break: bool,
        resumed_break: bool,
        held: bool,
        crashed_in_break_window: bool,
        crashed: bool,
        emitted_bug: bool,
    }
    impl Machine for BreakPointNode {
        type Context = ();
        type Error = String;
        type Snapshot = Self;
        fn run(
            &mut self,
            context: &mut RunContext<'_, ()>,
            upto: Timestamp,
        ) -> Result<StopReason, Self::Error> {
            use seedbox_driver::pv::SimulationControlId;
            use std::num::NonZeroU32;

            let now = context.clock.now();
            while let Some(input) = context.inbox.take() {
                match input.payload {
                    Request::Crash => {
                        self.crashed = true;
                        self.held = false;
                        // Bug only triggers when crashed AT OR AFTER the 120ms guest breakpoint
                        // (pre-event lead subtraction would miss it!).
                        if self.idx == 1 && (120_000_000..=150_000_000).contains(&now) {
                            self.crashed_in_break_window = true;
                        }
                    }
                    Request::Reboot => {
                        self.crashed = false;
                    }
                    Request::ResumeBreak => {
                        self.held = false;
                    }
                    _ => {}
                }
            }
            if self.crashed {
                return Ok(StopReason::Exited {
                    reached: at(now),
                    reason: ExitReason::Crashed,
                });
            }
            if self.held {
                return Ok(StopReason::Blocked {
                    reached: at(now),
                    deadline: None,
                });
            }
            let mut emit = |t: u64, payload| {
                context.outbox.emit(Output { at: at(t), payload }).unwrap();
            };
            if !self.emitted_ready && upto.as_nanos() >= 10_000_000 {
                self.emitted_ready = true;
                emit(10_000_000u64.max(now), Response::Ready);
            }
            if self.idx == 0 && !self.declared && upto.as_nanos() >= 20_000_000 {
                self.declared = true;
                emit(
                    20_000_000u64.max(now),
                    Response::SimulationControl {
                        id: SimulationControlId {
                            session: NonZeroU32::new(1).unwrap(),
                            request: NonZeroU32::new(1).unwrap(),
                        },
                        payload:
                            br#"{"version":1,"id":1,"op":"declare_breaks","names":["apply_fence"]}"#
                                .to_vec(),
                    },
                );
            }
            if self.idx == 0 && !self.resumed_break && upto.as_nanos() >= 130_000_000 {
                self.resumed_break = true;
                emit(
                    130_000_000u64.max(now),
                    Response::SimulationControl {
                        id: SimulationControlId {
                            session: NonZeroU32::new(1).unwrap(),
                            request: NonZeroU32::new(2).unwrap(),
                        },
                        payload: br#"{"version":1,"id":2,"op":"resume_break","break_id":1}"#
                            .to_vec(),
                    },
                );
            }
            if self.idx == 1 && !self.emitted_break && upto.as_nanos() >= 120_000_000 {
                self.emitted_break = true;
                self.held = true;
                let t = 120_000_000u64.max(now);
                emit(
                    t,
                    Response::Break {
                        name: "apply_fence".into(),
                    },
                );
                return Ok(StopReason::Blocked {
                    reached: at(t),
                    deadline: None,
                });
            }
            if self.idx == 1 && self.crashed_in_break_window && !self.emitted_bug {
                self.emitted_bug = true;
                let payload =
                    br#"{"assert":{"id":"break_in_phase_bug","kind":"never","condition":true}}"#
                        .to_vec();
                emit(
                    now,
                    Response::Property {
                        frame: seedbox_engine_protocol::property::Frame {
                            session: 1,
                            seq: 1,
                            payload,
                        },
                    },
                );
            }
            if self.idx == 0 && upto.as_nanos() >= 1_000_000_000 {
                emit(
                    1_000_000_000u64.max(now),
                    Response::ApplicationOutcome { code: 0 },
                );
            }
            Ok(StopReason::BoundaryReached)
        }
        fn snapshot(&mut self) -> Result<Self::Snapshot, Self::Error> {
            Ok(self.clone())
        }
    }

    struct BreakWorld;
    impl BreakWorld {
        fn make() -> Driver<BreakPointNode> {
            let slice = Duration::from_millis(5);
            let mut nodes = (0..3)
                .map(|idx| BreakPointNode {
                    idx,
                    emitted_ready: false,
                    declared: false,
                    emitted_break: false,
                    resumed_break: false,
                    held: false,
                    crashed_in_break_window: false,
                    crashed: false,
                    emitted_bug: false,
                })
                .collect::<Vec<_>>()
                .into_iter();
            let mut driver = Driver::new_seeded(
                at(0),
                slice,
                11,
                || Ok(()),
                definition("oracle"),
                vec![definition("n1"), definition("n2")],
                vec![],
                seedbox_driver::test_support::floor(slice),
                move |_| Ok(nodes.next().unwrap()),
            )
            .unwrap();
            driver.set_engine(engine());
            driver
        }
        fn restore_cp(
            cp: &Checkpoint<BreakPointNode>,
        ) -> Result<Driver<BreakPointNode>, seedbox_driver::driver::Error<String>> {
            let mut drv = Driver::from_checkpoint(
                cp,
                || Ok(()),
                |s: &BreakPointNode| Ok(s.clone()),
                |_| unreachable!(),
            )?;
            drv.set_engine(engine());
            Ok(drv)
        }
    }
    impl BranchWorld for BreakWorld {
        type Machine = BreakPointNode;
        fn boot(&mut self) -> Result<Run<Self::Machine>, String> {
            Run::new(Self::make(), Program::default()).map_err(|e| e.to_string())
        }
        fn service_names(&self) -> Vec<String> {
            vec!["n1".into(), "n2".into()]
        }
        fn restore(
            &mut self,
            branch: &seedbox_branch::Branch<BreakPointNode>,
        ) -> Result<Run<Self::Machine>, String> {
            branch
                .restore(&mut Self::restore_cp)
                .map_err(|e| e.to_string())
        }
    }

    let bp_cfg = AtlasConfig {
        seed: 7,
        horizon: Duration::from_millis(300),
        checkpoint_interval: Duration::from_millis(100),
        lead_time: Duration::from_millis(30),
        fault_duration: Duration::from_millis(40),
        probe_window: Duration::from_millis(250),
        max_probes: 12,
        max_depth: 2,
        faults: vec![FaultKind::Crash],
        stop_on_first_failure: true,
        auto_shrink: true,
        judging: ready_within(Duration::from_millis(100)),
        ..AtlasConfig::default()
    };
    let bp_report = run_atlas(
        Run::new(BreakWorld::make(), Program::default()).unwrap(),
        &mut BreakWorld::restore_cp,
        &bp_cfg,
    )
    .unwrap();
    let bp_fail = bp_report
        .outcome
        .best_failure()
        .expect("Atlas must catch exact guest breakpoint in-phase bug");
    assert_eq!(
        bp_fail.kind,
        FailureKind::PropertyViolated {
            property: "break_in_phase_bug".into(),
        }
    );
    // Cold-boot Reproducer round-trip verification!
    let services = vec!["n1".to_owned(), "n2".to_owned()];
    let repro = Reproducer::from_failure(7, false, &bp_cfg.judging, &services, bp_fail)
        .unwrap()
        .round_trip()
        .unwrap();
    let cold = replay_in_world(
        &mut BreakWorld,
        &repro,
        &services,
        None,
        seedbox_search::runner::Show::default(),
    )
    .unwrap();
    assert!(
        cold.reproduced && cold.matched_kind,
        "Atlas reproducer must cold-replay cleanly: {cold:?}"
    );

    // 2. Late clean-spine bug (no early-clustering starvation).
    let late_cfg = AtlasConfig {
        seed: 9,
        horizon: Duration::from_millis(500),
        checkpoint_interval: Duration::from_millis(100),
        lead_time: Duration::from_millis(20),
        fault_duration: Duration::from_millis(40),
        probe_window: Duration::from_millis(200),
        max_probes: 16,
        max_depth: 2,
        faults: vec![FaultKind::FreezeProcess],
        stop_on_first_failure: true,
        auto_shrink: false,
        judging: ready_within(Duration::from_millis(100)),
        ..AtlasConfig::default()
    };
    let late_report = run_atlas(
        Run::new(
            make_tree_search_driver(TreeSearchScenario::LateCleanPhase, ["n1", "n2"], None),
            Program::default(),
        )
        .unwrap(),
        &mut restore_tree_search_driver,
        &late_cfg,
    )
    .unwrap();
    assert!(
        late_report.outcome.failures.iter().any(|f| {
            f.kind
                == FailureKind::PropertyViolated {
                    property: "late_clean_phase_bug".into(),
                }
        }),
        "Atlas must reach late-spine bug: {:?}",
        late_report.outcome.probes
    );

    // 3. Depth-2 active degraded-quorum overlap bug (dual-phase promotion + pending_tail).
    let deg_cfg = AtlasConfig {
        seed: 11,
        horizon: Duration::from_millis(400),
        checkpoint_interval: Duration::from_millis(200),
        lead_time: Duration::from_millis(30),
        fault_duration: Duration::from_millis(400),
        probe_window: Duration::from_millis(800),
        max_probes: 16,
        max_depth: 3,
        faults: vec![FaultKind::FreezeProcess],
        detector: Detector {
            keywords: vec!["elect".into(), "failover".into(), "quorum".into()],
            cooldown_ns: 20_000_000,
            after_ns: 0,
        },
        stop_on_first_failure: true,
        auto_shrink: false,
        judging: ready_within(Duration::from_millis(100)),
        ..AtlasConfig::default()
    };
    let deg_report = run_atlas(
        Run::new(
            make_tree_search_driver(
                TreeSearchScenario::DegradedQuorumOverlap,
                ["n1", "n2"],
                None,
            ),
            Program::default(),
        )
        .unwrap(),
        &mut restore_tree_search_driver,
        &deg_cfg,
    )
    .unwrap();
    assert!(
        deg_report.trajectories_promoted >= 1,
        "Atlas must promote depth-1 degraded-quorum trajectory"
    );
    assert!(
        deg_report.outcome.failures.iter().any(|f| {
            f.kind
                == FailureKind::PropertyViolated {
                    property: "degraded_quorum_overlap".into(),
                }
        }),
        "Atlas must catch depth-2 degraded-quorum overlap bug: {:?}",
        deg_report.outcome.failures
    );

    // 4. Depth-2 silent HTTP/1 link bug on promoted child trajectory.
    let link_cfg = AtlasConfig {
        seed: 5,
        horizon: Duration::from_millis(400),
        checkpoint_interval: Duration::from_millis(200),
        lead_time: Duration::from_millis(30),
        fault_duration: Duration::from_millis(80),
        probe_window: Duration::from_millis(500),
        max_probes: 16,
        max_depth: 3,
        faults: vec![FaultKind::Crash],
        detector: Detector {
            keywords: vec!["elect".into()],
            cooldown_ns: 20_000_000,
            after_ns: 0,
        },
        coverage: CoverageConfig {
            links: true,
            ..CoverageConfig::default()
        },
        stop_on_first_failure: true,
        auto_shrink: false,
        judging: ready_within(Duration::from_millis(100)),
        ..AtlasConfig::default()
    };
    let link_report = run_atlas(
        Run::new(
            make_tree_search_driver(
                TreeSearchScenario::SilentHttpLinkRecovery,
                ["n1", "s3"],
                None,
            ),
            Program::default(),
        )
        .unwrap(),
        &mut restore_tree_search_driver,
        &link_cfg,
    )
    .unwrap();
    assert!(
        link_report.trajectories_promoted >= 1,
        "Atlas must promote depth-1 trajectory carrying silent HTTP/1 recovery links"
    );
    assert!(
        link_report.outcome.failures.iter().any(|f| {
            f.kind
                == FailureKind::PropertyViolated {
                    property: "silent_link_lost".into(),
                }
        }),
        "Atlas must catch depth-2 silent HTTP/1 link bug: {:?}",
        link_report.outcome.failures
    );
}

#[test]
fn atlas_deduplicates_crash_disk_digests_and_survives_snapshot_quota() {
    use seedbox_search::{
        atlas::{run_atlas, AtlasConfig},
        crash_sweep::default_crash_modes,
    };

    // Part A: Post-crash `surviving_disk` digest deduplication skips duplicate
    // crash modes without spending budget and still catches `torn_4k_upper_bug`.
    let reboots = Arc::new(AtomicUsize::new(0));
    let disk_cfg = AtlasConfig {
        seed: 13,
        horizon: Duration::from_millis(400),
        checkpoint_interval: Duration::from_millis(200),
        lead_time: Duration::from_millis(20),
        fault_duration: Duration::from_millis(20),
        probe_window: Duration::from_millis(300),
        max_probes: 8,
        max_depth: 1,
        faults: vec![
            FaultKind::CrashPrefix,
            FaultKind::CrashSuffix,
            FaultKind::CrashDropWindow,
            FaultKind::CrashTear4k,
        ],
        crash_modes: default_crash_modes(),
        stop_on_first_failure: false,
        auto_shrink: false,
        judging: ready_within(Duration::from_millis(100)),
        ..AtlasConfig::default()
    };
    let disk_report = run_atlas(
        Run::new(
            make_crash_sweep_test_driver(
                CrashSweepScenario::DigestDedupAndStateless,
                reboots.clone(),
            ),
            Program::default(),
        )
        .unwrap(),
        &mut restore_crash_sweep_test_driver,
        &disk_cfg,
    )
    .unwrap();
    assert!(
        disk_report.crash_modes_deduped > 0,
        "duplicate surviving_disk digests must be short-circuited: {disk_report:?}"
    );
    assert!(
        disk_report.outcome.failures.iter().any(|f| {
            f.kind
                == FailureKind::PropertyViolated {
                    property: "torn_4k_upper_bug".into(),
                }
        }),
        "distinct Tear4k(true) digest must still run and trigger torn_4k_upper_bug: {:?}",
        disk_report.outcome.failures
    );

    // Part B: Tight snapshot store quota forces eviction/thinning while keeping
    // `trajectories[0].checkpoints[0]` permanently pinned so `auto_shrink` succeeds!
    let quota = Arc::new(LiveQuota {
        live: AtomicUsize::new(0),
        // Allow only 4 live service snapshots total (= 2 full 2-service branches).
        limit: 4,
    });
    let quota_cfg = AtlasConfig {
        seed: 3,
        horizon: Duration::from_millis(500),
        checkpoint_interval: Duration::from_millis(100),
        lead_time: Duration::from_millis(20),
        fault_duration: Duration::from_millis(40),
        probe_window: Duration::from_millis(200),
        max_probes: 12,
        max_depth: 3,
        max_trajectories: 4,
        faults: vec![FaultKind::FreezeProcess],
        stop_on_first_failure: true,
        auto_shrink: true,
        judging: ready_within(Duration::from_millis(100)),
        ..AtlasConfig::default()
    };
    let quota_report = run_atlas(
        Run::new(
            make_tree_search_driver(
                TreeSearchScenario::LateCleanPhase,
                ["n1", "n2"],
                Some(quota),
            ),
            Program::default(),
        )
        .unwrap(),
        &mut restore_tree_search_driver,
        &quota_cfg,
    )
    .unwrap();
    assert!(
        !quota_report.outcome.failures.is_empty(),
        "Atlas must still find the bug under tight snapshot quota"
    );
    assert!(
        !quota_report.outcome.shrunk.is_empty(),
        "pinned root checkpoint[0] must survive quota pressure so auto_shrink succeeds"
    );
}

#[test]
fn atlas_shared_multi_lane_runs_deterministically_across_threads() {
    use seedbox_search::atlas::{
        run_atlas, AtlasConfig, AtlasReport, FactorizedPosterior, SharedCampaignMemory,
    };

    #[derive(Debug, PartialEq, Eq)]
    struct ProbeSig {
        step: usize,
        parent: usize,
        depth: usize,
        reason: String,
        rewind_to_ns: u64,
        faults: Vec<(seedbox_driver::driver::MachineId, FaultKind)>,
        fault_label: String,
        until_ns: u64,
        decided: bool,
        failure: Option<String>,
        score_bits: u64,
        brand_new: usize,
        kept: bool,
    }

    let summarize = |r: &AtlasReport| -> Vec<ProbeSig> {
        r.outcome
            .probes
            .iter()
            .map(|p| ProbeSig {
                step: p.step,
                parent: p.parent,
                depth: p.depth,
                reason: p.event.reason.clone(),
                rewind_to_ns: p.rewind_to.as_nanos(),
                faults: p.faults.clone(),
                fault_label: p.fault_label.clone(),
                until_ns: p.verdict.until.as_nanos(),
                decided: p.verdict.decided,
                failure: p.verdict.failure.clone(),
                score_bits: p.verdict.score.to_bits(),
                brand_new: p.verdict.brand_new,
                kept: p.verdict.kept,
            })
            .collect()
    };

    let run_campaign = |reverse_spawn: bool| -> (Vec<Vec<ProbeSig>>, FactorizedPosterior) {
        let shared = Arc::new(SharedCampaignMemory::new(3));
        let start_barrier = Arc::new(std::sync::Barrier::new(3));
        let seeds = [11u64, 22, 33];
        let order: Vec<usize> = if reverse_spawn {
            vec![2, 1, 0]
        } else {
            vec![0, 1, 2]
        };
        let results: std::sync::Mutex<std::collections::BTreeMap<usize, Vec<ProbeSig>>> =
            std::sync::Mutex::new(std::collections::BTreeMap::new());

        std::thread::scope(|scope| {
            for &slot in &order {
                let shared = Arc::clone(&shared);
                let start_barrier = Arc::clone(&start_barrier);
                let results = &results;
                let seed = seeds[slot];
                scope.spawn(move || {
                    // Synchronize launch deterministically without host sleeps;
                    // yield extra times on reversed slots to scramble arrival order.
                    start_barrier.wait();
                    let yields = if reverse_spawn {
                        slot * 3
                    } else {
                        (2 - slot) * 3
                    };
                    for _ in 0..yields {
                        std::thread::yield_now();
                    }
                    let run = Run::new(
                        make_tree_search_driver(
                            TreeSearchScenario::DegradedQuorumOverlap,
                            ["n1", "n2"],
                            None,
                        ),
                        Program::default(),
                    )
                    .unwrap();
                    let cfg = AtlasConfig {
                        seed,
                        horizon: Duration::from_millis(400),
                        checkpoint_interval: Duration::from_millis(200),
                        lead_time: Duration::from_millis(30),
                        fault_duration: Duration::from_millis(400),
                        probe_window: Duration::from_millis(700),
                        max_probes: 8,
                        max_depth: 3,
                        faults: vec![FaultKind::FreezeProcess, FaultKind::Pause],
                        detector: Detector {
                            keywords: vec!["elect".into(), "failover".into(), "quorum".into()],
                            cooldown_ns: 20_000_000,
                            after_ns: 0,
                        },
                        stop_on_first_failure: false,
                        auto_shrink: false,
                        sync_epoch_probes: 2,
                        shared: Some(shared),
                        lane_slot: slot,
                        judging: ready_within(Duration::from_millis(100)),
                        ..AtlasConfig::default()
                    };
                    let report = run_atlas(run, &mut restore_tree_search_driver, &cfg).unwrap();
                    results.lock().unwrap().insert(slot, summarize(&report));
                });
            }
        });

        let per_lane: Vec<Vec<ProbeSig>> = results.into_inner().unwrap().into_values().collect();
        let final_posterior = (*shared.snapshot()).clone();
        (per_lane, final_posterior)
    };

    let (lanes_a, post_a) = run_campaign(false);
    let (lanes_b, post_b) = run_campaign(true);
    assert_eq!(lanes_a.len(), 3);
    assert_eq!(
        lanes_a, lanes_b,
        "Atlas-Shared per-lane ProbeRecords must be bit-for-bit identical across thread schedules"
    );
    assert_eq!(
        post_a, post_b,
        "Atlas-Shared final FactorizedPosterior must be identical across thread schedules"
    );
    assert!(
        post_a.total_pulls >= 12,
        "expected shared pulls across 3 lanes: {post_a:?}"
    );
}

/// `--lanes` decides how many of a group run at once, not what they try.
#[test]
fn atlas_shared_probes_do_not_depend_on_lanes() {
    use seedbox_search::atlas::{run_atlas, AtlasConfig, Lanes, SharedCampaignMemory};
    let campaign = |lanes: usize| {
        let out = std::sync::Mutex::new(std::collections::BTreeMap::new());
        let lanes = Arc::new(Lanes::new(lanes));
        let shared = Arc::new(SharedCampaignMemory::new(3).sharing(Arc::clone(&lanes)));
        std::thread::scope(|scope| {
            for (slot, seed) in [11u64, 22, 33].into_iter().enumerate() {
                let (shared, lanes, out) = (Arc::clone(&shared), &lanes, &out);
                scope.spawn(move || {
                    let _place = lanes.enter();
                    let cfg = AtlasConfig {
                        seed,
                        horizon: Duration::from_millis(400),
                        checkpoint_interval: Duration::from_millis(200),
                        lead_time: Duration::from_millis(30),
                        fault_duration: Duration::from_millis(400),
                        probe_window: Duration::from_millis(700),
                        max_probes: 8,
                        faults: vec![FaultKind::FreezeProcess, FaultKind::Pause],
                        stop_on_first_failure: false,
                        auto_shrink: false,
                        shared: Some(shared),
                        lane_slot: slot,
                        judging: ready_within(Duration::from_millis(100)),
                        ..AtlasConfig::default()
                    };
                    let run = Run::new(
                        make_tree_search_driver(
                            TreeSearchScenario::DegradedQuorumOverlap,
                            ["n1", "n2"],
                            None,
                        ),
                        Program::default(),
                    )
                    .unwrap();
                    let r = run_atlas(run, &mut restore_tree_search_driver, &cfg).unwrap();
                    let probes: Vec<_> = (r.outcome.probes.iter())
                        .map(|p| {
                            format!(
                                "{}@{} {:?}",
                                p.fault_label,
                                p.rewind_to.as_nanos(),
                                p.verdict.failure
                            )
                        })
                        .collect();
                    out.lock().unwrap().insert(seed, probes);
                });
            }
        });
        out.into_inner().unwrap()
    };
    let three = campaign(3);
    for lanes in [1, 2, 3] {
        assert_eq!(three, campaign(lanes), "lanes {lanes}");
    }
}

/// Every finding of a deep search must reproduce from a cold boot.
#[test]
fn every_deep_atlas_finding_replays_cold() {
    use seedbox_search::{
        atlas::{run_atlas, AtlasConfig},
        repro::Reproducer,
        test_support::{replay_in_world, BranchWorld},
    };
    struct Tree(TreeSearchScenario, [&'static str; 2]);
    impl BranchWorld for Tree {
        type Machine = TreeSearchNode;
        fn boot(&mut self) -> Result<Run<Self::Machine>, String> {
            Run::new(
                make_tree_search_driver(self.0, self.1, None),
                Program::default(),
            )
            .map_err(|e| e.to_string())
        }
        fn service_names(&self) -> Vec<String> {
            self.1.map(str::to_owned).to_vec()
        }
        fn restore(
            &mut self,
            branch: &seedbox_branch::Branch<TreeSearchSnapshot>,
        ) -> Result<Run<Self::Machine>, String> {
            branch
                .restore(&mut restore_tree_search_driver)
                .map_err(|e| e.to_string())
        }
    }
    let (mut total, mut deep) = (0, 0);
    for (scenario, names) in [
        (TreeSearchScenario::DegradedQuorumOverlap, ["n1", "n2"]),
        (TreeSearchScenario::LateCleanPhase, ["n1", "n2"]),
        (TreeSearchScenario::EarlyRecoveryShortFault, ["n1", "n2"]),
        (TreeSearchScenario::SilentHttpLinkRecovery, ["n1", "s3"]),
    ] {
        for seed in 1..=6 {
            let cfg = AtlasConfig {
                seed,
                horizon: Duration::from_millis(400),
                checkpoint_interval: Duration::from_millis(200),
                lead_time: Duration::from_millis(30),
                fault_duration: Duration::from_millis(200),
                probe_window: Duration::from_millis(700),
                max_probes: 24,
                faults: vec![
                    FaultKind::Crash,
                    FaultKind::Pause,
                    FaultKind::FreezeProcess,
                    FaultKind::CrashRecovery,
                    FaultKind::Partition,
                ],
                stop_on_first_failure: false,
                auto_shrink: true,
                judging: ready_within(Duration::from_millis(100)),
                ..AtlasConfig::default()
            };
            let mut world = Tree(scenario, names);
            let r =
                run_atlas(world.boot().unwrap(), &mut restore_tree_search_driver, &cfg).unwrap();
            deep += r
                .outcome
                .probes
                .iter()
                .filter(|p| p.depth > 1 && p.failed())
                .count();
            let services = world.service_names();
            for f in r
                .outcome
                .failures
                .iter()
                .chain(r.outcome.shrunk.iter().map(|s| &s.failure))
            {
                total += 1;
                let repro = Reproducer::from_failure(seed, false, &cfg.judging, &services, f)
                    .unwrap()
                    .round_trip()
                    .unwrap();
                let cold = replay_in_world(
                    &mut world,
                    &repro,
                    &services,
                    None,
                    seedbox_search::runner::Show::default(),
                )
                .unwrap();
                assert!(
                    cold.reproduced && cold.matched_kind,
                    "{names:?} seed {seed}: {f:?} {cold:?}"
                );
            }
        }
    }
    assert!(deep > 0 && total > deep, "{deep} of {total}");
}

/// A lane that dies after sharing a finding must not take the finding with it.
#[test]
fn a_lane_that_errors_keeps_what_it_found() {
    use seedbox_search::atlas::{run_atlas, AtlasConfig, SharedCampaignMemory};
    let shared = Arc::new(SharedCampaignMemory::new(1));
    let cfg = AtlasConfig {
        seed: 9,
        horizon: Duration::from_millis(500),
        checkpoint_interval: Duration::from_millis(100),
        lead_time: Duration::from_millis(20),
        fault_duration: Duration::from_millis(40),
        probe_window: Duration::from_millis(200),
        max_probes: 32,
        faults: vec![FaultKind::FreezeProcess],
        stop_on_first_failure: false,
        sync_epoch_probes: 1,
        shared: Some(Arc::clone(&shared)),
        judging: ready_within(Duration::from_millis(100)),
        ..AtlasConfig::default()
    };
    let mem = Arc::clone(&shared);
    let mut restore = move |cp: &Checkpoint<TreeSearchSnapshot>| {
        if mem.snapshot().shrunk_signatures.is_empty() {
            restore_tree_search_driver(cp)
        } else {
            Err(seedbox_driver::driver::Error::Failed)
        }
    };
    let run = Run::new(
        make_tree_search_driver(TreeSearchScenario::LateCleanPhase, ["n1", "n2"], None),
        Program::default(),
    )
    .unwrap();
    let report = run_atlas(run, &mut restore, &cfg).unwrap();
    assert!(report.error.is_some(), "the lane did not error");
    assert!(!shared.snapshot().shrunk_signatures.is_empty());
    assert!(!report.outcome.failures.is_empty());
}

/// A capped sweep spreads its forks over the points and the modes.
#[test]
fn crash_sweep_shares_a_budget_between_points_and_modes() {
    use seedbox_search::crash_sweep::{crash_sweep, CrashSweepConfig};
    let sweep = |max_probes, stop_on_first_failure| {
        let run = Run::new(
            make_driver_with_slice(BugMode::CrashDiskRecovery, None, Duration::from_micros(10)),
            Program::default(),
        )
        .unwrap();
        let cfg = CrashSweepConfig {
            horizon: Duration::from_micros(400),
            probe_window: Duration::from_millis(2),
            checkpoint_interval: Duration::from_micros(40),
            crash_points: 4,
            crash_duration: Duration::from_micros(20),
            double_crash: false,
            judging: ready_within(Duration::from_micros(50)),
            max_probes,
            stop_on_first_failure,
            ..CrashSweepConfig::default()
        };
        crash_sweep(run, &mut restore_driver, &cfg).unwrap()
    };
    let all = sweep(None, false);
    assert_eq!(all.probes_run, 4 * 8);

    let capped = sweep(Some(10), false);
    assert_eq!(capped.probes_run, 10);
    let points: std::collections::BTreeSet<_> = capped.probes.iter().map(|p| p.at).collect();
    assert_eq!(points.len(), 4);
    let modes: std::collections::BTreeSet<_> = capped
        .probes
        .iter()
        .map(|p| format!("{:?}", p.mode))
        .collect();
    assert_eq!(modes.len(), 8, "{modes:?}");

    let first = sweep(None, true);
    assert_eq!(first.unique_hits.len(), 1);
    let hit = first.first_hit.expect("the sweep hit");
    assert_eq!(hit.step, first.probes_run);
    assert!(first.probes.last().unwrap().failed);
}

/// Where a fault lands when its machine is held at a breakpoint, crashes twice
/// or fails without one.
mod fault_aiming {
    use super::*;
    use seedbox_driver::pv::{
        ApplicationCommand, CommandResult, CrashDiskMode, DeviceFault, SimulationControlId,
    };
    use seedbox_search::crash_sweep::{crash_sweep, CrashSweepConfig};
    use std::{collections::VecDeque, num::NonZeroU32};

    const MS: u64 = 1_000_000;

    fn call(n: u32, fields: &str) -> Response {
        Response::SimulationControl {
            id: SimulationControlId {
                session: NonZeroU32::new(1).unwrap(),
                request: NonZeroU32::new(n).unwrap(),
            },
            payload: format!("{{\"version\":1,\"id\":{n},{fields}}}").into_bytes(),
        }
    }

    fn line(text: &str) -> Response {
        Response::ApplicationOutput {
            stream: Stream::Stdout,
            bytes: format!("{text}\n").into_bytes(),
        }
    }

    fn property(id: &str) -> Response {
        Response::Property {
            frame: seedbox_engine_protocol::property::Frame {
                session: 1,
                seq: 1,
                payload: format!(r#"{{"assert":{{"id":"{id}","kind":"never","condition":true}}}}"#)
                    .into_bytes(),
            },
        }
    }

    /// Emits a script; holds at a declared breakpoint as PV does; violates
    /// `frozen` when its process is frozen. With `disk`, nothing is unflushed
    /// until it is rebooted; recovery then leaves writes unflushed, so only a
    /// second crash can tear them, and a kept suffix of them is corruption.
    #[derive(Clone, Default)]
    struct Guest {
        script: VecDeque<(u64, Response)>,
        declared: Vec<String>,
        held: bool,
        crashed: bool,
        disk: bool,
        boot: u64,
        ready_due: Option<u64>,
        mode: Option<CrashDiskMode>,
        digest: char,
        corrupt: bool,
        bug: Option<&'static str>,
    }

    impl Machine for Guest {
        type Context = ();
        type Error = String;
        type Snapshot = Self;

        fn execution_evidence(
            &mut self,
        ) -> Result<Option<seedbox_machine::machine::ExecutionEvidence>, String> {
            use seedbox_machine::machine::{EvidenceDisposition, ExecutionEvidence};
            Ok(self.disk.then(|| ExecutionEvidence {
                boot: self.boot,
                disposition: if self.crashed {
                    EvidenceDisposition::Crashed
                } else {
                    EvidenceDisposition::Live
                },
                witness: "a".repeat(64),
                disk: Some(self.digest.to_string().repeat(64)),
            }))
        }

        fn run(
            &mut self,
            c: &mut RunContext<'_, ()>,
            upto: Timestamp,
        ) -> Result<StopReason, String> {
            let now = c.clock.now();
            let mut acks = Vec::new();
            while let Some(input) = c.inbox.take() {
                match input.payload {
                    Request::Crash => {
                        self.crashed = true;
                        self.held = false;
                        // The first crash finds everything flushed.
                        if self.boot >= 1
                            && matches!(self.mode, Some(CrashDiskMode::SuffixPermille { .. }))
                        {
                            self.digest = '2';
                            self.corrupt = true;
                        }
                    }
                    Request::Reboot => {
                        self.crashed = false;
                        self.boot += 1;
                        self.ready_due = Some(now + 10 * MS);
                        if self.corrupt {
                            self.bug = Some("torn_recovery");
                        }
                    }
                    Request::InstallFault {
                        fault: DeviceFault::CrashDisk { mode },
                        ..
                    } => self.mode = Some(mode),
                    Request::HealFault { .. } => self.mode = None,
                    Request::DeclareBreaks { names } => self.declared = names,
                    Request::ResumeBreak => self.held = false,
                    Request::Application { id, command } => {
                        acks.push(id);
                        if matches!(command, ApplicationCommand::Pause) {
                            self.bug = Some("frozen");
                        }
                    }
                    _ => {}
                }
            }
            if self.crashed {
                return Ok(StopReason::Exited {
                    reached: at(now),
                    reason: ExitReason::Crashed,
                });
            }
            let mut emit = |t: u64, payload| c.outbox.emit(Output { at: at(t), payload }).unwrap();
            for id in acks {
                emit(
                    now,
                    Response::CommandAcknowledged {
                        id,
                        result: CommandResult::Completed,
                    },
                );
            }
            if self.held {
                return Ok(StopReason::Blocked {
                    reached: at(now),
                    deadline: None,
                });
            }
            if let Some(due) = self.ready_due.filter(|&due| due <= upto.as_nanos()) {
                self.ready_due = None;
                emit(due.max(now), Response::Ready);
            }
            if let Some(bug) = self.bug.take() {
                emit(now.max(upto.as_nanos()), property(bug));
                return Ok(StopReason::BoundaryReached);
            }
            while self
                .script
                .front()
                .is_some_and(|(t, _)| *t <= upto.as_nanos())
            {
                let (t, payload) = self.script.pop_front().unwrap();
                let t = t.max(now);
                if let Response::Break { name } = &payload {
                    if !self.declared.contains(name) {
                        continue;
                    }
                    self.held = true;
                    emit(t, payload);
                    return Ok(StopReason::Blocked {
                        reached: at(t),
                        deadline: None,
                    });
                }
                emit(t, payload);
            }
            Ok(StopReason::BoundaryReached)
        }

        fn snapshot(&mut self) -> Result<Self, String> {
            Ok(self.clone())
        }
    }

    fn driver(
        oracle: Vec<(u64, Response)>,
        worker: Vec<(u64, Response)>,
        disk: bool,
    ) -> Driver<Guest> {
        let slice = Duration::from_millis(1);
        let guest = |script: Vec<(u64, Response)>, disk| Guest {
            script: script.into_iter().map(|(t, r)| (t * MS, r)).collect(),
            ready_due: Some(10 * MS),
            digest: '1',
            disk,
            ..Guest::default()
        };
        let mut nodes = vec![guest(oracle, false), guest(worker, disk)].into_iter();
        let mut driver = Driver::new_seeded(
            at(0),
            slice,
            7,
            || Ok(()),
            definition("oracle"),
            vec![definition("m1")],
            vec![],
            seedbox_driver::test_support::floor(slice),
            move |_| Ok(nodes.next().unwrap()),
        )
        .unwrap();
        driver.set_engine(engine());
        driver
    }

    fn restore(
        cp: &Checkpoint<Guest>,
    ) -> Result<Driver<Guest>, seedbox_driver::driver::Error<String>> {
        let mut driver = Driver::from_checkpoint(
            cp,
            || Ok(()),
            |saved: &Guest| Ok(saved.clone()),
            |_| unreachable!("no spawns"),
        )?;
        driver.set_engine(engine());
        Ok(driver)
    }

    /// `m1` hits a breakpoint at 300ms, and the oracle resumes it at 330ms.
    fn breakpoint_world() -> Driver<Guest> {
        driver(
            vec![
                (20, call(1, r#""op":"declare_breaks","names":["apply"]"#)),
                (330, call(2, r#""op":"resume_break","break_id":1"#)),
                (900, Response::ApplicationOutcome { code: 0 }),
            ],
            vec![
                (
                    300,
                    Response::Break {
                        name: "apply".into(),
                    },
                ),
                (331, line("wal flush")),
            ],
            true,
        )
    }

    /// Freezing `m1` always fails, so a probe aimed at its breakpoint must fail.
    fn freeze_at_the_breakpoint(reallocate: bool) {
        let run = Run::new(breakpoint_world(), Program::default()).unwrap();
        let report = run_scout(
            run,
            &mut restore,
            &ScoutConfig {
                seed: 1,
                horizon: Duration::from_millis(600),
                checkpoint_interval: Duration::from_millis(100),
                lead_time: Duration::from_millis(50),
                fault_duration: Duration::from_millis(40),
                probe_window: Duration::from_millis(300),
                max_probes: 6,
                faults: vec![FaultKind::FreezeProcess],
                detector: Detector {
                    keywords: vec![],
                    ..Detector::default()
                },
                stop_on_first_failure: false,
                auto_shrink: false,
                reallocate,
                judging: ready_within(Duration::from_millis(100)),
                ..ScoutConfig::default()
            },
        )
        .unwrap();
        let probes = report.outcome.probes.iter().filter(|p| p.step > 0);
        let missed = probes.clone().filter(|p| !p.failed()).count();
        assert_eq!(
            missed,
            0,
            "{missed} of {} probes injected nothing",
            probes.count()
        );
    }

    #[test]
    fn scout_faults_a_machine_at_its_breakpoint() {
        freeze_at_the_breakpoint(false);
    }

    #[test]
    fn reallocate_faults_a_machine_at_its_breakpoint() {
        freeze_at_the_breakpoint(true);
    }

    #[test]
    fn crash_sweep_survives_a_breakpoint_held_at_its_anchor() {
        let run = Run::new(breakpoint_world(), Program::default()).unwrap();
        let report = crash_sweep(
            run,
            &mut restore,
            &CrashSweepConfig {
                horizon: Duration::from_millis(600),
                probe_window: Duration::from_millis(200),
                checkpoint_interval: Duration::from_millis(100),
                crash_points: 2,
                crash_duration: Duration::from_millis(20),
                double_crash: false,
                modes: vec![
                    CrashDiskMode::AllLost,
                    CrashDiskMode::Tear4k { keep_upper: true },
                ],
                judging: ready_within(Duration::from_millis(100)),
                ..CrashSweepConfig::default()
            },
        );
        let report = report.expect("a held breakpoint must not abort the sweep");
        assert!(report.probes_run > 0);
    }

    #[test]
    fn crash_sweep_double_crash_modes_differ_in_the_second_crash() {
        let run = Run::new(
            driver(
                vec![(2_000, Response::ApplicationOutcome { code: 0 })],
                vec![(300, line("wal flush"))],
                true,
            ),
            Program::default(),
        )
        .unwrap();
        let report = crash_sweep(
            run,
            &mut restore,
            &CrashSweepConfig {
                horizon: Duration::from_millis(600),
                probe_window: Duration::from_millis(400),
                checkpoint_interval: Duration::from_millis(100),
                crash_points: 1,
                crash_duration: Duration::from_millis(20),
                double_crash: true,
                modes: vec![
                    CrashDiskMode::AllLost,
                    CrashDiskMode::SuffixPermille { permille: 500 },
                    CrashDiskMode::Tear4k { keep_upper: false },
                ],
                judging: ready_within(Duration::from_millis(100)),
                ..CrashSweepConfig::default()
            },
        )
        .unwrap();
        assert!(
            report.unique_hits.iter().any(|h| h.double_crash),
            "the suffix double crash corrupts the disk"
        );
        // Every single crash leaves the same disk, and tearing leaves what
        // losing everything does after both crashes of a double.
        let ran: Vec<_> = report
            .probes
            .iter()
            .map(|p| (p.mode, p.double_crash))
            .collect();
        assert_eq!(
            ran,
            [
                (CrashDiskMode::AllLost, false),
                (CrashDiskMode::AllLost, true),
                (CrashDiskMode::SuffixPermille { permille: 500 }, true),
            ]
        );
    }

    #[test]
    fn crash_sweep_arms_the_disk_mode_before_a_breakpoint() {
        let run = Run::new(breakpoint_world(), Program::default()).unwrap();
        let report = crash_sweep(
            run,
            &mut restore,
            &CrashSweepConfig {
                horizon: Duration::from_millis(600),
                probe_window: Duration::from_millis(400),
                checkpoint_interval: Duration::from_millis(100),
                crash_points: 1,
                crash_duration: Duration::from_millis(20),
                double_crash: true,
                modes: vec![CrashDiskMode::SuffixPermille { permille: 500 }],
                judging: ready_within(Duration::from_millis(100)),
                ..CrashSweepConfig::default()
            },
        )
        .unwrap();
        assert_eq!(
            report.probes[0].at,
            at(300 * MS),
            "the point is the breakpoint"
        );
        assert!(
            report.unique_hits.iter().any(|h| h.double_crash),
            "a machine held at its breakpoint refused the disk mode"
        );
    }

    #[test]
    fn explore_records_a_failure_that_needed_no_fault() {
        for bandit in [true, false] {
            // `m1` breaks a property at 450ms whatever is done to it.
            let run = Run::new(
                driver(
                    vec![(2_000, Response::ApplicationOutcome { code: 0 })],
                    vec![(450, property("always"))],
                    false,
                ),
                Program::default(),
            )
            .unwrap();
            let report = explore(
                run,
                &mut restore,
                &ExploreConfig {
                    seed: 1,
                    budget: 2,
                    max_depth: 5,
                    max_frontier: 2,
                    step_window: Duration::from_millis(100),
                    fault_duration_min: Duration::from_millis(10),
                    fault_duration_max: Duration::from_millis(20),
                    faults: vec![FaultKind::ClockSkew],
                    auto_shrink: false,
                    no_break_window: Duration::ZERO,
                    coverage: CoverageConfig {
                        bandit,
                        ..CoverageConfig::default()
                    },
                    judging: ready_within(Duration::from_millis(100)),
                    ..ExploreConfig::default()
                },
            )
            .unwrap();
            assert!(
                !report.outcome.failures.is_empty(),
                "bandit={bandit}: the clean run failed and nothing was reported"
            );
        }
    }

    #[test]
    fn chain_stage2_point_faults_reach_past_their_event() {
        use seedbox_search::chain::{run_chain, ChainConfig};
        let run = Run::new(
            make_tree_search_driver(
                TreeSearchScenario::EarlyRecoveryShortFault,
                ["n1", "n2"],
                None,
            ),
            Program::default(),
        )
        .unwrap();
        let report = run_chain(
            run,
            &mut restore_tree_search_driver,
            &ChainConfig {
                seed: 3,
                horizon: Duration::from_millis(400),
                checkpoint_interval: Duration::from_millis(100),
                lead_time: Duration::from_millis(30),
                fault_duration: Duration::from_millis(80),
                recovery_window: Duration::from_millis(500),
                probe_window: Duration::from_millis(400),
                stage1_candidates: 1,
                max_stage1_roots: 1,
                stage2_probes: 24,
                faults: vec![FaultKind::FreezeProcess, FaultKind::Crash],
                stop_on_first_failure: false,
                auto_shrink: false,
                judging: ready_within(Duration::from_millis(100)),
                ..ChainConfig::default()
            },
        )
        .unwrap();
        let offsets: Vec<i64> = (report.outcome.probes.iter())
            .filter(|p| p.depth == 2)
            .map(|p| p.rewind_to.as_nanos() as i64 - p.event.at.as_nanos() as i64)
            .collect();
        assert!(
            offsets.iter().any(|&o| o > 0),
            "no in-phase offset in {offsets:?}"
        );
    }

    #[test]
    fn a_branch_ten_times_as_lopsided_as_clean_traffic_scores() {
        use seedbox_driver::driver::WorldFootprint;
        use seedbox_search::signals::Novelty;
        let sent = |a, b| WorldFootprint {
            per_machine_sent: vec![0, a, b],
            ..WorldFootprint::default()
        };
        // A clean 12 s run in which a leader sends a little more than a follower.
        let mut novelty = Novelty::new();
        novelty.prime_wire_footprint(&sent(12_000, 10_800));
        // From 6 s, 1 s of faulted run: the clean share is 1000 to 900.
        let parent = sent(6_000, 5_400);
        let scored = novelty.observe_guided_with_parent(
            Guidance::LogAndWire,
            &Default::default(),
            &Default::default(),
            Some(&sent(7_000, 5_400)),
            Some(&parent),
            &[],
        );
        assert!(
            scored.wire_new > 0,
            "a silent follower scored nothing: {scored:?}"
        );
    }
}
