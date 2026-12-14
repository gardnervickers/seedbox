use super::*;
use crate::clock::Clock;
use std::sync::Arc;
type PVMachine = crate::machine::test_environment::Environment<super::PVMachine>;
use crate::rng::SeededRng;

fn at(n: u64) -> Timestamp {
    Timestamp::from_nanos(n)
}

use super::test_image::{program, timed_guest, Op};

#[test]
fn invalid_inputs_fail_before_spawning_worker() {
    let clock = Arc::new(crate::clock::SimulationClock::new(0));
    let error = PVMachine::new(
        Path::new("/no-worker"),
        vec![],
        vec![],
        SeededRng::new(1),
        clock,
    )
    .err()
    .unwrap();
    assert!(!error.to_string().contains("machine worker"));
}

#[test]
#[ignore = "requires a native PV hypervisor and SEEDBOX_PV_WORKER"]
fn native_indefinite_idle_and_capture_failure_keep_valid_machine() {
    let executable = std::env::var_os("SEEDBOX_PV_WORKER").expect("set SEEDBOX_PV_WORKER");
    let clock = Arc::new(crate::clock::SimulationClock::new(37));
    let code = program(&[Op::Ready, Op::Idle]);
    let mut machine = PVMachine::new(
        Path::new(&executable),
        code,
        b"initrd".to_vec(),
        SeededRng::new(7),
        clock.clone(),
    )
    .unwrap();
    assert_eq!(
        machine.run(&mut (), at(100)).unwrap(),
        StopReason::Blocked {
            reached: at(37),
            deadline: None
        }
    );
    assert_eq!(clock.now(), 37);
    let existing = machine.directory.path().join("kernel");
    assert!(machine
        .worker()
        .unwrap()
        .call(Request::Capture(existing))
        .is_err());
    let snapshot = machine.snapshot().unwrap();
    assert_eq!(
        machine.run(&mut (), at(100)).unwrap(),
        StopReason::Blocked {
            reached: at(37),
            deadline: None
        }
    );
    machine
        .request(seedbox_machine::pv::Request::Crash)
        .unwrap();
    assert!(
        matches!(machine.run(&mut (), at(100)).unwrap(), StopReason::Exited { reached, reason: ExitReason::Crashed } if reached == at(100))
    );
    assert!(machine.run(&mut (), at(101)).is_err());
    assert!(machine.snapshot().is_ok());
    drop(machine);
    let mut branch = PVMachine::from_snapshot(Path::new(&executable), &snapshot, clock).unwrap();
    assert_eq!(
        branch.run(&mut (), at(100)).unwrap(),
        StopReason::Blocked {
            reached: at(37),
            deadline: None
        }
    );
}

#[test]
#[ignore = "requires a native PV hypervisor and SEEDBOX_PV_WORKER"]
fn native_retained_initrd_files_boot_in_place_and_capture_like_their_bytes() {
    let executable = std::env::var_os("SEEDBOX_PV_WORKER").expect("set SEEDBOX_PV_WORKER");
    let executable = Path::new(&executable);
    let initrd: Vec<u8> = (0..3 << 20).map(|i| (i % 251) as u8).collect();
    let directory = tempfile::tempdir().unwrap();
    let file = directory.path().join("boot-archive");
    fs::write(&file, &initrd).unwrap();
    // Segments: the first whole 16 KiB pages, so the second maps on a page;
    // the second not, so the third starts off a page and is copied.
    let cuts = [0, 64 << 10, (164 << 10) + 7, initrd.len()];
    let mut segments = Vec::new();
    for (index, range) in cuts.windows(2).enumerate() {
        let path = directory.path().join(format!("segment-{index}"));
        fs::write(&path, &initrd[range[0]..range[1]]).unwrap();
        segments.push((path, (range[1] - range[0]) as u64));
    }
    let mut captures = Vec::new();
    for retained in [0, 1, 2] {
        let input = match retained {
            0 => initrd.clone().into(),
            1 => Initrd::Files(vec![(file.clone(), initrd.len() as u64)].into()),
            _ => Initrd::Files(segments.clone().into()),
        };
        let raw = super::PVMachine::construct_with_memory(
            executable,
            program(&[Op::Ready, Op::Idle]),
            input,
            TEST_COMMAND_LINE.into(),
            None,
            None,
            128 << 20,
        )
        .unwrap();
        // Only a machine given bytes writes them into its scratch directory.
        assert_eq!(raw.directory.path().join("initrd").exists(), retained == 0);
        let clock = Arc::new(crate::clock::SimulationClock::new(37));
        let mut machine = seedbox_machine::test_support::test_environment::Environment::configured(
            raw,
            SeededRng::new(7),
            clock,
        );
        assert_eq!(
            machine.run(&mut (), at(100)).unwrap(),
            StopReason::Blocked {
                reached: at(37),
                deadline: None
            }
        );
        let mut bytes = Vec::new();
        machine.snapshot().unwrap().write_to(&mut bytes).unwrap();
        captures.push(bytes);
    }
    // The worker loaded the same initrd into RAM each way.
    assert!(captures[0] == captures[1]);
    assert!(captures[0] == captures[2]);
    assert_eq!(fs::read(&file).unwrap(), initrd);
}

