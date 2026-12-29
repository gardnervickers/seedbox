//! Every generated fault, admitted by a real Driver over scripted machines:
//! each start takes effect, each recovery undoes it, and nothing outlives it.
use seedbox_branch::{Entry, Program, Run, What};
use seedbox_driver::{
    driver::{Action, Connection, Driver, EventKind, MachineId, MachineState, SettlementStatus},
    pv::{CommandResult, Output, Request, Response},
    test_support::{definition, floor},
};
use seedbox_machine::{
    definition::{MacAddress, NetworkInterface},
    machine::{ExitReason, Machine, RunContext, StopReason, Timestamp},
};
use seedbox_search::{
    add_duration,
    faults::{build_fault, build_fault_with_connections, FaultKind, FaultKind::*},
    Rng,
};
use std::time::Duration;

/// Every kind but `DropConn`, which needs a live connection.
#[rustfmt::skip]
const KINDS: [FaultKind; 26] = [
    Crash, CrashRecovery, CrashPrefix, CrashSuffix, CrashDropWindow, CrashTear4k, Pause, Partition, QuorumSplit, BridgePartition, ClientMinority,
    AsymPartition, NetShape, PeerDelay, TcpReset, Stop, Throttle, Drift, ClockSkew,
    FreezeProcess, DiskLatency, DiskEio, DiskCorrupt, DiskFlushEio, Preempt, PctPreempt,
];
/// Enough seeds that every parameter a kind draws from comes up.
const SEEDS: u64 = 20;
const START: Timestamp = Timestamp::from_nanos(1_000_000_000);
/// A short fault and one longer than any kind's own steps.
const LENGTHS: [Duration; 2] = [Duration::from_millis(10), Duration::from_millis(500)];

/// A machine that is ready once it boots, acknowledges its commands at once
/// and can crash.
#[derive(Clone, Default)]
struct Guest {
    ready: bool,
    crashed: bool,
}
impl Machine for Guest {
    type Context = ();
    type Error = std::io::Error;
    type Snapshot = Self;
    fn run(
        &mut self,
        context: &mut RunContext<'_, ()>,
        _: Timestamp,
    ) -> Result<StopReason, Self::Error> {
        let now = Timestamp::from_nanos(context.clock.now());
        let mut responses = Vec::new();
        while let Some(input) = context.inbox.take() {
            match input.payload {
                Request::Application { id, .. } | Request::StepRealtime { id, .. } => {
                    let result = CommandResult::Completed;
                    responses.push(Response::CommandAcknowledged { id, result });
                }
                Request::Crash => self.crashed = true,
                Request::Reboot => *self = Self::default(),
                _ => {}
            }
        }
        if self.crashed {
            return Ok(StopReason::Exited {
                reached: now,
                reason: ExitReason::Crashed,
            });
        }
        if !std::mem::replace(&mut self.ready, true) {
            responses.insert(0, Response::Ready);
        }
        for payload in responses {
            context.outbox.emit(Output { at: now, payload }).unwrap();
        }
        Ok(StopReason::Blocked {
            reached: now,
            deadline: None,
        })
    }
    fn snapshot(&mut self) -> Result<Self, Self::Error> {
        Ok(self.clone())
    }
}

/// An oracle and three services on one network, and the services' identities.
fn world(program: Program) -> (Run<Guest>, Vec<MachineId>) {
    world_with_latency(program, Duration::from_millis(1))
}

fn world_with_latency(program: Program, latency: Duration) -> (Run<Guest>, Vec<MachineId>) {
    let machine = |index: u8| {
        let mut machine = definition(format!("m{index}"));
        let mac = MacAddress::new([2, 0, 0, 0, 0, index + 1]).unwrap();
        let address = [10, 0, 0, index + 1].into();
        machine.network = Some(NetworkInterface::new(mac, address, 24).unwrap());
        machine
    };
    let driver = Driver::new_seeded(
        Timestamp::from_nanos(0),
        latency,
        7,
        || Ok(()),
        machine(0),
        (1..=3).map(machine).collect(),
        vec![],
        floor(latency),
        |_| Ok(Guest::default()),
    )
    .unwrap();
    let mut run = Run::new(driver, program).unwrap();
    let view = run.barrier(|barrier| barrier.view()).unwrap();
    let services = view.machines[1..].iter().map(|machine| machine.id);
    (run, services.collect())
}

