//! Contract tests for `seedbox-search` v2 effort scaling, wave-synchronized
//! lane invariance, wall-budget replay identity, write-order crash consistency
//! preview/dedup, and cold-boot reproducer closure.
use seedbox_branch::{Branch, Program, Restore, Run};
use seedbox_driver::{
    driver::{faults::Engine, Checkpoint, Driver},
    pv::{CrashDiskMode, Output, Request, Response, Stream},
    test_support::definition,
};
use seedbox_machine::machine::{
    disk::Store, BlockCoverage, CoverageBlock, DiskEpochRecord, DiskTelemetry, ExitReason, Machine,
    RunContext, StopReason, Timestamp,
};
use seedbox_search::{
    effort::{EffortLevel, FaultMenuSpec, SeedPoolSpec},
    faults::FaultKind,
    hunt::{
        load_known_bucket_signatures, run_hunt_in_world, CampaignStopReason, HuntConfig,
        HuntReport, HuntWorldFactory,
    },
    repro::{Judging, Reproducer},
    runner::Show,
    shrink::{shrink, ShrinkConfig},
    test_support::{replay_in_world, BranchWorld},
    triage_failure,
    wave::EmitterKind,
    FailureKind, Observation,
};
use std::{
    collections::BTreeMap,
    fs,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};

fn at(ns: u64) -> Timestamp {
    Timestamp::from_nanos(ns)
}

