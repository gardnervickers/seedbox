//! Boots the test-only ARM64 kernel directly, without an application runtime.
use super::*;
use seedbox_machine::{
    clock::SimulationClock, machine::ExecutionEvidence, rng::SeededRng,
    test_support::test_environment::Environment,
};
use seedbox_test_time::HangGuard;
use std::time::Duration;

fn boot() -> PVMachine {
    let mut vm = PVMachine::from_boot_inputs(
        &guest::input("SEEDBOX_PV_WORKER"),
        fs::read(guest::input("SEEDBOX_BOUNDARY_KERNEL")).unwrap(),
        guest::initrd_program(
            &fs::read(guest::input("SEEDBOX_BOUNDARY_INIT")).unwrap(),
            &[(
                "template",
                &fs::read(guest::input("SEEDBOX_BOUNDARY_TEMPLATE")).unwrap(),
            )],
        ),
    )
    .unwrap();
    vm.configure_policy(
        "boundary",
        &BackendPolicy {
            seed: 42,
            timer_jitter_ns: 0,
            stop_tolerance_ns: 0,
            torn_writes: false,
            full_state: true,
            seeded_pv_speed: false,
            boot_end_evidence: true,
            controller: None,
        },
    )
    .unwrap();
    vm
}

#[derive(Debug, PartialEq)]
struct Outcome {
    reached: Timestamp,
    execution: ExecutionEvidence,
    state: String,
    output: String,
}

type Checkpoint = (Snapshot, u64, SeededRng);

fn run(vm: PVMachine, mut now: u64, rng: SeededRng, save: bool) -> (Outcome, Option<Checkpoint>) {
    let clock = Arc::new(SimulationClock::new(now));
    let mut env = Environment::configured(vm, rng, clock.clone());
    let mut snapshot = None;
    let guard = HangGuard::new("boundary probe", Duration::from_secs(120));
    let reached = loop {
        guard.remaining().unwrap();
        // Change the stop interval on both validation runs. In particular, a
        // barrier can land partway through an individual 1000 ns charge.
        let upto = now + if save { 500_000 } else { 731_009 };
        let stop = env.run(&mut (), Timestamp::from_nanos(upto)).unwrap();
        let console = String::from_utf8_lossy(&env.console);
        assert!(
            upto < 5_000_000_000
                && !console.contains("BOUNDARY FAIL")
                && !console.contains("BOUNDARY BOOT ERROR"),
            "{stop:?}: {console}"
        );
        now = match stop {
            StopReason::BoundaryReached => upto,
            StopReason::Blocked {
                deadline: Some(t), ..
            } => t.as_nanos(),
            StopReason::Exited {
                reason: ExitReason::Shutdown,
                reached,
            } => break reached,
            _ => panic!("{stop:?}: {console}"),
        };
        clock.set(now);
        if save && snapshot.is_none() && console.contains("BOUNDARY READY") {
            assert!(!console.contains("BOUNDARY CHARGED"));
            snapshot = Some((env.snapshot().unwrap(), now, env.rng.clone()));
        }
    };
    let console = String::from_utf8_lossy(&env.console);
    eprintln!("{console}");
    let output = console
        .lines()
        .filter(|line| line.starts_with("BOUNDARY ") && !line.ends_with("READY"))
        .collect::<Vec<_>>()
        .join("\n");
    assert_eq!(
        output,
        "BOUNDARY CHARGED\nBOUNDARY RECOVERED\nBOUNDARY ROWS\nBOUNDARY DECODED\nBOUNDARY RSEQ\nBOUNDARY EINTR\nBOUNDARY RESTARTED\nBOUNDARY PASS"
    );
    let execution = PVMachine::execution_evidence(&mut env).unwrap().unwrap();
    let state = PVMachine::state_evidence(&mut env).unwrap().unwrap().digest;
    (
        Outcome {
            reached,
            execution,
            state,
            output,
        },
        snapshot,
    )
}

#[test]
#[ignore = "requires the ARM64 boundary experiment kernel, static init and signed PV worker"]
fn arm64_kernel_boundary() {
    let (reference, saved) = run(boot(), 0, SeededRng::new(17), true);
    let (snapshot, now, rng) = saved.expect("capture in the metered loop");
    // READY is followed by 15,416 progress events. At the first 500 us
    // barrier, at most that much of the metered work can have completed.
    assert!(reference.reached.as_nanos() - now >= 15_416 * priced_syscall_ns(1000) - 500_000);
    let branch = PVMachine::from_snapshot(&guest::input("SEEDBOX_PV_WORKER"), &snapshot).unwrap();
    assert_eq!(reference, run(branch, now, rng, false).0);
    assert_eq!(reference, run(boot(), 0, SeededRng::new(17), false).0);
    eprintln!(
        "boundary reached={}ns witness={} full_state={}",
        reference.reached.as_nanos(),
        reference.execution.witness,
        reference.state
    );
}