#[test]
fn every_fault_takes_effect_and_its_recovery_leaves_nothing_behind() {
    let (_, services) = world(Program::default());
    for (kind, length) in KINDS
        .into_iter()
        .flat_map(|kind| LENGTHS.map(|l| (kind, l)))
    {
        for seed in 0..SEEDS {
            let what = format!("{kind:?} for {length:?} with seed {seed}");
            let rng = &mut Rng::new(seed);
            let span = build_fault(kind, services[0], &services, START, length, "f", rng)
                .unwrap_or_else(|| panic!("no {what}"));
            let ends = span.ends_at();
            let inputs = span.into_inputs();
            let count = inputs.len();
            let (mut run, _) = world(Program::new(inputs).unwrap());
            // Every machine runs and no fault is active.
            let mut healthy = |until| {
                run.advance(until).unwrap();
                let view = run.barrier(|barrier| barrier.view()).unwrap();
                let mut states = view.machines.iter().map(|machine| machine.state);
                view.handles.is_empty() && states.all(|state| state == MachineState::Running)
            };
            assert!(healthy(START), "{what}: before the start");
            let moment = Duration::from_millis(5);
            assert!(!healthy(add_duration(START, moment)), "{what}: no effect");
            assert!(healthy(add_duration(ends, moment)), "{what}: left behind");
            let mut settled = 0;
            for record in run.trace().records() {
                let Entry::Event(event) = &record.entry else {
                    continue;
                };
                match &**event {
                    EventKind::InputRejected { key, rejection } => {
                        panic!("{what}: {} rejected: {rejection:?}", key.as_str())
                    }
                    EventKind::FaultSettled { status, detail, .. } => {
                        assert_eq!(*status, SettlementStatus::Applied, "{what}: {detail}");
                        settled += 1;
                    }
                    _ => {}
                }
            }
            assert_eq!(settled, count, "{what}: settlements");
        }
    }
}

#[test]
fn a_fault_its_peers_cannot_make_is_refused() {
    let (_, services) = world(Program::default());
    let build = |kind, peers: &[MachineId], connections: &[Connection]| {
        let rng = &mut Rng::new(1);
        let (target, length) = (services[0], LENGTHS[1]);
        build_fault_with_connections(
            kind,
            target,
            peers,
            connections,
            2_000_000,
            START,
            length,
            "f",
            rng,
        )
    };
    for kind in KINDS {
        let needed = match kind {
            BridgePartition => 3,
            Partition | QuorumSplit | ClientMinority | AsymPartition | NetShape | PeerDelay
            | TcpReset => 2,
            _ => 1,
        };
        for count in 1..=services.len() {
            let built = build(kind, &services[..count], &[]).is_some();
            assert_eq!(built, count >= needed, "{kind:?} among {count}");
        }
    }
    let connection = Connection {
        from: "m1".into(),
        src_addr: [10, 0, 0, 2].into(),
        src_port: 40000,
        to: "m2".into(),
        dst_addr: [10, 0, 0, 3].into(),
        dst_port: 80,
        incarnation: 1,
    };
    assert!(build(DropConn, &services, &[]).is_none());
    let span = build(DropConn, &services, std::slice::from_ref(&connection)).unwrap();
    assert!(matches!(
        &span.start.what,
        What::Action { action: Action::DropConnection { connection: dropped }, handle: Some(_) }
            if *dropped == connection
    ));
}

#[test]
fn all_names_every_kind_once() {
    let all = FaultKind::parse_list("all").unwrap();
    assert_eq!(all.len(), KINDS.len() + 1);
    assert!(KINDS
        .iter()
        .chain([&DropConn])
        .all(|kind| all.contains(kind)));
    // A report's name for a kind is one `--faults` takes.
    for kind in all {
        let name = serde_json::to_value(kind).unwrap();
        let parsed = FaultKind::parse_list(name.as_str().unwrap()).unwrap();
        assert_eq!(parsed, vec![kind]);
    }
}