fn engine() -> Engine {
    Engine {
        backend: seedbox_spec::backend::CpuBackend::Pv,
        architecture: seedbox_spec::definition::Architecture::Aarch64,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Role {
    Oracle,
    Service(usize),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Scenario {
    /// Multi-bug scenario exercising:
    /// 1. Stage-I election crash window (`split_brain`)
    /// 2. Noisy healed transient decoys (unique numbers on Pause)
    /// 3. Stage-II depth-2 double reboot (`double_reboot_bug`)
    /// 4. Stage-III compound fault (`skew_and_partition_bug` when ClockSkew/Drift
    ///    and Partition/QuorumSplit both touch the cluster).
    EscalatingCluster,
    /// Storage crash-consistency scenario with a real `Store` overlay:
    /// writes payload at LBA 512 (seq 1) then commit header at LBA 0 (seq 2).
    /// Fails if recovery sees header committed without payload (`KeepLastWriteRequest` /
    /// `WriteOrderSuffixPermille` — invisible to LBA-ordered `PrefixPermille`).
    WriteOrderCommitBeforeData,
    /// Harder 3-node scenario for Pass 2 search-quality benchmarking:
    /// 1. `recovery_race_bug`: requires a depth-1 Crash on m1 (rebooting into
    ///    boot 1), which emits a `"recovering"` milestone during the post-step
    ///    recovery window (`t_reboot + 80..120ns`), followed by a depth-2 fault
    ///    hitting that narrow recovery window `[t_reboot + 60, t_reboot + 160]`.
    /// 2. `cross_family_compound_bug`: requires BOTH a `DiskClock` fault
    ///    (`ClockSkew`/`Drift`) AND a `Topology`/`SuspendCpu` fault within the
    ///    same compound step on m1/m2/m3 under `FaultMenuSpec::Auto`.
    DeepCompoundAndRecovery,
    /// Multi-bug masking scenario:
    /// - `m1` emits a non-fatal known bug (`known_torn_write`) on `boot >= 1`,
    ///   and a deeper bug (`depth2_after_known_bug`) on `boot >= 2`.
    /// - `m2` emits a second independent bug (`masked_second_bug`) whenever
    ///   paused/partitioned.
    MaskedSecondBug,
}

#[derive(Clone)]
struct ContractNode {
    role: Role,
    scenario: Scenario,
    crashed: bool,
    boot: u64,
    emitted_ready: bool,
    emitted_milestone: bool,
    crashed_in_election: bool,
    saw_clock_fault: bool,
    saw_partition_or_pause: bool,
    last_clock_fault_ns: Option<u64>,
    last_non_clock_fault_ns: Option<u64>,
    hit_simultaneous_compound: bool,
    rebooted_at_ns: Option<u64>,
    last_run_at_ns: u64,
    emitted_recovery_milestone: bool,
    hit_recovery_race: bool,
    crash_disk_mode: Option<CrashDiskMode>,
    store: Option<Store>,
    flushes: u64,
    writes: u64,
    epochs: Vec<DiskEpochRecord>,
    corrupted_after_reboot: bool,
}

impl ContractNode {
    fn new(role: Role, scenario: Scenario) -> Self {
        let store = if scenario == Scenario::WriteOrderCommitBeforeData
            && matches!(role, Role::Service(1))
        {
            Some(Store::zeroed(1024).unwrap())
        } else {
            None
        };
        Self {
            role,
            scenario,
            crashed: false,
            boot: 0,
            emitted_ready: false,
            emitted_milestone: false,
            crashed_in_election: false,
            saw_clock_fault: false,
            saw_partition_or_pause: false,
            last_clock_fault_ns: None,
            last_non_clock_fault_ns: None,
            hit_simultaneous_compound: false,
            rebooted_at_ns: None,
            last_run_at_ns: 0,
            emitted_recovery_milestone: false,
            hit_recovery_race: false,
            crash_disk_mode: None,
            store,
            flushes: 0,
            writes: 0,
            epochs: Vec::new(),
            corrupted_after_reboot: false,
        }
    }

    fn emit_property(context: &mut RunContext<'_, ()>, time: u64, id: &str) {
        let payload = format!(r#"{{"assert":{{"id":"{id}","kind":"never","condition":true}}}}"#);
        let frame = seedbox_engine_protocol::property::Frame {
            session: 1,
            seq: 1,
            payload: payload.into_bytes(),
        };
        context
            .outbox
            .emit(Output {
                at: at(time),
                payload: Response::Property { frame },
            })
            .unwrap();
    }
}

impl Machine for ContractNode {
    type Context = ();
    type Error = String;
    type Snapshot = Self;

    fn take_coverage(&mut self) -> Result<Option<BlockCoverage>, String> {
        let blocks = match self.role {
            Role::Oracle => vec![],
            Role::Service(index) => vec![CoverageBlock {
                module_hash: 16 + index as u64,
                file_offset: self.boot * 10 + u64::from(self.saw_clock_fault),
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

    fn disk_telemetry(&mut self) -> Result<Option<DiskTelemetry>, String> {
        let Some(ref store) = self.store else {
            return Ok(None);
        };
        Ok(Some(DiskTelemetry {
            total_reads: 0,
            total_writes: self.writes,
            total_flushes: self.flushes,
            current_unflushed_sectors: store.unflushed_len() as u64,
            durable_digest: Some(store.durable_digest()),
            recent_epochs: self.epochs.clone(),
        }))
    }

    fn preview_crash_modes(
        &mut self,
        modes: &[CrashDiskMode],
    ) -> Result<Option<Vec<(CrashDiskMode, u64, String)>>, String> {
        let Some(ref store) = self.store else {
            return Ok(None);
        };
        let res = store
            .preview_crash_modes(modes, false)
            .map_err(|e| format!("{e:?}"))?;
        Ok(Some(res))
    }

    fn run(
        &mut self,
        context: &mut RunContext<'_, ()>,
        upto: Timestamp,
    ) -> Result<StopReason, Self::Error> {
        let now = context.clock.now();
        while let Some(input) = context.inbox.take() {
            match input.payload {
                Request::Crash => {
                    self.crashed = true;
                    if (140..=260).contains(&now) {
                        self.crashed_in_election = true;
                    }
                    self.last_non_clock_fault_ns = Some(now);
                    if self
                        .last_clock_fault_ns
                        .is_some_and(|t| now.abs_diff(t) <= 35)
                    {
                        self.hit_simultaneous_compound = true;
                    }
                    if let Some(rb) = self.rebooted_at_ns {
                        if now >= rb.saturating_add(160) && now <= rb.saturating_add(200) {
                            self.hit_recovery_race = true;
                        }
                    }
                    if let Some(ref mut store) = self.store {
                        let mode = self.crash_disk_mode.unwrap_or(CrashDiskMode::AllLost);
                        if let Ok((next, _, _)) =
                            store.crash_survivors_with_mode(None, Some(mode), self.boot)
                        {
                            *store = next;
                        }
                    }
                }
                Request::Reboot => {
                    self.crashed = false;
                    self.boot += 1;
                    self.rebooted_at_ns = Some(now);
                    self.emitted_ready = false;
                    if let Some(ref store) = self.store {
                        // Check write-order invariant: header at LBA 0 (magic 0xAA)
                        // must never be committed while payload at LBA 512 (magic 0x55) is absent!
                        let mut hdr = [0u8; 512];
                        let mut pay = [0u8; 512];
                        let _ = store.read(0, &mut hdr);
                        let _ = store.read(512, &mut pay);
                        if hdr[0] == 0xAA && pay[0] != 0x55 {
                            self.corrupted_after_reboot = true;
                        }
                    }
                }
                Request::StepRealtime { .. } => {
                    self.saw_clock_fault = true;
                    self.last_clock_fault_ns = Some(now);
                    if self
                        .last_non_clock_fault_ns
                        .is_some_and(|t| now.abs_diff(t) <= 35)
                    {
                        self.hit_simultaneous_compound = true;
                    }
                }
                Request::Application { .. } => {
                    self.saw_partition_or_pause = true;
                    self.last_non_clock_fault_ns = Some(now);
                    if self
                        .last_clock_fault_ns
                        .is_some_and(|t| now.abs_diff(t) <= 35)
                    {
                        self.hit_simultaneous_compound = true;
                    }
                    if let Some(rb) = self.rebooted_at_ns {
                        if now >= rb.saturating_add(160) && now <= rb.saturating_add(200) {
                            self.hit_recovery_race = true;
                        }
                    }
                }
                Request::InstallFault {
                    fault: seedbox_driver::pv::DeviceFault::CrashDisk { mode },
                    ..
                } => {
                    self.crash_disk_mode = Some(mode);
                }
                Request::InstallFault { .. } => {
                    self.saw_partition_or_pause = true;
                    self.last_non_clock_fault_ns = Some(now);
                    if self
                        .last_clock_fault_ns
                        .is_some_and(|t| now.abs_diff(t) <= 35)
                    {
                        self.hit_simultaneous_compound = true;
                    }
                    if let Some(rb) = self.rebooted_at_ns {
                        if now >= rb.saturating_add(160) && now <= rb.saturating_add(200) {
                            self.hit_recovery_race = true;
                        }
                    }
                }
                Request::HealFault { .. } => {
                    self.crash_disk_mode = None;
                }
                _ => {}
            }
        }
        if self.last_run_at_ns > 0 && now.saturating_sub(self.last_run_at_ns) >= 20 {
            // A Pause/Stop suspended this node across multiple slices.
            self.saw_partition_or_pause = true;
            self.last_non_clock_fault_ns = Some(self.last_run_at_ns);
            if self
                .last_clock_fault_ns
                .is_some_and(|t| self.last_run_at_ns.abs_diff(t) <= 35)
            {
                self.hit_simultaneous_compound = true;
            }
            if let Some(rb) = self.rebooted_at_ns {
                if self.last_run_at_ns >= rb.saturating_add(160)
                    && self.last_run_at_ns <= rb.saturating_add(200)
                {
                    self.hit_recovery_race = true;
                }
            }
        }
        self.last_run_at_ns = upto.as_nanos();
        if self.crashed {
            return Ok(StopReason::Exited {
                reached: at(now),
                reason: ExitReason::Crashed,
            });
        }

        if !self.emitted_ready && upto.as_nanos() >= 10 {
            self.emitted_ready = true;
            context
                .outbox
                .emit(Output {
                    at: at(10u64.max(now)),
                    payload: Response::Ready,
                })
                .unwrap();
        }

        match (self.scenario, self.role) {
            (Scenario::EscalatingCluster, Role::Service(1)) => {
                if !self.emitted_milestone && upto.as_nanos() >= 200 {
                    self.emitted_milestone = true;
                    context
                        .outbox
                        .emit(Output {
                            at: at(200u64.max(now)),
                            payload: Response::ApplicationOutput {
                                stream: Stream::Stdout,
                                bytes: format!("electing leader term=1 seq={now}\n").into_bytes(),
                            },
                        })
                        .unwrap();
                }
                if self.crashed_in_election && self.boot == 1 {
                    Self::emit_property(context, now, "split_brain");
                }
                if self.boot >= 2 {
                    Self::emit_property(context, now, "double_reboot_bug");
                }
                if self.saw_clock_fault && (self.saw_partition_or_pause || self.boot >= 1) {
                    Self::emit_property(context, now, "compound_clock_bug");
                }
            }
            (Scenario::WriteOrderCommitBeforeData, Role::Service(1)) => {
                // At t=120..180 on boot 0, write payload at LBA 512 (seq 1) then
                // commit header at LBA 0 (seq 2), leaving them dirty until flush at t=240.
                if self.boot == 0 && self.writes == 0 && upto.as_nanos() >= 120 {
                    if let Some(ref mut store) = self.store {
                        let _ = store.write(512, &[0x55u8; 512]);
                        let _ = store.write(0, &[0xAAu8; 512]);
                        self.writes = 2;
                    }
                }
                if self.boot == 0 && self.flushes == 0 && upto.as_nanos() >= 240 {
                    if let Some(ref mut store) = self.store {
                        let dirty = store.unflushed_len() as u64;
                        store.flush();
                        self.flushes = 1;
                        self.epochs.push(DiskEpochRecord {
                            flush_ordinal: 1,
                            writes_before_flush: 2,
                            dirty_sectors_before_flush: dirty,
                        });
                    }
                }
                if self.corrupted_after_reboot {
                    Self::emit_property(context, now, "write_order_commit_before_data");
                }
            }
            (Scenario::DeepCompoundAndRecovery, Role::Service(1)) => {
                if !self.emitted_milestone && upto.as_nanos() >= 200 {
                    self.emitted_milestone = true;
                    context
                        .outbox
                        .emit(Output {
                            at: at(200u64.max(now)),
                            payload: Response::ApplicationOutput {
                                stream: Stream::Stdout,
                                bytes: b"electing leader term=1\n".to_vec(),
                            },
                        })
                        .unwrap();
                }
                if let Some(rb) = self.rebooted_at_ns {
                    let rec_at = rb.saturating_add(180);
                    if !self.emitted_recovery_milestone && upto.as_nanos() >= rec_at {
                        self.emitted_recovery_milestone = true;
                        context
                            .outbox
                            .emit(Output {
                                at: at(rec_at.max(now)),
                                payload: Response::ApplicationOutput {
                                    stream: Stream::Stdout,
                                    bytes: b"recovering leader log term=2\n".to_vec(),
                                },
                            })
                            .unwrap();
                    }
                }
                if self.hit_recovery_race {
                    Self::emit_property(context, now, "recovery_race_bug");
                }
                if self.hit_simultaneous_compound {
                    Self::emit_property(context, now, "cross_family_compound_bug");
                }
            }
            (Scenario::MaskedSecondBug, Role::Service(1)) => {
                if !self.emitted_milestone && upto.as_nanos() >= 200 {
                    self.emitted_milestone = true;
                    context
                        .outbox
                        .emit(Output {
                            at: at(200u64.max(now)),
                            payload: Response::ApplicationOutput {
                                stream: Stream::Stdout,
                                bytes: b"electing leader term=1\n".to_vec(),
                            },
                        })
                        .unwrap();
                }
                if self.boot >= 1 {
                    Self::emit_property(context, now, "known_torn_write");
                }
                if self.boot >= 2 {
                    Self::emit_property(context, now, "depth2_after_known_bug");
                }
            }
            (Scenario::MaskedSecondBug, Role::Service(2)) => {
                if self.saw_partition_or_pause {
                    Self::emit_property(context, now, "masked_second_bug");
                }
            }
            (_, Role::Oracle) if upto.as_nanos() >= 1_500 => {
                context
                    .outbox
                    .emit(Output {
                        at: at(1_500u64.max(now)),
                        payload: Response::ApplicationOutcome { code: 0 },
                    })
                    .unwrap();
            }
            _ => {}
        }

        Ok(StopReason::BoundaryReached)
    }

    fn snapshot(&mut self) -> Result<Self::Snapshot, Self::Error> {
        Ok(self.clone())
    }
}

#[derive(Default)]
struct FactoryMetrics {
    open_world_calls: AtomicUsize,
    boot_calls: AtomicUsize,
    restore_calls: AtomicUsize,
}

struct ContractWorld {
    scenario: Scenario,
    seed: u64,
    services: Vec<String>,
    metrics: Option<Arc<FactoryMetrics>>,
}

impl ContractWorld {
    fn make_driver(&self) -> Driver<ContractNode> {
        let mut nodes = Vec::with_capacity(1 + self.services.len());
        nodes.push(ContractNode::new(Role::Oracle, self.scenario));
        for i in 1..=self.services.len() {
            nodes.push(ContractNode::new(Role::Service(i), self.scenario));
        }
        let mut it = nodes.into_iter();
        let slice = Duration::from_nanos(10);
        let mut driver = Driver::new_seeded(
            at(0),
            slice,
            self.seed,
            || Ok(()),
            definition("oracle"),
            self.services.iter().map(definition).collect(),
            vec![],
            seedbox_driver::test_support::floor(slice),
            move |_| Ok(it.next().unwrap()),
        )
        .unwrap();
        driver.set_engine(engine());
        driver
    }
}

impl Restore<ContractNode> for ContractWorld {
    fn restore(
        &mut self,
        checkpoint: &Checkpoint<ContractNode>,
    ) -> Result<Driver<ContractNode>, seedbox_driver::driver::Error<String>> {
        if let Some(ref m) = self.metrics {
            m.restore_calls.fetch_add(1, Ordering::Relaxed);
        }
        let mut driver = Driver::from_checkpoint(
            checkpoint,
            || Ok(()),
            |saved: &ContractNode| Ok(saved.clone()),
            |_| unreachable!("no spawns"),
        )?;
        driver.set_engine(engine());
        Ok(driver)
    }
}

impl BranchWorld for ContractWorld {
    type Machine = ContractNode;

    fn boot(&mut self) -> Result<Run<ContractNode>, String> {
        if let Some(ref m) = self.metrics {
            m.boot_calls.fetch_add(1, Ordering::Relaxed);
        }
        Run::new(self.make_driver(), Program::default()).map_err(|e| e.to_string())
    }

    fn service_names(&self) -> Vec<String> {
        self.services.clone()
    }

    fn restore(&mut self, branch: &Branch<ContractNode>) -> Result<Run<ContractNode>, String> {
        branch.restore(self).map_err(|e| e.to_string())
    }
}

struct ContractFactory {
    scenario: Scenario,
    services: Vec<String>,
    metrics: Option<Arc<FactoryMetrics>>,
}

impl ContractFactory {
    fn new(scenario: Scenario, services: Vec<String>) -> Self {
        Self {
            scenario,
            services,
            metrics: None,
        }
    }

    fn with_metrics(scenario: Scenario, services: Vec<String>) -> (Self, Arc<FactoryMetrics>) {
        let metrics = Arc::new(FactoryMetrics::default());
        (
            Self {
                scenario,
                services,
                metrics: Some(metrics.clone()),
            },
            metrics,
        )
    }
}

impl HuntWorldFactory for ContractFactory {
    type Machine = ContractNode;
    type WorldHandle = ContractWorld;

    fn open_world(&self, seed: u64) -> Result<ContractWorld, String> {
        if let Some(ref m) = self.metrics {
            m.open_world_calls.fetch_add(1, Ordering::Relaxed);
        }
        Ok(ContractWorld {
            scenario: self.scenario,
            seed,
            services: self.services.clone(),
            metrics: self.metrics.clone(),
        })
    }

    fn service_names(&self, handle: &ContractWorld) -> Vec<String> {
        handle.services.clone()
    }
}

/// Strip wall-clock timing fields so two deterministic runs can be compared for
/// exact logical identity.
fn canonicalize_report(report: &HuntReport) -> serde_json::Value {
    let mut val = serde_json::to_value(report).unwrap();
    fn strip_wall(v: &mut serde_json::Value) {
        match v {
            serde_json::Value::Object(map) => {
                map.retain(|k, _| {
                    !k.ends_with("_wall_ms")
                        && k != "wall_ms"
                        && k != "lanes"
                        && k != "reproducer_path"
                });
                for child in map.values_mut() {
                    strip_wall(child);
                }
            }
            serde_json::Value::Array(arr) => {
                for child in arr {
                    strip_wall(child);
                }
            }
            _ => {}
        }
    }
    strip_wall(&mut val);
    val
}

fn base_config(lanes: usize) -> HuntConfig {
    HuntConfig {
        effort: Some(EffortLevel::Low),
        waves: None,
        wave_size: None,
        time_budget: None,
        arms: vec![EmitterKind::CausalTree, EmitterKind::Plain],
        seeds: SeedPoolSpec::Explicit(vec![1]),
        lanes,
        horizon: Some(Duration::from_nanos(500)),
        probe_window: Some(Duration::from_nanos(400)),
        fault_duration_min: Duration::from_nanos(20),
        fault_duration_max: Duration::from_nanos(50),
        max_faults_per_step: None,
        faults: FaultMenuSpec::Explicit(vec![FaultKind::Crash, FaultKind::Pause]),
        keywords: Some(vec!["elect".into()]),
        stop_on_first_failure: false,
        auto_shrink: true,
        ignored_signatures: Default::default(),
        verify_cold: true,
        out_dir: None,
        skip_preflight: true,
        damaged_project: None,
        coverage: Default::default(),
        checkpoint_interval: Duration::from_nanos(100),
        judging: Judging {
            ready_timeout: Duration::from_nanos(50),
            ..Judging::default()
        },
    }
}

#[test]
fn exact_prefix_inclusion_between_low_and_medium_effort() {
    let factory = ContractFactory::new(Scenario::EscalatingCluster, vec!["m1".into(), "m2".into()]);
    let low_cfg = base_config(1);
    let mut med_cfg = base_config(1);
    med_cfg.effort = Some(EffortLevel::Medium);

    let low = run_hunt_in_world(
        &factory,
        &low_cfg,
        Duration::from_nanos(500),
        Duration::from_nanos(400),
        &low_cfg.judging,
        None,
        0.0,
        |_| false,
    )
    .unwrap();
    let med = run_hunt_in_world(
        &factory,
        &med_cfg,
        Duration::from_nanos(500),
        Duration::from_nanos(400),
        &med_cfg.judging,
        None,
        0.0,
        |_| false,
    )
    .unwrap();

    assert_eq!(low.waves_completed, 6);
    assert_eq!(med.waves_completed, 13);
    assert_eq!(low.total_probes, 24);
    assert_eq!(med.total_probes, 80);

    // The first 6 waves of Medium must be an EXACT prefix of Low!
    assert_eq!(
        serde_json::to_value(&low.waves).unwrap(),
        serde_json::to_value(&med.waves[..6]).unwrap(),
        "Medium waves 0..6 must be an exact deterministic prefix of Low"
    );

    // Every bucket discovered during waves 0..6 must appear identically in both.
    let low_sigs: Vec<&str> = low.buckets.iter().map(|b| b.signature.as_str()).collect();
    let med_prefix_sigs: Vec<&str> = med
        .buckets
        .iter()
        .filter(|b| b.discovered_wave < 6)
        .map(|b| b.signature.as_str())
        .collect();
    assert_eq!(low_sigs, med_prefix_sigs);
}

#[test]
fn exact_lane_invariance_between_1_and_4_lanes() {
    let factory = ContractFactory::new(Scenario::EscalatingCluster, vec!["m1".into(), "m2".into()]);
    let dir1 = tempfile::tempdir().unwrap();
    let dir4 = tempfile::tempdir().unwrap();

    let mut cfg1 = base_config(1);
    cfg1.waves = Some(8);
    cfg1.effort = None;
    cfg1.out_dir = Some(dir1.path().to_path_buf());

    let mut cfg4 = cfg1.clone();
    cfg4.lanes = 4;
    cfg4.out_dir = Some(dir4.path().to_path_buf());

    let rep1 = run_hunt_in_world(
        &factory,
        &cfg1,
        Duration::from_nanos(500),
        Duration::from_nanos(400),
        &cfg1.judging,
        None,
        0.0,
        |_| false,
    )
    .unwrap();
    let rep4 = run_hunt_in_world(
        &factory,
        &cfg4,
        Duration::from_nanos(500),
        Duration::from_nanos(400),
        &cfg4.judging,
        None,
        0.0,
        |_| false,
    )
    .unwrap();

    assert!(
        !rep1.buckets.is_empty(),
        "expected at least one discovered bucket"
    );
    assert_eq!(
        canonicalize_report(&rep1),
        canonicalize_report(&rep4),
        "lanes=1 and lanes=4 must produce identical logical HuntReports"
    );

    // Verify every saved bucket-NN.json file is byte-for-byte identical AND cold-replays.
    for bucket in &rep1.buckets {
        let name = format!("bucket-{:02}.json", bucket.bucket_id);
        let b1 = fs::read_to_string(dir1.path().join(&name)).unwrap();
        let b4 = fs::read_to_string(dir4.path().join(&name)).unwrap();
        assert_eq!(b1, b4, "{name} differed between lanes=1 and lanes=4");

        let decoded = Reproducer::from_json(&b1, &name).unwrap();
        let mut world = factory.open_world(decoded.seed).unwrap();
        let cold = replay_in_world(
            &mut world,
            &decoded,
            &factory.services,
            None,
            Show::default(),
        )
        .unwrap();
        assert!(
            cold.reproduced && cold.matched_kind,
            "{name} failed cold-boot replay: {cold:?}"
        );
    }
}

#[test]
fn time_budget_wave_boundary_stop_replays_bit_for_bit_with_explicit_waves() {
    let factory = ContractFactory::new(Scenario::EscalatingCluster, vec!["m1".into(), "m2".into()]);
    let dir_budget = tempfile::tempdir().unwrap();
    let dir_replay = tempfile::tempdir().unwrap();

    let mut cfg_budget = base_config(2);
    cfg_budget.effort = Some(EffortLevel::High);
    cfg_budget.out_dir = Some(dir_budget.path().to_path_buf());

    let rep_budget = run_hunt_in_world(
        &factory,
        &cfg_budget,
        Duration::from_nanos(500),
        Duration::from_nanos(400),
        &cfg_budget.judging,
        None,
        0.0,
        |waves_done| waves_done >= 4,
    )
    .unwrap();
    assert_eq!(
        rep_budget.stopped_reason,
        CampaignStopReason::TimeBudgetReached
    );
    assert_eq!(rep_budget.waves_completed, 4);

    let mut cfg_replay = base_config(1);
    cfg_replay.effort = None;
    cfg_replay.waves = Some(rep_budget.waves_completed);
    cfg_replay.out_dir = Some(dir_replay.path().to_path_buf());

    let rep_replay = run_hunt_in_world(
        &factory,
        &cfg_replay,
        Duration::from_nanos(500),
        Duration::from_nanos(400),
        &cfg_replay.judging,
        None,
        0.0,
        |_| false,
    )
    .unwrap();
    assert_eq!(
        rep_replay.stopped_reason,
        CampaignStopReason::WavesCompleted
    );
    assert_eq!(rep_replay.waves_completed, 4);
    assert_eq!(rep_budget.total_probes, rep_replay.total_probes);
    assert_eq!(
        serde_json::to_value(&rep_budget.waves).unwrap(),
        serde_json::to_value(&rep_replay.waves).unwrap()
    );
    assert_eq!(
        canonicalize_report(&rep_budget)["buckets"],
        canonicalize_report(&rep_replay)["buckets"]
    );
    for bucket in &rep_budget.buckets {
        let name = format!("bucket-{:02}.json", bucket.bucket_id);
        let a = fs::read_to_string(dir_budget.path().join(&name)).unwrap();
        let b = fs::read_to_string(dir_replay.path().join(&name)).unwrap();
        assert_eq!(
            a, b,
            "{name} differed between time-budget stop and --waves replay"
        );
    }
}

#[test]
fn write_order_preview_distinguishes_commit_before_data_and_deduplicates_identical_modes() {
    // Directly exercise Store write-order tracking + preview_crash_modes on the
    // exact WriteOrderCommitBeforeData pattern (payload LBA 512 seq 1, header LBA 0 seq 2).
    let mut store = Store::zeroed(1024).unwrap();
    store.write(512, &[0x55u8; 512]).unwrap();
    store.write(0, &[0xAAu8; 512]).unwrap();

    let modes = seedbox_search::crash_sweep::default_crash_modes();
    let preview = store.preview_crash_modes(&modes, false).unwrap();
    assert_eq!(preview.len(), modes.len());

    // Group by resulting digest to confirm host-side zero-boot dedup collapses redundant modes.
    let mut by_digest: BTreeMap<String, Vec<CrashDiskMode>> = BTreeMap::new();
    for (mode, _lost, digest) in &preview {
        by_digest.entry(digest.clone()).or_default().push(*mode);
    }
    assert!(
        by_digest.len() < modes.len(),
        "expected host-side digest dedup to collapse redundant modes: {} unique out of {}",
        by_digest.len(),
        modes.len()
    );

    // Verify KeepLastWriteRequest preserves LBA 0 (header, write_seq 2) while dropping
    // LBA 512 (payload, write_seq 1), whereas WriteOrderPrefixPermille(500) preserves
    // LBA 512 (write_seq 1) and drops LBA 0 (write_seq 2)!
    let (last_only, _, _) = store
        .crash_survivors_with_mode(None, Some(CrashDiskMode::KeepLastWriteRequest), 0)
        .unwrap();
    let mut hdr = [0u8; 512];
    let mut pay = [0u8; 512];
    last_only.read(0, &mut hdr).unwrap();
    last_only.read(512, &mut pay).unwrap();
    assert_eq!(
        hdr[0], 0xAA,
        "KeepLastWriteRequest must keep commit header (seq 2)"
    );
    assert_eq!(
        pay[0], 0x00,
        "KeepLastWriteRequest must drop earlier payload (seq 1)"
    );

    let (wo_prefix, _, _) = store
        .crash_survivors_with_mode(
            None,
            Some(CrashDiskMode::WriteOrderPrefixPermille { permille: 500 }),
            0,
        )
        .unwrap();
    wo_prefix.read(0, &mut hdr).unwrap();
    wo_prefix.read(512, &mut pay).unwrap();
    assert_eq!(
        hdr[0], 0x00,
        "WriteOrderPrefix(500) must drop later commit header (seq 2)"
    );
    assert_eq!(
        pay[0], 0x55,
        "WriteOrderPrefix(500) must keep earlier payload (seq 1)"
    );
}

#[test]
fn escalating_effort_unlocks_compound_and_deeper_bugs_beyond_low() {
    let factory = ContractFactory::new(Scenario::EscalatingCluster, vec!["m1".into(), "m2".into()]);
    let mut low_cfg = base_config(1);
    low_cfg.faults = FaultMenuSpec::Auto;
    low_cfg.effort = Some(EffortLevel::Low);

    let mut high_cfg = low_cfg.clone();
    high_cfg.effort = None;
    high_cfg.waves = Some(20); // Crosses into Stage III (arity 2 + ClockSkew unlocked)

    let low = run_hunt_in_world(
        &factory,
        &low_cfg,
        Duration::from_nanos(500),
        Duration::from_nanos(400),
        &low_cfg.judging,
        None,
        0.0,
        |_| false,
    )
    .unwrap();
    let high = run_hunt_in_world(
        &factory,
        &high_cfg,
        Duration::from_nanos(500),
        Duration::from_nanos(400),
        &high_cfg.judging,
        None,
        0.0,
        |_| false,
    )
    .unwrap();

    assert!(
        high.total_probes > low.total_probes,
        "higher effort must execute more probes"
    );
    assert!(
        high.buckets.len() >= low.buckets.len(),
        "higher effort must never lose buckets found at lower effort (high={} low={})",
        high.buckets.len(),
        low.buckets.len()
    );
    let high_sigs: Vec<&str> = high.buckets.iter().map(|b| b.signature.as_str()).collect();
    assert!(
        high_sigs
            .iter()
            .any(|s| s.contains("double_reboot_bug") || s.contains("compound_clock_bug")),
        "escalating past Stage I must uncover deeper/compound bugs: {high_sigs:?}"
    );
}

#[test]
fn persistent_lanes_bound_world_opens_and_preserve_lane_invariance() {
    let (factory1, metrics1) =
        ContractFactory::with_metrics(Scenario::EscalatingCluster, vec!["m1".into(), "m2".into()]);
    let (factory4, metrics4) =
        ContractFactory::with_metrics(Scenario::EscalatingCluster, vec!["m1".into(), "m2".into()]);

    let mut cfg1 = base_config(1);
    cfg1.effort = Some(EffortLevel::Medium);
    cfg1.seeds = SeedPoolSpec::Auto { base_seed: 1 };
    cfg1.faults = FaultMenuSpec::Auto;

    let mut cfg4 = cfg1.clone();
    cfg4.lanes = 4;

    let rep1 = run_hunt_in_world(
        &factory1,
        &cfg1,
        Duration::from_nanos(500),
        Duration::from_nanos(400),
        &cfg1.judging,
        None,
        0.0,
        |_| false,
    )
    .unwrap();
    let rep4 = run_hunt_in_world(
        &factory4,
        &cfg4,
        Duration::from_nanos(500),
        Duration::from_nanos(400),
        &cfg4.judging,
        None,
        0.0,
        |_| false,
    )
    .unwrap();

    // Persistent lanes reuse worlds across all 13 waves instead of re-booting per wave.
    let opens1 = metrics1.open_world_calls.load(Ordering::Relaxed);
    let boots1 = metrics1.boot_calls.load(Ordering::Relaxed);
    let opens4 = metrics4.open_world_calls.load(Ordering::Relaxed);
    assert!(
        opens1 <= 2,
        "lanes=1 Medium (2 seeds) should open at most 2 worlds, got {opens1}"
    );
    assert!(
        boots1 <= 2 + rep1.buckets.len(),
        "lanes=1 Medium should boot only once per seed + once per cold-verify bucket, got {boots1}"
    );
    assert!(
        opens4 <= 8,
        "lanes=4 Medium (2 seeds) should open at most 8 worlds across all 13 waves, got {opens4}"
    );
    assert!(
        rep1.emitters
            .values()
            .map(|e| e.cells_contributed)
            .sum::<usize>()
            > 0,
        "EmitterSummary::cells_contributed must track admitted cells"
    );
    assert_eq!(
        canonicalize_report(&rep1),
        canonicalize_report(&rep4),
        "persistent cross-wave lane caches must preserve exact lanes=1 vs lanes=4 invariance"
    );
}

#[test]
#[ignore]
fn benchmark_perf_and_search_quality() {
    // 1. Execution-side perf: Medium (13 waves, Auto seeds = 2 seeds) at lanes=1 and lanes=4.
    for lanes in [1usize, 4usize] {
        let (factory, metrics) = ContractFactory::with_metrics(
            Scenario::EscalatingCluster,
            vec!["m1".into(), "m2".into()],
        );
        let mut cfg = base_config(lanes);
        cfg.effort = Some(EffortLevel::Medium);
        cfg.seeds = SeedPoolSpec::Auto { base_seed: 1 };
        cfg.faults = FaultMenuSpec::Auto;
        let t0 = Instant::now();
        let rep = run_hunt_in_world(
            &factory,
            &cfg,
            Duration::from_nanos(500),
            Duration::from_nanos(400),
            &cfg.judging,
            None,
            0.0,
            |_| false,
        )
        .unwrap();
        let dt_ms = t0.elapsed().as_secs_f64() * 1e3;
        eprintln!(
            "PERF medium lanes={lanes}: open_world={} boot={} restore={} waves={} probes={} cells={} buckets={} wall_ms={:.2}",
            metrics.open_world_calls.load(Ordering::Relaxed),
            metrics.boot_calls.load(Ordering::Relaxed),
            metrics.restore_calls.load(Ordering::Relaxed),
            rep.waves_completed,
            rep.total_probes,
            rep.residual_cells_discovered,
            rep.buckets.len(),
            dt_ms,
        );
    }

    // 2. High effort (25 waves, lanes=4).
    {
        let (factory, metrics) = ContractFactory::with_metrics(
            Scenario::EscalatingCluster,
            vec!["m1".into(), "m2".into()],
        );
        let mut cfg = base_config(4);
        cfg.effort = Some(EffortLevel::High);
        cfg.seeds = SeedPoolSpec::Auto { base_seed: 1 };
        cfg.faults = FaultMenuSpec::Auto;
        let t0 = Instant::now();
        let rep = run_hunt_in_world(
            &factory,
            &cfg,
            Duration::from_nanos(500),
            Duration::from_nanos(400),
            &cfg.judging,
            None,
            0.0,
            |_| false,
        )
        .unwrap();
        let dt_ms = t0.elapsed().as_secs_f64() * 1e3;
        eprintln!(
            "PERF high   lanes=4: open_world={} boot={} restore={} waves={} probes={} cells={} buckets={} wall_ms={:.2}",
            metrics.open_world_calls.load(Ordering::Relaxed),
            metrics.boot_calls.load(Ordering::Relaxed),
            metrics.restore_calls.load(Ordering::Relaxed),
            rep.waves_completed,
            rep.total_probes,
            rep.residual_cells_discovered,
            rep.buckets.len(),
            dt_ms,
        );
    }

    // 3. TimingGpPool microbenchmark: 1000 GP-TS draws at n=32 with 4 in-flight points.
    {
        let mut gp = seedbox_search::timing_gp::TimingGpPool::default();
        let mut rng = seedbox_search::Rng::new(42);
        for i in 0..32 {
            let z = seedbox_search::timing_gp::r2_quasirandom(i);
            gp.observe(FaultKind::Crash, z, if i % 5 == 0 { 0.9 } else { 0.2 });
        }
        let in_flight = [[0.1, 0.2], [0.5, 0.5], [0.8, 0.3], [0.2, 0.9]];
        let t0 = Instant::now();
        let mut checksum = 0.0f64;
        for _ in 0..1_000 {
            let z = gp.suggest(FaultKind::Crash, true, &in_flight, &[], &mut rng);
            checksum += z[0] + z[1];
        }
        let dt_ms = t0.elapsed().as_secs_f64() * 1e3;
        eprintln!(
            "PERF gp_ts 1000x(n=32): wall_ms={:.2} ({:.2} us/draw) checksum={:.4}",
            dt_ms,
            dt_ms * 1000.0 / 1000.0,
            checksum,
        );
    }

    // 4. Search quality: 10-seed sweep on EscalatingCluster (waves=20, FaultMenuSpec::Auto).
    {
        let factory =
            ContractFactory::new(Scenario::EscalatingCluster, vec!["m1".into(), "m2".into()]);
        let mut sum_buckets = 0usize;
        let mut hits_split = 0usize;
        let mut hits_double = 0usize;
        let mut hits_compound = 0usize;
        let mut sum_first_probe = 0usize;
        let mut first_probe_n = 0usize;
        let mut sum_cells = 0usize;
        let mut sum_emitter_cells = 0usize;
        for seed in 1u64..=10 {
            let mut cfg = base_config(1);
            cfg.effort = None;
            cfg.waves = Some(20);
            cfg.seeds = SeedPoolSpec::Explicit(vec![seed]);
            cfg.faults = FaultMenuSpec::Auto;
            cfg.auto_shrink = false;
            cfg.verify_cold = false;
            let rep = run_hunt_in_world(
                &factory,
                &cfg,
                Duration::from_nanos(500),
                Duration::from_nanos(400),
                &cfg.judging,
                None,
                0.0,
                |_| false,
            )
            .unwrap();
            sum_buckets += rep.buckets.len();
            sum_cells += rep.residual_cells_discovered;
            sum_emitter_cells += rep
                .emitters
                .values()
                .map(|e| e.cells_contributed)
                .sum::<usize>();
            if rep
                .buckets
                .iter()
                .any(|b| b.signature.contains("split_brain"))
            {
                hits_split += 1;
            }
            if rep
                .buckets
                .iter()
                .any(|b| b.signature.contains("double_reboot_bug"))
            {
                hits_double += 1;
            }
            if rep
                .buckets
                .iter()
                .any(|b| b.signature.contains("compound_clock_bug"))
            {
                hits_compound += 1;
            }
            if let Some(p) = rep
                .emitters
                .values()
                .filter_map(|e| e.first_hit_probe)
                .min()
            {
                sum_first_probe += p;
                first_probe_n += 1;
            }
        }
        eprintln!(
            "SEARCH escalating (10 seeds, 20w): mean_buckets={:.2} split={}/10 double={}/10 compound={}/10 mean_first_probe={:.1} mean_cells={:.1} emitter_cells_reported={}",
            sum_buckets as f64 / 10.0,
            hits_split,
            hits_double,
            hits_compound,
            if first_probe_n > 0 {
                sum_first_probe as f64 / first_probe_n as f64
            } else {
                0.0
            },
            sum_cells as f64 / 10.0,
            sum_emitter_cells,
        );
    }

    // 5. Search quality: 10-seed sweep on DeepCompoundAndRecovery (3 nodes, waves=20, Auto menu).
    {
        let factory = ContractFactory::new(
            Scenario::DeepCompoundAndRecovery,
            vec!["m1".into(), "m2".into(), "m3".into()],
        );
        let mut hits_rec = 0usize;
        let mut hits_comp = 0usize;
        let mut sum_buckets = 0usize;
        for seed in 1u64..=10 {
            let mut cfg = base_config(1);
            cfg.effort = None;
            cfg.waves = Some(20);
            cfg.seeds = SeedPoolSpec::Explicit(vec![seed]);
            cfg.faults = FaultMenuSpec::Auto;
            cfg.keywords = Some(vec!["elect".into(), "recover".into()]);
            cfg.auto_shrink = false;
            cfg.verify_cold = false;
            let rep = run_hunt_in_world(
                &factory,
                &cfg,
                Duration::from_nanos(500),
                Duration::from_nanos(400),
                &cfg.judging,
                None,
                0.0,
                |_| false,
            )
            .unwrap();
            sum_buckets += rep.buckets.len();
            if rep
                .buckets
                .iter()
                .any(|b| b.signature.contains("recovery_race_bug"))
            {
                hits_rec += 1;
            }
            if rep
                .buckets
                .iter()
                .any(|b| b.signature.contains("cross_family_compound_bug"))
            {
                hits_comp += 1;
            }
        }
        eprintln!(
            "SEARCH deep_compound_recovery (10 seeds, 20w): mean_buckets={:.2} recovery_race={}/10 cross_family_compound={}/10",
            sum_buckets as f64 / 10.0,
            hits_rec,
            hits_comp,
        );
    }
}

struct DetachingFactory {
    inner: ContractFactory,
    detach_calls: Arc<AtomicUsize>,
}

impl HuntWorldFactory for DetachingFactory {
    type Machine = ContractNode;
    type WorldHandle = ContractWorld;

    fn open_world(&self, seed: u64) -> Result<ContractWorld, String> {
        self.inner.open_world(seed)
    }

    fn service_names(&self, handle: &ContractWorld) -> Vec<String> {
        self.inner.service_names(handle)
    }

    fn max_cached_worlds_per_lane(&self) -> usize {
        1
    }

    fn detach_min_prime_wall_ms(&self) -> f64 {
        0.0
    }

    fn detach_branch(
        &self,
        branch: &Branch<<Self::Machine as Machine>::Snapshot>,
    ) -> Result<Option<Branch<<Self::Machine as Machine>::Snapshot>>, String> {
        self.detach_calls.fetch_add(1, Ordering::Relaxed);
        branch
            .try_map_snapshots_parallel(|snap| Ok::<_, String>(snap.clone()))
            .map(Some)
    }
}

#[test]
fn detached_cross_lane_checkpoints_preserve_exact_lane_invariance() {
    let detach_calls = Arc::new(AtomicUsize::new(0));
    let factory = DetachingFactory {
        inner: ContractFactory::new(
            Scenario::DeepCompoundAndRecovery,
            vec!["m1".into(), "m2".into(), "m3".into()],
        ),
        detach_calls: detach_calls.clone(),
    };

    let mut cfg1 = base_config(1);
    cfg1.effort = Some(EffortLevel::Medium);
    cfg1.seeds = SeedPoolSpec::Explicit(vec![1, 2]);
    let r1 = run_hunt_in_world(
        &factory,
        &cfg1,
        Duration::from_nanos(500),
        Duration::from_nanos(400),
        &cfg1.judging,
        None,
        0.0,
        |_| false,
    )
    .expect("1-lane hunt");
    assert_eq!(
        detach_calls.load(Ordering::Relaxed),
        0,
        "single-lane campaign should not pay detach overhead"
    );

    let mut cfg4 = base_config(4);
    cfg4.effort = Some(EffortLevel::Medium);
    cfg4.seeds = SeedPoolSpec::Explicit(vec![1, 2]);
    let r4 = run_hunt_in_world(
        &factory,
        &cfg4,
        Duration::from_nanos(500),
        Duration::from_nanos(400),
        &cfg4.judging,
        None,
        0.0,
        |_| false,
    )
    .expect("4-lane hunt with detached checkpoints");

    assert!(
        detach_calls.load(Ordering::Relaxed) >= 2,
        "4-lane campaign must exercise detached cross-lane checkpoints across active seeds"
    );
    assert_eq!(
        canonicalize_report(&r1),
        canonicalize_report(&r4),
        "detached cross-lane checkpoints must preserve bit-for-bit lane invariance"
    );
}

#[test]
fn multi_failure_detection_shrink_and_replay_unmask_second_bug() {
    use seedbox_branch::Input;
    use seedbox_driver::driver::{Action, InputKey, Target};

    let factory = ContractFactory::new(Scenario::MaskedSecondBug, vec!["m1".into(), "m2".into()]);
    let mut world = factory.open_world(1).unwrap();
    let mut run = world.boot().unwrap();
    let judging = Judging {
        ready_timeout: Duration::from_nanos(50),
        ..Judging::default()
    };
    let _ = seedbox_search::wait_ready(&mut run, Duration::from_nanos(50)).unwrap();
    let anchor = run.save().unwrap();

    // Inject BOTH Crash(m1)+Reboot(m1) (Bug A: known_torn_write) AND
    // Pause(m2)+Resume(m2) (Bug B: masked_second_bug) on the same run.
    let program = vec![
        Input::action(
            at(60),
            InputKey::new("f1-start").unwrap(),
            Action::Crash(Target::Name("m1".into())),
        ),
        Input::action(
            at(90),
            InputKey::new("f1-end").unwrap(),
            Action::Reboot(Target::Name("m1".into())),
        ),
        Input::action(
            at(140),
            InputKey::new("f2-start").unwrap(),
            Action::Pause(Target::Name("m2".into())),
        ),
        Input::action(
            at(180),
            InputKey::new("f2-end").unwrap(),
            Action::Resume(Target::Name("m2".into())),
        ),
    ];
    run.replace_pending(program).unwrap();
    let horizon = at(300);
    let _ = run.advance(horizon).unwrap();

    let (all_failures, _) = judging
        .detect_all_at(&mut run, Observation::at(horizon))
        .unwrap();
    let props: Vec<&str> = all_failures
        .iter()
        .filter_map(|f| match &f.kind {
            FailureKind::PropertyViolated { property } => Some(property.as_str()),
            _ => None,
        })
        .collect();
    assert!(
        props.contains(&"known_torn_write") && props.contains(&"masked_second_bug"),
        "expected both bugs to be detected without masking, got: {props:?}"
    );

    let bug_b = all_failures
        .iter()
        .find(|f| {
            f.kind
                == FailureKind::PropertyViolated {
                    property: "masked_second_bug".into(),
                }
        })
        .cloned()
        .unwrap();

    // Cold-boot replay of Bug B (even with Bug A still firing earlier in the
    // unshrunk program) must still reproduce and match Bug B.
    let unshrunk_repro = Reproducer::from_failure(1, false, &judging, &factory.services, &bug_b)
        .unwrap()
        .round_trip()
        .unwrap();
    let mut cold_world = factory.open_world(1).unwrap();
    let cold = replay_in_world(
        &mut cold_world,
        &unshrunk_repro,
        &factory.services,
        None,
        Show::default(),
    )
    .unwrap();
    assert!(
        cold.reproduced && cold.matched_kind,
        "cold replay must match Bug B even when Bug A also fires: {cold:?}"
    );

    // Shrinking Bug B must drop Crash(m1)+Reboot(m1) (Bug A) and retain ONLY
    // Pause(m2)+Resume(m2).
    let shrunk = shrink(
        &anchor,
        &bug_b,
        &mut world,
        &ShrinkConfig {
            observation: Observation::at(horizon),
            judging: judging.clone(),
            ..ShrinkConfig::default()
        },
    )
    .unwrap();
    assert_eq!(
        shrunk.minimized_inputs,
        2,
        "shrink should strip Bug A's crash+reboot and isolate Bug B's 2-input pause+resume: {:?}",
        shrunk.retained_keys()
    );
    let keys = shrunk.retained_keys();
    assert!(keys.contains("f2-start") && keys.contains("f2-end"));
    assert!(!keys.contains("f1-start") && !keys.contains("f1-end"));
}

#[test]
fn hunt_ignores_known_buckets_and_discovers_masked_and_depth2_bugs() {
    let factory = ContractFactory::new(Scenario::MaskedSecondBug, vec!["m1".into(), "m2".into()]);
    let out1 = tempfile::tempdir().unwrap();
    let mut cfg1 = base_config(1);
    cfg1.waves = Some(4);
    cfg1.effort = None;
    cfg1.arms = vec![EmitterKind::CausalTree];
    cfg1.faults = FaultMenuSpec::Explicit(vec![FaultKind::Crash]);
    cfg1.stop_on_first_failure = true;
    cfg1.out_dir = Some(out1.path().to_path_buf());

    let rep1 = run_hunt_in_world(
        &factory,
        &cfg1,
        Duration::from_nanos(500),
        Duration::from_nanos(400),
        &cfg1.judging,
        None,
        0.0,
        |_| false,
    )
    .unwrap();
    assert_eq!(rep1.stopped_reason, CampaignStopReason::FirstHitStopped);
    let known_bucket = rep1
        .buckets
        .iter()
        .find(|b| b.signature.contains("known_torn_write"))
        .expect("run 1 should find known_torn_write");
    let report_path = out1.path().join("report.json");
    fs::write(&report_path, serde_json::to_string_pretty(&rep1).unwrap()).unwrap();

    // Load known signatures from prior report.json and run again with Crash +
    // Pause and `stop_on_first_failure: true`. The campaign must skip
    // `known_torn_write` and keep searching until it discovers a NEW bug
    // (`masked_second_bug` or `depth2_after_known_bug`).
    let ignored = load_known_bucket_signatures(&report_path).unwrap();
    assert!(ignored.contains(&known_bucket.signature));

    let mut cfg2 = base_config(2);
    cfg2.waves = Some(8);
    cfg2.effort = None;
    cfg2.arms = vec![EmitterKind::CausalTree];
    cfg2.faults = FaultMenuSpec::Explicit(vec![FaultKind::Crash, FaultKind::Pause]);
    cfg2.stop_on_first_failure = true;
    cfg2.ignored_signatures = ignored.clone();

    let rep2 = run_hunt_in_world(
        &factory,
        &cfg2,
        Duration::from_nanos(500),
        Duration::from_nanos(400),
        &cfg2.judging,
        None,
        0.0,
        |_| false,
    )
    .unwrap();
    assert!(
        rep2.buckets.iter().all(|b| !ignored.contains(&b.signature)),
        "ignored signatures must never appear in new campaign buckets: {:?}",
        rep2.buckets
    );
    assert!(
        rep2.buckets.iter().any(|b| {
            b.signature.contains("masked_second_bug")
                || b.signature.contains("depth2_after_known_bug")
        }),
        "campaign must bypass known_torn_write and find a new bug, got: {:?}",
        rep2.buckets
    );

    // Specifically verify non-fatal ignored promotion reaches depth-2
    // `depth2_after_known_bug` even when ONLY `FaultKind::Crash` is enabled!
    let mut cfg3 = base_config(1);
    cfg3.waves = Some(8);
    cfg3.effort = None;
    cfg3.arms = vec![EmitterKind::CausalTree];
    cfg3.faults = FaultMenuSpec::Explicit(vec![FaultKind::Crash]);
    cfg3.stop_on_first_failure = true;
    cfg3.ignored_signatures = ignored;

    let rep3 = run_hunt_in_world(
        &factory,
        &cfg3,
        Duration::from_nanos(500),
        Duration::from_nanos(400),
        &cfg3.judging,
        None,
        0.0,
        |_| false,
    )
    .unwrap();
    assert!(
        rep3.buckets
            .iter()
            .any(|b| b.signature.contains("depth2_after_known_bug")),
        "non-fatal ignored promotion must reach depth-2 bug past known_torn_write, got: {:?}",
        rep3.buckets
    );
    // Double-check triage helper stayed consistent.
    let _ = triage_failure;
}