#[test]
#[ignore = "requires a native PV hypervisor and SEEDBOX_PV_WORKER"]
fn native_machine_loaded_ahead_boots_and_fails_as_one_loaded_at_its_boot() {
    let executable = std::env::var_os("SEEDBOX_PV_WORKER").expect("set SEEDBOX_PV_WORKER");
    let executable = Path::new(&executable);
    let initrd: Vec<u8> = (0..3 << 20).map(|i| (i % 251) as u8).collect();
    let directory = tempfile::tempdir().unwrap();
    let file = directory.path().join("boot-archive");
    fs::write(&file, &initrd).unwrap();
    let missing = directory.path().join("missing-archive");
    let machine = |path: &Path, ahead: bool| {
        let mut raw = super::PVMachine::construct_with_memory(
            executable,
            program(&[Op::Ready, Op::Idle]),
            Initrd::Files(vec![(path.to_owned(), initrd.len() as u64)].into()),
            TEST_COMMAND_LINE.into(),
            None,
            None,
            128 << 20,
        )
        .unwrap();
        if ahead {
            raw.load_ahead();
            assert!(raw.ahead.is_some());
        }
        seedbox_machine::test_support::test_environment::Environment::configured(
            raw,
            SeededRng::new(7),
            Arc::new(crate::clock::SimulationClock::new(37)),
        )
    };
    let mut captures = Vec::new();
    let mut errors = Vec::new();
    for ahead in [false, true] {
        let mut booted = machine(&file, ahead);
        assert_eq!(
            booted.run(&mut (), at(100)).unwrap(),
            StopReason::Blocked {
                reached: at(37),
                deadline: None
            }
        );
        let mut bytes = Vec::new();
        booted.snapshot().unwrap().write_to(&mut bytes).unwrap();
        captures.push(bytes);
        drop(booted);
        // A load that fails is the boot's error, with the same text.
        let mut failing = machine(&missing, ahead);
        errors.push(failing.run(&mut (), at(100)).unwrap_err().to_string());
        // A machine dropped before its boot ends its loading worker.
        drop(machine(&file, ahead));
    }
    assert!(captures[0] == captures[1]);
    assert_eq!(errors[0], errors[1]);
    assert!(errors[0].contains("PV initrd map"), "{}", errors[0]);
}

#[test]
fn a_worker_that_cannot_start_ahead_fails_its_boot_as_without() {
    let errors: Vec<_> = [false, true]
        .into_iter()
        .map(|ahead| {
            let mut raw = super::PVMachine::from_boot_inputs(
                Path::new("/missing/pv-worker"),
                program(&[Op::Spin]),
                b"initrd".to_vec(),
            )
            .unwrap();
            if ahead {
                raw.load_ahead();
            }
            let mut machine =
                seedbox_machine::test_support::test_environment::Environment::configured(
                    raw,
                    SeededRng::new(7),
                    Arc::new(crate::clock::SimulationClock::new(0)),
                );
            machine.run(&mut (), at(1)).unwrap_err().to_string()
        })
        .collect();
    assert_eq!(errors[0], errors[1]);
    assert!(errors[0].contains("/missing/pv-worker"), "{}", errors[0]);
}

