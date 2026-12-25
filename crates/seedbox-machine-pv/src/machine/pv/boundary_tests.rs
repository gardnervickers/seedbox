//! Boot the PV kernels directly and compare witnesses after restore and fresh boots.
use super::*;
use seedbox_machine::{
    clock::SimulationClock,
    machine::{BlockCoverage, ExecutionEvidence, StateEvidence},
    rng::SeededRng,
    test_support::{stop_scenario, test_environment::Environment},
};
use seedbox_test_time::HangGuard;
use std::time::Duration;

/// ARM64 KVM cannot snapshot a machine, so there a run is compared only with
/// another fresh boot.
const SNAPSHOTS: bool = !cfg!(all(target_os = "linux", target_arch = "aarch64"));

fn boot(initrd: Vec<u8>) -> PVMachine {
    boot_with_args(initrd, TEST_COMMAND_LINE.into())
}

fn boot_with_args(initrd: Vec<u8>, args: String) -> PVMachine {
    // KASAN's shadow and quarantine take most of a 128 MiB guest. One that
    // runs out retries its allocations without the clock advancing.
    let debug = std::env::var_os("SEEDBOX_BOUNDARY_DEBUG").is_some();
    let memory = if debug { 256 << 20 } else { 128 << 20 };
    let mut vm = PVMachine::construct_with_memory(
        &guest::input("SEEDBOX_PV_WORKER"),
        fs::read(guest::input("SEEDBOX_BOUNDARY_KERNEL")).unwrap(),
        initrd,
        args,
        None,
        None,
        memory,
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

/// What one run of a fixture ended with. Deliberately neither `Debug` nor
/// `PartialEq`: a whole state's page hashes are hundreds of kilobytes, so a
/// comparison names the fields it compares and reports the rest through
/// [`look`].
struct Outcome {
    reached: Timestamp,
    execution: ExecutionEvidence,
    state: StateEvidence,
    output: String,
    /// What the guest reported running, if the machine recorded it.
    coverage: Option<BlockCoverage>,
}

/// One capture as the shared stop scenario's difference report reads it, so a
/// full-state mismatch names the evidence parts and the guest physical pages
/// that differ instead of two combined digests.
fn look(outcome: &Outcome) -> stop_scenario::Look {
    stop_scenario::Look {
        at: outcome.reached.as_nanos(),
        console: outcome.output.clone().into_bytes(),
        witness: Some(outcome.execution.clone()),
        state: Some(outcome.state.clone()),
    }
}

/// A snapshot where the host can take one, when it was due, the RNG there and
/// the coverage before it.
type Checkpoint = (Option<Snapshot>, u64, SeededRng, Option<BlockCoverage>);

/// The blocks and modules of both parts of a run, in one order.
fn joined(first: Option<BlockCoverage>, rest: Option<BlockCoverage>) -> Option<BlockCoverage> {
    let mut all = first?;
    all.merge(rest?);
    all.modules.sort_by_key(|module| module.hash);
    all.blocks.sort();
    Some(all)
}

fn run(vm: PVMachine, mut now: u64, rng: SeededRng, save: bool) -> (Outcome, Option<Checkpoint>) {
    let clock = Arc::new(SimulationClock::new(now));
    let mut env = Environment::configured(vm, rng, clock.clone());
    let mut snapshot = None;
    // Looked at only between runs. A guest that never leaves one is failed by
    // the HVF worker's stall guard; a KVM guest is not.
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
                && !console.contains("DYNAMIC FAIL")
                && !console.contains("pv-translator:")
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
        if save
            && snapshot.is_none()
            && (console.contains("BOUNDARY READY") || console.contains("DYNAMIC READY"))
        {
            assert!(!console.contains("BOUNDARY CHARGED"));
            assert!(!console.contains("DYNAMIC HOT"));
            let before = PVMachine::take_coverage(&mut env).unwrap();
            let taken = SNAPSHOTS.then(|| env.snapshot().unwrap());
            snapshot = Some((taken, now, env.rng.clone(), before));
        }
    };
    let console = String::from_utf8_lossy(&env.console);
    eprintln!("{console}");
    let output = console
        .lines()
        .filter(|line| {
            (line.starts_with("BOUNDARY ") || line.starts_with("DYNAMIC "))
                && !line.ends_with("READY")
        })
        .collect::<Vec<_>>()
        .join("\n");
    let execution = PVMachine::execution_evidence(&mut env).unwrap().unwrap();
    let state = PVMachine::state_evidence(&mut env).unwrap().unwrap();
    let rest = PVMachine::take_coverage(&mut env).unwrap();
    let before = match &snapshot {
        Some((.., before)) => before.clone(),
        None => rest.as_ref().map(|_| BlockCoverage::default()),
    };
    (
        Outcome {
            reached,
            execution,
            state,
            output,
            coverage: joined(before, rest),
        },
        snapshot,
    )
}

#[cfg(target_arch = "aarch64")]
#[test]
#[ignore = "requires the ARM64 boundary experiment kernel, static init and signed PV worker"]
fn arm64_kernel_boundary() {
    let initrd = guest::initrd_program(
        &fs::read(guest::input("SEEDBOX_BOUNDARY_INIT")).unwrap(),
        &[(
            "template",
            0o644,
            &fs::read(guest::input("SEEDBOX_BOUNDARY_TEMPLATE")).unwrap(),
        )],
    );
    let result = replay(initrd, 15_416);
    assert_eq!(
        result.output,
        "BOUNDARY CHARGED\nBOUNDARY RECOVERED\nBOUNDARY ROWS\nBOUNDARY DECODED\nBOUNDARY RSEQ\nBOUNDARY EINTR\nBOUNDARY RESTARTED\nBOUNDARY PASS"
    );
}

fn dynamic(app: &str, period: u32, capacity: u32) -> Vec<u8> {
    let dir = guest::input("SEEDBOX_DYNAMIC_ASSETS");
    let settings = [period.to_le_bytes(), capacity.to_le_bytes()].concat();
    let program = fs::read(dir.join(app)).unwrap();
    let mut files = vec![
        ("app", 0o755, program.as_slice()),
        ("settings", 0o644, settings.as_slice()),
    ];
    // Independent boot files with no open writers at startup. Each
    // contains the same two instructions, MOV W0,#37 and RET.
    let code = [0x5280_04a0_u32, 0xd65f_03c0].map(u32::to_le_bytes);
    if cfg!(target_arch = "aarch64") && app == "mappings" {
        for file in ["library", "truncated", "private", "shared"] {
            files.push((file, 0o644, code.as_flattened()));
        }
    } else if app == "transitions" {
        files.push(("execute-only", 0o111, program.as_slice()));
    }
    guest::initrd_program(&fs::read(dir.join("supervisor")).unwrap(), &files)
}

#[cfg(target_arch = "aarch64")]
#[test]
#[ignore = "requires the ARM64 dynamic test kernel, guest programs and signed PV worker"]
fn arm64_dynamic_cache() {
    let result = replay(dynamic("app", 1, 8), 4096);
    assert_eq!(
        result.output,
        "DYNAMIC HOT\nDYNAMIC PRIVATE\nDYNAMIC SIMD\nDYNAMIC PASS"
    );
}

#[cfg(target_arch = "aarch64")]
#[test]
#[ignore = "requires the ARM64 translator, charge fixture and signed PV worker"]
fn arm64_dynamic_charges_survive_cache_turnover_and_physical_splits() {
    for (capacity, expected) in [(1, "COLD"), (0, "WARM")] {
        let vm = boot(dynamic("charges", 98, capacity));
        let (result, _) = run(vm, 0, SeededRng::new(17), false);
        assert_eq!(result.output, format!("DYNAMIC {expected}\nDYNAMIC PASS"));
    }
}

#[cfg(target_arch = "aarch64")]
#[test]
#[ignore = "requires the ARM64 translator, exclusive fixtures and signed PV worker"]
fn arm64_dynamic_exclusives() {
    for name in [
        "epoch",
        "overlap",
        "consume",
        "discard",
        "fault",
        "fault-pair",
    ] {
        for period in [1, 97] {
            eprintln!("exclusive {name} period={period}");
            let vm = boot(dynamic(name, period, 8));
            let (result, _) = run(vm, 0, SeededRng::new(17), false);
            assert_eq!(result.output, "DYNAMIC PASS");
        }
    }
}

#[test]
#[ignore = "requires a translator kernel, transition fixtures and native PV worker"]
fn dynamic_transitions() {
    for period in [0, 1, 97] {
        eprintln!("transitions period={period}");
        let vm = boot(dynamic("transitions", period, 0));
        let (result, _) = run(vm, 0, SeededRng::new(17), false);
        assert_eq!(result.output, "DYNAMIC TRANSITIONS\nDYNAMIC PASS");
    }
}

/// Shapes the register fixture checks: 65 per ARM64 reserved register plus
/// its thread and signal cases, and the AMD64 analogue's own set. A shape set
/// that silently stops running changes this line.
#[cfg(target_arch = "aarch64")]
const REGISTER_CHECKS: u32 = 197;
#[cfg(target_arch = "x86_64")]
const REGISTER_CHECKS: u32 = 17;

/// A floor on the charges the fixture's metered work takes at period one,
/// read off the fixture's own loop sizes rather than measured: the restore
/// checkpoint has to land before nearly all of them. Each ARM64 reserved
/// register has two 20000-iteration loops of its own. The AMD64 half has no
/// loop that long: its two shape threads each run 64 rounds of an indirect
/// jump and call through all fifteen general registers, four blocks apiece,
/// and of a red-zone fill and compare over sixteen words, one and two blocks
/// an iteration, which is 13824 logical blocks before the rounds' remaining
/// transfers, the main thread's own shapes and libc.
#[cfg(target_arch = "aarch64")]
const REGISTER_CHARGES: u64 = 60_000;
#[cfg(target_arch = "x86_64")]
const REGISTER_CHARGES: u64 = 10_000;

#[test]
#[ignore = "requires a translator kernel, register fixtures and native PV worker"]
fn dynamic_reserved_registers() {
    let expected = format!("DYNAMIC REGISTERS {REGISTER_CHECKS} checks\nDYNAMIC PASS");
    let registers = |period| {
        eprintln!("registers period={period}");
        let vm = boot(dynamic("registers", period, 0));
        run(vm, 0, SeededRng::new(17), false).0.output
    };
    // Period zero execs the same binary untranslated in the same guest: the
    // differential oracle for every shape the fixture checks. The fixture's
    // own counter oracle refuses a translated run that was never armed.
    assert_eq!(registers(0), expected);
    assert_eq!(registers(97), expected);
    // Period one charges every logical block, so the metered work spans stop
    // intervals. Compare a restored checkpoint and another fresh boot.
    assert_eq!(
        replay(dynamic("registers", 1, 0), REGISTER_CHARGES).output,
        expected
    );
}

/// What the restart fixture reports: for each kind of handler, one letter per
/// interrupted call in the fixture's order, E where Linux returns EINTR and R
/// where it restarts the call. The letters are Linux ABI facts (signal(7)) and
/// the same on both architectures. The last line counts the fixture's checks.
const RESTART_REPORT: &str = "DYNAMIC RESTART EINTR EEEEEEEE
DYNAMIC RESTART RESTART RREEREEE
DYNAMIC RESTART NESTED RREEREEE
DYNAMIC RESTART 142 checks";

#[test]
#[ignore = "requires a translator kernel, restart fixtures and native PV worker"]
fn dynamic_syscall_restart() {
    let expected = format!("{RESTART_REPORT}\nDYNAMIC PASS");
    let restart = |period| {
        eprintln!("restart period={period}");
        let vm = boot(dynamic("restart", period, 0));
        run(vm, 0, SeededRng::new(17), false).0.output
    };
    // Period zero execs the same binary untranslated in the same guest, so
    // every frame, every result and the whole table come from Linux alone.
    assert_eq!(restart(0), expected);
    assert_eq!(restart(97), expected);
    // Period one charges every logical block, so an interrupted call and its
    // restart can fall on either side of a metering barrier. Compare a
    // restored checkpoint and another fresh boot. The floor puts that
    // checkpoint well before the end: this guest runs for about 190 ms of its
    // own time on ARM64, and the floor asks for 40 ms after the checkpoint.
    assert_eq!(replay(dynamic("restart", 1, 0), 40_000).output, expected);
}

/// Checks the signal fixture makes: seven frame shapes with and without an
/// alternate stack, where the timer's expiries landed in each, three rewrite
/// modes with two checks each, nine nesting invariants and the siglongjmp
/// loop. Both architectures make the same ones, and a group that silently
/// stops running changes this line.
const SIGNAL_CHECKS: u32 = 32;

#[test]
#[ignore = "requires a translator kernel, signal fixtures and native PV worker"]
fn dynamic_signal_frames_rewrites_and_nesting() {
    let expected = format!("DYNAMIC SIGNALS {SIGNAL_CHECKS} checks\nDYNAMIC PASS");
    let signals = |period| {
        eprintln!("signals period={period}");
        let vm = boot(dynamic("signals", period, 0));
        run(vm, 0, SeededRng::new(17), false).0.output
    };
    // Period zero execs the same binary untranslated in the same guest, so
    // the frames the fixture expects are the ones Linux builds by itself.
    assert_eq!(signals(0), expected);
    assert_eq!(signals(97), expected);
    // Period one charges every logical block, so nesting and the signal
    // sender span stop intervals. Compare a restored checkpoint and another
    // fresh boot. The floor is read off the fixture's structure: 2200 nested
    // deliveries, each at least ten logical blocks between its system calls,
    // branches and returns.
    assert_eq!(replay(dynamic("signals", 1, 0), 20_000).output, expected);
}

/// Checks the clone fixture makes: seven on tasks that share a cache and on
/// what their exits leave, and nine on refused creations.
const CLONE_CHECKS: u32 = 16;

#[test]
#[ignore = "requires a translator kernel, clone fixtures and native PV worker"]
fn dynamic_clones_share_or_rebuild_the_cache() {
    let expected = format!("DYNAMIC CLONES {CLONE_CHECKS} checks\nDYNAMIC PASS");
    let clones = |period| {
        eprintln!("clones period={period}");
        let vm = boot(dynamic("clones", period, 0));
        run(vm, 0, SeededRng::new(17), false).0.output
    };
    // Period zero execs the same binary untranslated in the same guest, so
    // Linux alone decides which creations are refused and with what error.
    assert_eq!(clones(0), expected);
    assert_eq!(clones(97), expected);
    // Period one charges every logical block. Compare a restored checkpoint
    // and another fresh boot. The floor is read off the fixture's structure:
    // five times it rewrites and calls a function a hundred times, at least
    // three blocks a round, and it makes 258 refused calls.
    assert_eq!(replay(dynamic("clones", 1, 0), 1_500).output, expected);
}

/// Checks the exec fixture makes: five exec shapes, the queued signals, exit
/// while threads are being created, and the seccomp SIGSYS.
const EXEC_CHECKS: u32 = 8;

#[test]
#[ignore = "requires a translator kernel, exec fixtures and native PV worker"]
fn dynamic_exec_starts_a_new_cache() {
    let expected = format!("DYNAMIC EXEC {EXEC_CHECKS} checks\nDYNAMIC PASS");
    let exec = |period| {
        eprintln!("exec period={period}");
        let vm = boot(dynamic("exec", period, 0));
        run(vm, 0, SeededRng::new(17), false).0.output
    };
    // Period zero execs the same binary untranslated in the same guest, so
    // the frames and the seccomp report the fixture expects are Linux's own.
    assert_eq!(exec(0), expected);
    assert_eq!(exec(97), expected);
    // Period one charges every logical block. Compare a restored checkpoint
    // and another fresh boot. The floor is read off the fixture's structure:
    // before each of six execs it rewrites and calls a function a thousand
    // times, at least three blocks a round.
    assert_eq!(replay(dynamic("exec", 1, 0), 18_000).output, expected);
}

/// Coverage is the same from a restore and from another fresh boot, down to
/// when each block was compiled, and recording it moves nothing in the run.
#[cfg(target_arch = "aarch64")]
#[test]
#[ignore = "requires a translator kernel, exec fixtures and native PV worker"]
fn arm64_coverage_is_replayed_and_changes_nothing() {
    let initrd = dynamic("exec", 1, 0);
    let recorded = replay_as(
        18_000,
        || {
            let mut vm = boot(initrd.clone());
            vm.record_coverage().unwrap();
            vm
        },
        |vm| vm.record_coverage().unwrap(),
    );
    let coverage = recorded.coverage.as_ref().unwrap();
    let app = coverage
        .modules
        .iter()
        .find(|module| module.name == "app" && module.exec_file)
        .expect("the fixture's own file");
    let (first, last) = coverage
        .blocks
        .iter()
        .filter(|block| block.module_hash == app.hash && block.in_exec_file())
        .fold((u64::MAX, 0), |(first, last), block| {
            (first.min(block.at_ns), last.max(block.at_ns))
        });
    assert!(first < last && last <= recorded.reached.as_nanos());

    let (plain, _) = run(boot(initrd), 0, SeededRng::new(17), false);
    assert!(plain.coverage.is_none());
    assert_eq!(
        (plain.reached, &plain.execution, &plain.output),
        (recorded.reached, &recorded.execution, &recorded.output)
    );
}

/// Checks the publication fixture makes: nine on code that one writer and one
/// executor take turns on, and two on code that other threads are running.
const PUBLISH_CHECKS: u32 = 11;

#[test]
#[ignore = "requires a translator kernel, publication fixtures and native PV worker"]
fn dynamic_republished_code() {
    let expected = format!("DYNAMIC PUBLISH {PUBLISH_CHECKS} checks\nDYNAMIC PASS");
    let publish = |period| {
        eprintln!("publish period={period}");
        let vm = boot(dynamic("publish", period, 0));
        run(vm, 0, SeededRng::new(17), false).0.output
    };
    // Period zero execs the same binary untranslated in the same guest. The
    // others move the charges, and with them the points where a thread can
    // lose the processor between a publication and the next call.
    for period in [0, 2, 97, u32::MAX] {
        assert_eq!(publish(period), expected, "period {period}");
    }
    // Period one charges every logical block. Compare a restored checkpoint
    // and another fresh boot. The floor is read off the fixture's structure:
    // five times it publishes 1024 functions, at least three blocks each for
    // the call, the function and its return.
    assert_eq!(replay(dynamic("publish", 1, 0), 15_000).output, expected);
}

/// Processes the reap fixture reaps, one check each.
const REAP_CHECKS: u32 = 64;

/// A reaper that has to wait for the last thread of the process to finish
/// freeing its /proc entries. Where it does not sleep for that, the guest
/// spins with its clock stopped.
#[test]
#[ignore = "requires a translator kernel, reap fixtures and native PV worker"]
fn dynamic_reap_waits_for_an_exiting_thread() {
    let expected = format!("DYNAMIC REAP {REAP_CHECKS} checks\nDYNAMIC PASS");
    let reap = |period| {
        eprintln!("reap period={period}");
        let vm = boot(dynamic("reap", period, 0));
        run(vm, 0, SeededRng::new(17), false).0.output
    };
    assert_eq!(reap(0), expected);
    assert_eq!(reap(97), expected);
    // Compare a restored checkpoint and another fresh boot. The floor is read
    // off the fixture's structure: each round makes at least twenty calls.
    assert_eq!(replay(dynamic("reap", 1, 0), 1_280).output, expected);
}

/// Checks the fault fixture makes: four rounds of three ways an entry the
/// processor has used becomes writable.
const FAULT_CHECKS: u32 = 12;

/// Linux counts minor faults in guest RAM, so a processor that faults on a
/// translation Linux has already replaced would change a run's final state.
#[test]
#[ignore = "requires a translator kernel, fault fixtures and native PV worker"]
fn dynamic_takes_only_the_faults_its_page_tables_require() {
    let expected = format!("DYNAMIC FAULTS {FAULT_CHECKS} checks\nDYNAMIC PASS");
    let faults = |period| {
        eprintln!("faults period={period}");
        let vm = boot(dynamic("faults", period, 0));
        run(vm, 0, SeededRng::new(17), false).0.output
    };
    assert_eq!(faults(0), expected);
    assert_eq!(faults(97), expected);
    // Compare a restored checkpoint and another fresh boot. The floor is read
    // off the fixture's structure: twelve measured rounds write 64 pages.
    assert_eq!(replay(dynamic("faults", 1, 0), 768).output, expected);
}

/// Checks the io_uring fixture makes: four on its polling thread and two on
/// requests that a worker is still running.
const URING_CHECKS: u32 = 6;

/// io_uring's kernel threads where Linux lets them wait by looping. As above,
/// the guest hangs where one of them does not sleep.
#[test]
#[ignore = "requires a translator kernel, io_uring fixtures and native PV worker"]
fn dynamic_uring_threads_sleep() {
    let expected = format!("DYNAMIC URING {URING_CHECKS} checks\nDYNAMIC PASS");
    let uring = |period| {
        eprintln!("uring period={period}");
        let vm = boot(dynamic("uring", period, 0));
        run(vm, 0, SeededRng::new(17), false).0.output
    };
    assert_eq!(uring(0), expected);
    assert_eq!(uring(97), expected);
    // Compare a restored checkpoint and another fresh boot. The floor is read
    // off the fixture's structure: eight rounds of six cases, at least 16 calls
    // each.
    assert_eq!(replay(dynamic("uring", 1, 0), 768).output, expected);
}

/// Threads the writers fixture runs, one check each.
const WRITERS_CHECKS: u32 = 3;

/// Writers that ask for a lock promised to a thread that is not running. If
/// they spin for it without a charge, the guest's clock stops.
#[test]
#[ignore = "requires a translator kernel, writers fixtures and native PV worker"]
fn dynamic_writers_wait_for_a_lock_handed_to_another_thread() {
    let expected = format!("DYNAMIC WRITERS {WRITERS_CHECKS} checks\nDYNAMIC PASS");
    let writers = |period| {
        eprintln!("writers period={period}");
        let vm = boot(dynamic("writers", period, 0));
        run(vm, 0, SeededRng::new(17), false).0.output
    };
    assert_eq!(writers(0), expected);
    assert_eq!(writers(97), expected);
    // Compare a restored checkpoint and another fresh boot. The floor is the
    // fixture's 60000 writes.
    assert_eq!(replay(dynamic("writers", 1, 0), 60_000).output, expected);
}

#[cfg(target_arch = "aarch64")]
#[test]
#[ignore = "requires the ARM64 translator, libc fixtures and signed PV worker"]
fn arm64_dynamic_publication() {
    for (name, periods) in [
        ("mappings", &[0, 1, 2, 32, 97, 10_000, u32::MAX][..]),
        ("jit-pages", &[1, 97][..]),
    ] {
        for &period in periods {
            eprintln!("publication {name} period={period}");
            let vm = boot(dynamic(name, period, 0));
            let (result, _) = run(vm, 0, SeededRng::new(17), false);
            assert!(result.output.ends_with("DYNAMIC PASS"));
            if name == "mappings" {
                assert!(result.output.starts_with("DYNAMIC MAPPINGS"));
                // The ordinary test kernel defaults to tmpfs. Repeat on the
                // ramfs root used by application images with the same input.
                assert!(result.output.contains("DYNAMIC TMPFS"));
                let vm = boot_with_args(
                    dynamic(name, period, 0),
                    format!("{TEST_COMMAND_LINE} rootfstype=ramfs"),
                );
                let (result, _) = run(vm, 0, SeededRng::new(17), false);
                assert_eq!(
                    result.output,
                    "DYNAMIC MAPPINGS\nDYNAMIC RAMFS\nDYNAMIC PASS"
                );
            }
        }
    }
}

/// A guest that branches to itself, with no exit and no charge. The run fails
/// after 20 s of the worker's CPU time, and says where the guest was.
#[cfg(target_os = "macos")]
#[test]
#[ignore = "requires a signed native PV worker"]
fn a_guest_that_stops_its_clock_fails_the_run() {
    use super::test_image::{program, Op};
    let vm = PVMachine::from_boot_inputs(
        &guest::input("SEEDBOX_PV_WORKER"),
        program(&[Op::Ready, Op::Spin]),
        b"initrd".to_vec(),
    )
    .unwrap();
    let clock = Arc::new(SimulationClock::new(0));
    let mut env = Environment::configured(vm, SeededRng::new(17), clock);
    let error = env
        .run(&mut (), Timestamp::from_nanos(1_000_000))
        .unwrap_err()
        .to_string();
    eprintln!("{error}");
    assert!(
        error.contains("PV guest stopped advancing its clock: ") && error.contains(" at EL1 pc 0x"),
        "{error}"
    );
}

fn replay(initrd: Vec<u8>, charges: u64) -> Outcome {
    replay_as(charges, || boot(initrd.clone()), |_| ())
}

/// [`replay`] of machines from `boot`, with `resume` called on each restored
/// one before it runs.
fn replay_as(
    charges: u64,
    boot: impl Fn() -> PVMachine,
    resume: impl Fn(&mut PVMachine),
) -> Outcome {
    let mut initial = boot();
    if RETAINS {
        initial.retain_snapshots(Retention {
            limit_bytes: u64::MAX,
            verify: true,
        });
    }
    let (reference, saved) = run(initial, 0, SeededRng::new(17), true);
    let (snapshot, now, rng, before) = saved.expect("capture in the metered loop");
    // At most one stop interval of the metered work can have completed.
    assert!(reference.reached.as_nanos() - now >= charges * priced_syscall_ns(1000) - 500_000);
    // Which legs differ in full state is itself evidence, so every leg runs
    // and they are reported together: a restore that loses something shows up
    // in the restored legs alone, while a stop interval that changes what the
    // machine keeps shows up in the fresh boot as well.
    let mut differences = Vec::new();
    let mut check = |leg: &str, other: Outcome| {
        // Exact architectural determinism: reached, witness and output.
        assert_eq!(
            (reference.reached, &reference.execution, &reference.output),
            (other.reached, &other.execution, &other.output),
            "{leg}"
        );
        assert!(reference.coverage == other.coverage, "{leg}: coverage");
        // KASAN/lockdep debug kernels can record different kernel-internal
        // timestamps in RAM across different BoundaryReached intervals, so
        // only the comparison above applies to them.
        if std::env::var_os("SEEDBOX_BOUNDARY_DEBUG").is_none() && reference.state != other.state {
            differences.push(format!(
                "{leg} is {} against the reference's {}:\n{}",
                other.state.digest,
                reference.state.digest,
                stop_scenario::differences(&look(&reference), &look(&other))
            ));
        }
    };
    if let Some(snapshot) = snapshot {
        let restore = || {
            let mut vm =
                PVMachine::from_snapshot(&guest::input("SEEDBOX_PV_WORKER"), &snapshot).unwrap();
            resume(&mut vm);
            vm
        };
        let restored = |vm, rng| {
            let (mut outcome, _) = run(vm, now, rng, false);
            outcome.coverage = joined(before.clone(), outcome.coverage);
            outcome
        };
        let branch = restore();
        if RETAINS {
            assert!(
                matches!(branch.restored(), Some(Restored::Rewound { pages }) if pages > 0),
                "expected in-place rewind on retaining backend, got {:?}",
                branch.restored()
            );
        }
        check("the restored branch", restored(branch, rng.clone()));
        if RETAINS {
            // Rewind a second time in the same parked worker to verify repeated reuse.
            let second = restore();
            assert!(matches!(second.restored(), Some(Restored::Rewound { .. })));
            check("the second rewind", restored(second, rng));
        }
    }
    check("a fresh boot", run(boot(), 0, SeededRng::new(17), false).0);
    assert!(
        differences.is_empty(),
        "full state differs:\n{}",
        differences.join("\n")
    );
    eprintln!(
        "boundary reached={}ns witness={} full_state={}",
        reference.reached.as_nanos(),
        reference.execution.witness,
        reference.state.digest
    );
    reference
}

#[cfg(target_arch = "x86_64")]
#[test]
#[ignore = "requires the AMD64 translator kernel, fixtures and KVM worker"]
fn amd64_restores_mid_loop_with_independent_entropy_streams() {
    // The larger period exercises linked entries between payments. Even
    // at seven blocks per charge the loop spans a complete stop interval.
    for period in [1, 7] {
        let initrd = dynamic("replay", period, 0);
        let reference = replay(initrd.clone(), 4096 / u64::from(period));
        assert!(reference
            .output
            .starts_with("DYNAMIC HOT\nDYNAMIC ENTROPY "));
        assert!(reference.output.ends_with("DYNAMIC PASS"));

        let (other, _) = run(boot(initrd), 0, SeededRng::new(18), false);
        assert!(other.output.starts_with("DYNAMIC HOT\nDYNAMIC ENTROPY "));
        assert!(other.output.ends_with("DYNAMIC PASS"));
        assert_ne!(reference.output, other.output);
    }
}

#[cfg(target_arch = "x86_64")]
#[test]
#[ignore = "requires the AMD64 translator kernel, fixtures and KVM worker"]
fn amd64_charges_logical_blocks_across_page_splits_and_evictions() {
    for period in [1, 97, u32::MAX] {
        for (capacity, expected) in [(1, "COLD"), (0, "WARM")] {
            let vm = boot(dynamic("charges", period, capacity));
            let (result, _) = run(vm, 0, SeededRng::new(17), false);
            assert_eq!(
                result.output,
                format!("DYNAMIC CHARGES 202 {expected}\nDYNAMIC PASS")
            );
        }
    }
}

#[cfg(target_arch = "x86_64")]
#[test]
#[ignore = "requires the AMD64 translator kernel, fixtures and KVM worker"]
fn amd64_publication_and_instruction_fetch_exceptions() {
    for period in [0, 1, 97] {
        let vm = boot(dynamic("memory", period, 0));
        let (result, _) = run(vm, 0, SeededRng::new(17), false);
        assert_eq!(result.output, "DYNAMIC MEMORY\nDYNAMIC PASS");
    }
}

#[cfg(target_arch = "x86_64")]
#[test]
#[ignore = "requires the AMD64 translator kernel, fixtures and KVM worker"]
fn amd64_architectural_state_at_transfers_and_partial_string_faults() {
    let instructions = |period| {
        let vm = boot(dynamic("instructions", period, 0));
        run(vm, 0, SeededRng::new(17), false).0.output
    };
    let native = instructions(0);
    assert!(native.starts_with("DYNAMIC INSTRUCTIONS ") && native.ends_with("\nDYNAMIC PASS"));
    // The guest is offered no XOP, LWP, FMA4, TBM or RTM, whichever processor
    // runs it. Only the translated legs below hold those encodings to #UD:
    // untranslated they are whatever this processor does with them, which a
    // guest CPUID cannot change. VEX-encoded FMA4 is copied, so its line is
    // only compared between runs.
    assert!(native.contains("\nDYNAMIC ABSENT 0 0\n"), "{native}");
    assert!(native.contains("\nDYNAMIC VEX fma4 "), "{native}");
    // A compatibility-mode or fast system call is copied, so it must fault
    // exactly as it does without translation. The untranslated run decides
    // which signal that is; only "it faulted" is assumed here.
    let copied: Vec<&str> = native
        .lines()
        .filter(|line| line.starts_with("DYNAMIC COPIED "))
        .collect();
    assert_eq!(copied.len(), 4, "{native}");
    for line in copied {
        let signal = line.split_whitespace().nth(3).unwrap();
        assert_ne!(signal, "0", "{line}");
    }
    for period in [1, 97] {
        assert_eq!(instructions(period), native, "period {period}");
    }
}

#[cfg(target_arch = "x86_64")]
#[test]
#[ignore = "requires the AMD64 translator kernel, fixtures and KVM worker"]
fn amd64_rseq_and_interrupted_syscall_frames() {
    for period in [0, 1, 97] {
        eprintln!("rseq period={period}");
        let vm = boot(dynamic("rseq", period, 0));
        let (result, _) = run(vm, 0, SeededRng::new(17), false);
        assert_eq!(result.output, "DYNAMIC RSEQ\nDYNAMIC PASS");
    }
}
