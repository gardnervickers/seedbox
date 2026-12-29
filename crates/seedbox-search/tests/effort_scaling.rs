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
    hunt::{run_hunt_in_world, CampaignStopReason, HuntConfig, HuntReport, HuntWorldFactory},
    repro::{Judging, Reproducer},
    runner::Show,
    test_support::{replay_in_world, BranchWorld},
    wave::EmitterKind,
};
use std::{collections::BTreeMap, fs, time::Duration};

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
                }
                Request::Application { .. } => {
                    self.saw_partition_or_pause = true;
                }
                Request::InstallFault {
                    fault: seedbox_driver::pv::DeviceFault::CrashDisk { mode },
                    ..
                } => {
                    self.crash_disk_mode = Some(mode);
                }
                Request::HealFault { .. } => {
                    self.crash_disk_mode = None;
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

struct ContractWorld {
    scenario: Scenario,
    seed: u64,
    services: Vec<String>,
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
}

impl HuntWorldFactory for ContractFactory {
    type Machine = ContractNode;
    type WorldHandle = ContractWorld;

    fn open_world(&self, seed: u64) -> Result<ContractWorld, String> {
        Ok(ContractWorld {
            scenario: self.scenario,
            seed,
            services: self.services.clone(),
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
    let factory = ContractFactory {
        scenario: Scenario::EscalatingCluster,
        services: vec!["m1".into(), "m2".into()],
    };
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
    let factory = ContractFactory {
        scenario: Scenario::EscalatingCluster,
        services: vec!["m1".into(), "m2".into()],
    };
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
    let factory = ContractFactory {
        scenario: Scenario::EscalatingCluster,
        services: vec!["m1".into(), "m2".into()],
    };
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
    let factory = ContractFactory {
        scenario: Scenario::EscalatingCluster,
        services: vec!["m1".into(), "m2".into()],
    };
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