#[test]
#[ignore = "requires a native PV hypervisor and SEEDBOX_PV_WORKER"]
fn native_runnable_gap_adopts_time_without_executing_guest_work() {
    let executable = std::env::var_os("SEEDBOX_PV_WORKER").expect("set SEEDBOX_PV_WORKER");
    let executable = Path::new(&executable);
    let clock = Arc::new(crate::clock::SimulationClock::new(0));
    let code = program(&[Op::Ready, Op::Yield, Op::PowerOff]);
    let mut machine = PVMachine::new(
        executable,
        code,
        b"initrd".to_vec(),
        SeededRng::new(7),
        clock.clone(),
    )
    .unwrap();
    assert_eq!(
        machine.run(&mut (), at(10)).unwrap(),
        StopReason::BoundaryReached
    );
    let snapshot = machine.snapshot().unwrap();
    clock.set(30);
    assert!(machine.run(&mut (), at(29)).is_err());
    assert_eq!(machine.reached, 10); // Invalid budget did not adopt time or execute.
    assert_eq!(
        machine.run(&mut (), at(30)).unwrap(),
        StopReason::BoundaryReached
    );
    assert_eq!(machine.reached, 30);
    assert_eq!(clock.now(), 30);
    // The instruction following the old boundary powers off. It must still be
    // pending after time adoption, and executes at 30 rather than at 10.
    assert_eq!(
        machine.run(&mut (), at(31)).unwrap(),
        StopReason::Exited {
            reached: at(30),
            reason: ExitReason::Shutdown,
        }
    );
    assert!(machine.run(&mut (), at(31)).is_err());
    let mut branch = PVMachine::from_snapshot(executable, &snapshot, clock).unwrap();
    assert_eq!(
        branch.run(&mut (), at(30)).unwrap(),
        StopReason::BoundaryReached
    );
    assert_eq!(
        branch.run(&mut (), at(31)).unwrap(),
        StopReason::Exited {
            reached: at(30),
            reason: ExitReason::Shutdown,
        }
    );
}

#[test]
#[ignore = "requires a native PV hypervisor and SEEDBOX_PV_WORKER"]
fn native_overdue_timer_is_delivered_at_adopted_time_after_a_gap() {
    let executable = std::env::var_os("SEEDBOX_PV_WORKER").expect("set SEEDBOX_PV_WORKER");
    let executable = Path::new(&executable);
    let clock = Arc::new(crate::clock::SimulationClock::new(0));
    let mut machine = PVMachine::new(
        executable,
        timed_guest(),
        b"initrd".to_vec(),
        SeededRng::new(7),
        clock.clone(),
    )
    .unwrap();
    assert_eq!(
        machine.run(&mut (), at(1)).unwrap(),
        StopReason::Blocked {
            reached: at(0),
            deadline: Some(at(5)),
        }
    );
    let snapshot = machine.snapshot().unwrap();
    // Adoption before the deadline must preserve the original timer.
    clock.set(3);
    assert_eq!(
        machine.run(&mut (), at(3)).unwrap(),
        StopReason::Blocked {
            reached: at(3),
            deadline: Some(at(5)),
        }
    );
    clock.set(30);
    assert_eq!(
        machine.run(&mut (), at(30)).unwrap(),
        StopReason::BoundaryReached
    );
    assert_eq!(
        machine.run(&mut (), at(31)).unwrap(),
        StopReason::Exited {
            reached: at(30),
            reason: ExitReason::Shutdown,
        }
    );
    let mut branch = PVMachine::from_snapshot(executable, &snapshot, clock).unwrap();
    assert_eq!(
        branch.run(&mut (), at(31)).unwrap(),
        StopReason::Exited {
            reached: at(30),
            reason: ExitReason::Shutdown,
        }
    );
}

#[test]
#[ignore = "requires a native PV hypervisor and SEEDBOX_PV_WORKER"]
fn native_time_adoption_does_not_wake_indefinitely_blocked_work() {
    let executable = std::env::var_os("SEEDBOX_PV_WORKER").expect("set SEEDBOX_PV_WORKER");
    let clock = Arc::new(crate::clock::SimulationClock::new(0));
    // Idle with no timer armed; the power-off must remain unexecuted.
    let code = program(&[Op::Ready, Op::Idle, Op::PowerOff]);
    let mut machine = PVMachine::new(
        Path::new(&executable),
        code,
        b"initrd".to_vec(),
        SeededRng::new(7),
        clock.clone(),
    )
    .unwrap();
    assert_eq!(
        machine.run(&mut (), at(1)).unwrap(),
        StopReason::Blocked {
            reached: at(0),
            deadline: None,
        }
    );
    clock.set(30);
    assert_eq!(
        machine.run(&mut (), at(30)).unwrap(),
        StopReason::Blocked {
            reached: at(30),
            deadline: None,
        }
    );
    assert_eq!(
        machine.run(&mut (), at(100)).unwrap(),
        StopReason::Blocked {
            reached: at(30),
            deadline: None,
        }
    );
}

