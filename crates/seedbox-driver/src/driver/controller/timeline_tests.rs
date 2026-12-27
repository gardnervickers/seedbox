//! Queue ownership, overflow, and acknowledgement timing at the Driver boundary.
use super::tests::{configured, replies};
use crate::driver::{fixture::owned::*, *};
use std::{collections::BTreeMap, time::Duration};
#[test]
fn call_and_boot_pinned_reply_are_both_closed_codec_state() {
    for boundary in [5, 8] {
        let specs = vec![
            spec(0, true, vec![(2, call(1, r#""op":"now""#))]),
            spec(1, true, vec![]),
        ];
        let mut d = configured(specs.clone(), Some(Some(MachineId::ORACLE)));
        advance(&mut d, boundary);
        assert_eq!(
            d.execution
                .events
                .values()
                .flatten()
                .filter(|event| match event {
                    Scheduled::Control(control::Event::Call { .. }) => boundary == 5,
                    Scheduled::Control(control::Event::Reply { .. }) => boundary == 8,
                    _ => false,
                })
                .count(),
            1
        );
        let c = d.checkpoint().unwrap();
        reference_observer_session(&mut d);
        assert_eq!(c.controller_setup(), d.controller_setup());
        let (bytes, store) = artifact(c);
        let expected = advance(&mut d, 25);
        let state = states(&d);
        let c = decode(&bytes, &store);
        let mut branch = restore(&c);
        assert_eq!(advance(&mut branch, 25), expected);
        assert_eq!(states(&branch), state);
        assert_eq!(replies(&branch).len(), 1);
        let mut fresh = configured(specs, Some(Some(MachineId::ORACLE)));
        advance(&mut fresh, boundary);
        reference_observer_session(&mut fresh);
        assert_eq!(advance(&mut fresh, 25), expected);
        assert_eq!(states(&fresh), state);
    }
}
#[test]
fn acknowledgement_effect_time_not_commit_time_sets_reply_deadline() {
    let mut d = configured(
        vec![
            spec(
                0,
                true,
                vec![
                    (0, Response::Ready),
                    (
                        3,
                        call(
                            1,
                            r#""op":"clock_skew","target":{"machine":"fixture-1"},"offset_ns":1"#,
                        ),
                    ),
                ],
            ),
            spec(1, true, vec![(0, Response::Ready)]),
        ],
        Some(Some(MachineId::ORACLE)),
    );
    let events = advance(&mut d, 30);
    let r = replies(&d);
    assert_eq!(r.len(), 1);
    let effect = r[0].1["effect_at_ns"].as_u64().unwrap();
    assert_eq!(effect, 11);
    assert_eq!(r[0].0, effect + 5);
    // The settlement is stamped with the acknowledgement's own time too, not
    // with the commit that carried it.
    assert!(events.iter().any(|event| matches!(event.kind, EventKind::FaultSettled { outcome_at: Some(time), .. } if time == at(effect)) && event.at == at(effect)));
    assert_eq!(r[0].1["replied_at_ns"], effect + 5);
}
#[test]
fn checked_admission_and_reply_overflow_poison_without_wrapping() {
    for (observed, reply_overflow) in [(u64::MAX - 3, false), (u64::MAX - 9, true)] {
        let specs: BTreeMap<_, _> = [spec(0, true, vec![(observed, call(1, r#""op":"now""#))])]
            .into_iter()
            .map(|s| (s.name.clone(), s))
            .collect();
        let setup = NetworkSetup::from(
            NetworkConfig::new(Duration::from_nanos(2), Duration::ZERO, 0).unwrap(),
        )
        .with_controller(Some(MachineId::ORACLE), Duration::from_nanos(5))
        .unwrap();
        let mut d = Driver::new_seeded(
            at(u64::MAX - 10),
            Duration::from_nanos(1),
            51,
            || Ok(Context(None)),
            fixture::definition(0),
            vec![],
            vec![],
            setup,
            move |definition| Ok(Mock::new(specs[&definition.name].clone())),
        )
        .unwrap();
        let error = loop {
            match d.step(at(u64::MAX - 2)) {
                Err(error) => break error,
                Ok(_) => assert!(d.now() < at(u64::MAX - 2), "overflow call was lost"),
            }
        };
        if reply_overflow {
            assert!(
                matches!(error, Error::Control(message) if message.contains("reply time overflow"))
            );
        } else {
            assert!(matches!(error, Error::TimeOverflow));
        }
        assert!(matches!(d.step(at(u64::MAX - 1)), Err(Error::Failed)));
    }
}

#[test]
fn same_time_input_and_reply_keep_existing_fifo_rules() {
    let mut d = configured(
        vec![
            spec(
                0,
                true,
                vec![
                    (0, Response::Ready),
                    (0, call(1, r#""op":"now""#)),
                    (5, call(2, r#""op":"now""#)),
                ],
            ),
            spec(1, true, vec![(0, Response::Ready)]),
        ],
        Some(Some(MachineId::ORACLE)),
    );
    d.schedule(
        at(10),
        key("host-at-reply"),
        Action::Pause(Target::Machine(MachineId(0))),
    )
    .unwrap();
    d.schedule(
        at(11),
        key("resume-host-controller"),
        Action::Resume(Target::Machine(MachineId(0))),
    )
    .unwrap();
    let events = advance(&mut d, 25);
    let faults: Vec<_> = events
        .iter()
        .filter_map(|event| {
            if let EventKind::FaultAdmitted(record) = &event.kind {
                (event.at == at(10)).then_some((event.at, &record.origin))
            } else {
                None
            }
        })
        .collect();
    assert_eq!(faults.len(), 1);
    // Host input admission takes its prequeued FIFO turn, but its effect plan
    // appends behind an already-queued reply. Admission is not effect dispatch.
    assert!(matches!(faults[0], (time, FaultOrigin::Input { .. }) if time == at(10)));
    let pause = events
        .iter()
        .position(|event| {
            event.at == at(10)
                && matches!(
                    event.kind,
                    EventKind::Transition {
                        machine: MachineId(0),
                        change: Transition::Paused,
                        ..
                    }
                )
        })
        .unwrap();
    let reply = events
        .iter()
        .position(|event| {
            event.at == at(10) && matches!(event.kind, EventKind::ReplyAdmitted { .. })
        })
        .unwrap();
    let host_admission = events.iter().position(|event| event.at == at(10) && matches!(&event.kind, EventKind::FaultAdmitted(record) if matches!(record.origin, FaultOrigin::Input { .. }))).unwrap();
    assert!(host_admission < reply && reply < pause);
    let r = replies(&d);
    assert_eq!(r.len(), 2);
    assert_eq!(r[0].1["admitted_at_ns"], 5);
    assert_eq!(r[0].0, 10);
    assert_eq!(r[1].1["admitted_at_ns"], 10);
    assert_eq!(r[1].0, 15);
}

#[test]
fn pending_old_boot_call_cannot_steal_reused_successor_rpc_identity() {
    let mut d = configured(
        vec![
            spec(
                0,
                true,
                vec![(2, call(1, r#""op":"sleep","duration_ns":20"#))],
            ),
            spec(1, true, vec![]),
        ],
        Some(Some(MachineId::ORACLE)),
    );
    advance(&mut d, 8);
    let boot = d.execution.machines[0].lifecycle.boot();
    let plans = d
        .execution
        .control
        .admission(
            &mut d.execution.machines,
            MachineId::ORACLE,
            at(8),
            crate::oracle::observation::Transition::Reboot { new_boot: boot + 1 },
        )
        .unwrap();
    d.control_plans(plans).unwrap();
    d.execution.machines[0]
        .machine
        .as_mut()
        .unwrap()
        .state
        .sends
        .push_back((9, call(1, r#""op":"now""#)));
    advance(&mut d, 15);
    let (bytes, store) = artifact(d.checkpoint().unwrap());
    reference_observer_session(&mut d);
    let expected = advance(&mut d, 40);
    let expected_states = states(&d);
    let result = replies(&d);
    assert_eq!(result.len(), 1);
    assert_eq!(result[0].0, 19);
    assert_eq!(result[0].1["requested_at_ns"], 9);
    let c = decode(&bytes, &store);
    let mut branch = restore(&c);
    assert_eq!(advance(&mut branch, 40), expected);
    assert_eq!(states(&branch), expected_states);
    assert_eq!(replies(&branch).len(), 1);
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct ControllerGuest {
    sends: VecDeque<(u64, Response)>,
    declared: Vec<String>,
    held: bool,
    crashed: bool,
    replies: Vec<(u64, serde_json::Value)>,
}

impl Machine for ControllerGuest {
    type Context = ();
    type Error = Io;
    type Snapshot = Self;

    fn run(&mut self, c: &mut RunContext<'_, ()>, upto: Timestamp) -> Result<StopReason, Io> {
        let now = c.clock.now();
        while let Some(input) = c.inbox.take() {
            match input.payload {
                crate::pv::Request::Crash => {
                    self.crashed = true;
                    self.held = false;
                }
                crate::pv::Request::DeclareBreaks { names } => self.declared = names,
                crate::pv::Request::StepRealtime { id, .. } => {
                    let item = (
                        now + 3,
                        Response::CommandAcknowledged {
                            id,
                            result: crate::pv::CommandResult::Rejected,
                        },
                    );
                    let index = self.sends.partition_point(|(t, _)| *t <= item.0);
                    self.sends.insert(index, item);
                }
                crate::pv::Request::SimulationReply { payload, .. } => {
                    self.replies
                        .push((now, serde_json::from_slice(&payload).unwrap()));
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
        while self
            .sends
            .front()
            .is_some_and(|(t, _)| *t <= upto.as_nanos())
        {
            let (t, payload) = self.sends.pop_front().unwrap();
            let t = t.max(now);
            if let Response::Break { name } = &payload {
                if !self.declared.contains(name) {
                    continue;
                }
                self.held = true;
                c.outbox
                    .emit(crate::pv::Output { at: at(t), payload })
                    .unwrap();
                return Ok(StopReason::Blocked {
                    reached: at(t),
                    deadline: None,
                });
            }
            c.outbox
                .emit(crate::pv::Output { at: at(t), payload })
                .unwrap();
        }
        Ok(StopReason::BoundaryReached)
    }

    fn snapshot(&mut self) -> Result<Self, Io> {
        Ok(self.clone())
    }
}

fn controller_guest_driver(
    oracle: Vec<(u64, Response)>,
    worker: Vec<(u64, Response)>,
) -> Driver<ControllerGuest> {
    let setup =
        NetworkSetup::from(NetworkConfig::new(Duration::from_nanos(2), Duration::ZERO, 0).unwrap())
            .with_controller(Some(MachineId::ORACLE), Duration::from_nanos(5))
            .unwrap();
    let mut scripts = vec![oracle, worker].into_iter();
    Driver::new_seeded(
        at(0),
        Duration::from_nanos(10),
        51,
        || Ok(()),
        fixture::definition(0),
        vec![fixture::definition(1)],
        vec![],
        setup,
        move |_| {
            Ok(ControllerGuest {
                sends: scripts.next().unwrap().into(),
                ..Default::default()
            })
        },
    )
    .unwrap()
}

fn roundtrip_guest_checkpoint(d: &mut Driver<ControllerGuest>) -> Driver<ControllerGuest> {
    let mut store = BTreeMap::new();
    let mut next = 0u64;
    let refs = d
        .checkpoint_map(|snapshot| {
            let mut digest = [0u8; 32];
            digest[..8].copy_from_slice(&next.to_le_bytes());
            next += 1;
            store.insert(digest, snapshot);
            Ok::<_, Io>(SnapshotReference::new(digest, 1))
        })
        .unwrap();
    let mut bytes = Vec::new();
    refs.write_to(&mut bytes).unwrap();
    let decoded = Checkpoint::read_from(&mut &bytes[..], limits()).unwrap();
    let checkpoint = decoded
        .try_map_snapshots(|reference| Ok::<_, Io>(store[reference.digest()].clone()))
        .unwrap();
    Driver::<ControllerGuest>::from_checkpoint(
        &checkpoint,
        || Ok(()),
        |saved| Ok(saved.clone()),
        |_| unreachable!("no spawns"),
    )
    .unwrap()
}

fn advance_guest(d: &mut Driver<ControllerGuest>, end: u64) -> Vec<Event> {
    let mut events = d.drain_events();
    for _ in 0..1000 {
        if d.now() >= at(end) || d.execution.finished.is_some() {
            return events;
        }
        let outcome = d.step(at(end)).unwrap();
        events.extend(d.drain_events());
        assert!(matches!(outcome, StepOutcome::BarrierReached { .. }));
    }
    panic!("controller guest continuation did not finish");
}

fn guest_states(d: &Driver<ControllerGuest>) -> Vec<ControllerGuest> {
    d.execution
        .machines
        .iter()
        .map(|e| e.machine.as_ref().unwrap().clone())
        .collect()
}

#[test]
fn rejected_clock_skew_reply_uses_observed_time_and_checkpoints_in_flight() {
    let mut d = controller_guest_driver(
        vec![
            (0, Response::Ready),
            (
                3,
                call(
                    1,
                    r#""op":"clock_skew","target":{"machine":"fixture-1"},"offset_ns":1"#,
                ),
            ),
        ],
        vec![(0, Response::Ready)],
    );
    // Call at 3 is admitted at 8; fixture-1 rejects StepRealtime at 11, which
    // commits at 12 while act = 11 + 2 = 13 > 12 and the reply is in flight until 16.
    advance_guest(&mut d, 12);
    assert_eq!(d.now(), at(12));
    assert!(d.execution.events.get(&at(16)).is_some_and(|queue| {
        queue
            .iter()
            .any(|event| matches!(event, Scheduled::Control(control::Event::Reply { .. })))
    }));
    let mut restored = roundtrip_guest_checkpoint(&mut d);
    d.drain_observations();
    d.observations = ObservationState::default();
    let expected = advance_guest(&mut d, 30);
    let expected_states = guest_states(&d);
    assert_eq!(advance_guest(&mut restored, 30), expected);
    assert_eq!(guest_states(&restored), expected_states);
    let r = &expected_states[0].replies;
    assert_eq!(r.len(), 1);
    assert_eq!(r[0].0, 16);
    assert_eq!(r[0].1["ok"], false);
    assert_eq!(r[0].1["error"]["code"], "invalid_state");
    assert_eq!(r[0].1["requested_at_ns"], 3);
    assert_eq!(r[0].1["admitted_at_ns"], 8);
    assert!(r[0].1["effect_at_ns"].is_null());
    assert_eq!(r[0].1["replied_at_ns"], 16);
}

#[test]
fn wait_break_reply_uses_hit_time_and_checkpoints_in_flight_after_crash() {
    let pv = faults::Engine {
        backend: seedbox_spec::backend::CpuBackend::Pv,
        architecture: seedbox_spec::definition::Architecture::Aarch64,
    };
    let mut d = controller_guest_driver(
        vec![
            (0, call(1, r#""op":"declare_breaks","names":["leader"]"#)),
            (1, call(2, r#""op":"wait_break","timeout_ns":1000"#)),
        ],
        vec![(
            11,
            Response::Break {
                name: "leader".into(),
            },
        )],
    );
    d.set_engine(pv);
    // declare_breaks is admitted at 5; wait_break is admitted and parked at 6.
    // fixture-1 hits "leader" at 11, committing at 12 (act = 13 > 12), waking
    // wait_break with effect_at_ns = 11 and reply due at 16. Crashing fixture-1
    // at 12 clears the suspension while the reply is still in flight.
    d.schedule(
        at(12),
        key("crash-worker"),
        Action::Crash(Target::Machine(MachineId(1))),
    )
    .unwrap();
    advance_guest(&mut d, 12);
    assert_eq!(
        d.step(at(12)).unwrap(),
        StepOutcome::BarrierReached { at: at(12) }
    );
    assert_eq!(d.now(), at(12));
    assert!(!d.execution.control.service.breaks.any_suspended());
    assert!(d.execution.events.get(&at(16)).is_some_and(|queue| {
        queue
            .iter()
            .any(|event| matches!(event, Scheduled::Control(control::Event::Reply { .. })))
    }));
    let mut restored = roundtrip_guest_checkpoint(&mut d);
    restored.set_engine(pv);
    d.drain_observations();
    d.observations = ObservationState::default();
    let expected = advance_guest(&mut d, 30);
    let expected_states = guest_states(&d);
    assert_eq!(advance_guest(&mut restored, 30), expected);
    assert_eq!(guest_states(&restored), expected_states);
    let r = &expected_states[0].replies;
    assert_eq!(r.len(), 2);
    assert_eq!(r[1].0, 16);
    assert_eq!(r[1].1["ok"], true);
    assert_eq!(r[1].1["requested_at_ns"], 1);
    assert_eq!(r[1].1["admitted_at_ns"], 6);
    assert_eq!(r[1].1["effect_at_ns"], 11);
    assert_eq!(r[1].1["replied_at_ns"], 16);
    assert_eq!(r[1].1["result"]["break_id"], 1);
    assert_eq!(r[1].1["result"]["at_ns"], 11);
}