#[test]
fn none_parses_to_empty_fault_list_while_blank_is_rejected() {
    assert_eq!(FaultKind::parse_list("none").unwrap(), Vec::new());
    assert_eq!(FaultKind::parse_list("  NONE  ").unwrap(), Vec::new());
    assert!(FaultKind::parse_list("").is_err());
    assert!(FaultKind::parse_list(" , ").is_err());
}

#[test]
fn network_shaping_faults_respect_high_global_network_latency() {
    let shape_kinds = [AsymPartition, TcpReset, NetShape, PeerDelay];
    for latency in [Duration::from_millis(5), Duration::from_millis(50)] {
        let (mut probe_run, services) = world_with_latency(Program::default(), latency);
        let min_latency_ns = probe_run
            .barrier(|barrier| barrier.network_latency_ns())
            .unwrap();
        assert_eq!(min_latency_ns, latency.as_nanos() as u64);

        for kind in shape_kinds {
            for seed in 0..SEEDS {
                let what = format!("{kind:?} at {latency:?} latency with seed {seed}");
                let rng = &mut Rng::new(seed);
                let span = build_fault_with_connections(
                    kind,
                    services[0],
                    &services,
                    &[],
                    min_latency_ns,
                    START,
                    Duration::from_millis(200),
                    "f",
                    rng,
                )
                .unwrap_or_else(|| panic!("no {what}"));
                let ends = span.ends_at();
                let inputs = span.into_inputs();
                let count = inputs.len();
                let (mut run, _) = world_with_latency(Program::new(inputs).unwrap(), latency);
                let mut healthy = |until| {
                    run.advance(until).unwrap();
                    let view = run.barrier(|barrier| barrier.view()).unwrap();
                    let mut states = view.machines.iter().map(|machine| machine.state);
                    view.handles.is_empty() && states.all(|state| state == MachineState::Running)
                };
                assert!(healthy(START), "{what}: before the start");
                assert!(
                    !healthy(add_duration(START, Duration::from_millis(100))),
                    "{what}: no effect"
                );
                assert!(
                    healthy(add_duration(ends, Duration::from_millis(100))),
                    "{what}: left behind"
                );
                let mut settled = 0;
                for record in run.trace().records() {
                    let Entry::Event(event) = &record.entry else {
                        continue;
                    };
                    match &**event {
                        EventKind::InputRejected { key, rejection } => {
                            panic!("{what}: {} rejected: {rejection:?}", key.as_str())
                        }
                        EventKind::FaultSettled { status, detail, .. } => {
                            assert_eq!(*status, SettlementStatus::Applied, "{what}: {detail}");
                            settled += 1;
                        }
                        _ => {}
                    }
                }
                assert_eq!(settled, count, "{what}: settlements");
            }
        }
    }
}

#[test]
fn min_peers_matches_fault_construction_across_cluster_sizes() {
    let conn = Connection {
        from: "m1".into(),
        src_addr: [10, 0, 0, 2].into(),
        src_port: 40000,
        to: "m2".into(),
        dst_addr: [10, 0, 0, 3].into(),
        dst_port: 80,
        incarnation: 1,
    };
    let all = FaultKind::all();
    for peer_count in 1..=3 {
        let peers: Vec<MachineId> = (1..=peer_count).map(MachineId::at).collect();
        for &kind in &all {
            let mut rng = Rng::new(42);
            let built = build_fault_with_connections(
                kind,
                peers[0],
                &peers,
                std::slice::from_ref(&conn),
                2_000_000,
                START,
                Duration::from_millis(200),
                "mp",
                &mut rng,
            );
            assert_eq!(
                built.is_some(),
                peer_count >= kind.min_peers(),
                "kind={kind:?} peer_count={peer_count} min_peers={}",
                kind.min_peers()
            );
        }
    }
}