#[test]
#[ignore = "requires a native PV hypervisor and SEEDBOX_PV_WORKER"]
fn native_repeated_run_keeps_execution_position_when_shared_clock_lags() {
    let executable = std::env::var_os("SEEDBOX_PV_WORKER").expect("set SEEDBOX_PV_WORKER");
    let clock = Arc::new(crate::clock::SimulationClock::new(0));
    let code = program(&[Op::Ready, Op::Yield, Op::PowerOff]);
    let mut machine = PVMachine::new(
        Path::new(&executable),
        code,
        b"initrd".to_vec(),
        SeededRng::new(7),
        clock.clone(),
    )
    .unwrap();
    assert_eq!(
        machine.run(&mut (), at(10)).unwrap(),
        StopReason::BoundaryReached
    );
    assert_eq!(clock.now(), 0);
    assert_eq!(
        machine.run(&mut (), at(20)).unwrap(),
        StopReason::Exited {
            reached: at(10),
            reason: ExitReason::Shutdown
        }
    );
    assert_eq!(clock.now(), 0);
}

#[test]
fn deferred_startup_failure_is_a_run_error_and_invalidates_the_machine() {
    let machine = super::PVMachine::from_boot_inputs(
        Path::new("/missing/pv-worker"),
        program(&[Op::Spin]),
        b"initrd".to_vec(),
    )
    .unwrap();
    crate::machine::test_environment::check_deferred_startup_failure(machine, "/missing/pv-worker");
}

#[test]
fn complete_kernel_arguments_survive_uninitialized_snapshot() {
    let arguments = "rdinit=/custom caller=a caller=b";
    let mut machine = super::PVMachine::construct(
        Path::new("/not-spawned"),
        timed_guest(),
        b"initrd".to_vec(),
        arguments.into(),
        None,
        None,
    )
    .unwrap();
    let snapshot = machine.capture().unwrap();
    let restored = super::PVMachine::from_snapshot(Path::new("/not-spawned"), &snapshot).unwrap();
    assert_eq!(restored.command_line, arguments);
    assert!(super::PVMachine::construct(
        Path::new("/not-spawned"),
        timed_guest(),
        b"initrd".to_vec(),
        "bad\0argument".into(),
        None,
        None
    )
    .is_err());
}

#[test]
fn network_identity_survives_uninitialized_snapshot_without_repeating_arguments() {
    let interface = seedbox_machine::definition::NetworkInterface::new(
        seedbox_machine::definition::MacAddress::new([2, 0, 0, 0, 0, 9]).unwrap(),
        std::net::Ipv4Addr::new(192, 168, 4, 9),
        0,
    )
    .unwrap();
    let (arguments, network) = super::command_line("rdinit=/init", Some(&interface));
    assert_eq!(arguments, "rdinit=/init seedbox.ipv4=192.168.4.9/0");
    let mut machine = super::PVMachine::construct(
        Path::new("/not-spawned"),
        timed_guest(),
        b"initrd".to_vec(),
        arguments.clone(),
        None,
        network,
    )
    .unwrap();
    let snapshot = machine.capture().unwrap();
    let restored = super::PVMachine::from_snapshot(Path::new("/not-spawned"), &snapshot).unwrap();
    assert_eq!(restored.command_line, arguments);
    assert_eq!(restored.network, Some([2, 0, 0, 0, 0, 9]));
    assert_eq!(super::command_line("a", None), ("a".into(), None));
}

#[test]
fn kernel_argument_byte_limit_prevents_silent_linux_truncation() {
    assert!(super::boot::arguments(&"x".repeat(2047)).is_ok());
    assert!(super::boot::arguments(&"x".repeat(2048)).is_err());
    assert!(super::boot::arguments(&"é".repeat(1024)).is_err());
    // A base line keeps room for the realtime offset each boot appends, so
    // the longest accepted base still boots within the limit.
    let room = seedbox_machine::clock::REALTIME_OFFSET_ARGUMENT_BYTES;
    let longest = "x".repeat(2047 - room);
    assert!(super::boot::base_arguments(&longest).is_ok());
    assert!(super::boot::base_arguments(&format!("{longest}x")).is_err());
    assert!(super::boot::base_arguments("quiet seedbox.clock_offset_ns=0").is_err());
    for seed in 0..64 {
        let line = seedbox_machine::clock::boot_command_line(&longest, seed);
        assert!(super::boot::arguments(&line).is_ok());
    }
}

/// A copy of a whole capture whose PV page and RAM, expanded from run form,
/// `change` rewrites; the copy holds them in run form again.
fn rewrite_ram(
    snapshot: &Snapshot,
    change: impl FnOnce(&boot::RamLayout, &[u8], &[u8], &mut [u8]),
) -> Snapshot {
    use seedbox_machine::snapshot::pages::{Runs, UNIT};
    let whole = snapshot.image().unwrap();
    let mut input = &whole[..];
    let capture: Capture = protocol::receive(&mut input).unwrap().unwrap();
    let kernel = read_blob(&mut input).unwrap();
    let initrd = read_blob(&mut input).unwrap();
    let image_at = whole.len() - input.len();
    let image = read_blob(&mut input).unwrap();
    let rest = input;
    let mut body = image;
    worker::snapshot::Header::from_private(&mut body).unwrap();
    let header = &image[..image.len() - body.len()];
    let layout = boot::RamLayout::native(capture.memory_bytes).unwrap();
    let units = (16384 + capture.memory_bytes) / UNIT as u64;
    let runs = Runs::read_list(&mut &body[..], body.len() as u64, units).unwrap();
    let form = (runs.encoded_len() + runs.stored() * UNIT as u64) as usize;
    let mut raw = vec![0u8; units as usize * UNIT];
    runs.expand(&mut &body[runs.encoded_len() as usize..form], &mut raw)
        .unwrap();
    change(&layout, kernel, initrd, &mut raw);
    let mut changed = header.to_vec();
    changed.extend(seedbox_machine::test_support::pages::run_form(&raw));
    changed.extend_from_slice(&body[form..]);
    let mut bytes = whole[..image_at].to_vec();
    bytes.extend_from_slice(&(changed.len() as u64).to_le_bytes());
    bytes.extend(changed);
    bytes.extend_from_slice(rest);
    Snapshot {
        body: Body::Image(Arc::new(bytes)),
        aux: snapshot.aux.clone(),
        disk: snapshot.disk.clone(),
    }
}

/// Where `address` lies in a capture's PV page and RAM, as page runs cover them.
fn image_offset(layout: &boot::RamLayout, address: u64) -> usize {
    let mut at = 16384;
    for segment in &layout.segments {
        if segment.contains(&address) {
            return (at + address - segment.start) as usize;
        }
        at += segment.end - segment.start;
    }
    panic!("{address:#x} is not RAM")
}

#[test]
#[ignore = "requires a native PV hypervisor and SEEDBOX_PV_WORKER"]
fn native_restore_writes_zero_where_the_boot_loaded_and_recaptures_the_same_bytes() {
    let executable = std::env::var_os("SEEDBOX_PV_WORKER").expect("set SEEDBOX_PV_WORKER");
    let executable = Path::new(&executable);
    let clock = Arc::new(crate::clock::SimulationClock::new(0));
    let mut machine = PVMachine::new(
        executable,
        program(&[Op::Ready, Op::Idle]),
        vec![0x5a; 256 << 10],
        SeededRng::new(7),
        clock.clone(),
    )
    .unwrap();
    assert!(matches!(
        machine.run(&mut (), at(100)).unwrap(),
        StopReason::Blocked { .. }
    ));
    let captured = machine.snapshot().unwrap();
    drop(machine);
    // A restore, captured again before it runs, gives back the same bytes.
    let mut restored = PVMachine::from_snapshot(executable, &captured, clock.clone()).unwrap();
    assert_eq!(restored.snapshot().unwrap().image(), captured.image());
    drop(restored);
    // A guest can clear memory the boot loaded, such as its initrd. A restore
    // loads the initrd again before the saved pages, so those zero units must
    // be written, not skipped.
    let cleared = rewrite_ram(&captured, |layout, kernel, initrd, raw| {
        let (_, address) = boot::layout_for(layout, kernel, initrd.len() as u64).unwrap();
        let start = image_offset(layout, address);
        raw[start..start + initrd.len()].fill(0);
    });
    assert_ne!(cleared.image(), captured.image());
    let mut restored = PVMachine::from_snapshot(executable, &cleared, clock).unwrap();
    assert_eq!(restored.snapshot().unwrap().image(), cleared.image());
}
