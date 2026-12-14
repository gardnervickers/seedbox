#![cfg(seedbox_pv)]
//! Public factory activation, CPU charging and application-state preservation.
use seedbox_machine::test_support::TEST_EPOCH_SECONDS;
use seedbox_machine::{
    clock::Clock,
    definition::{FilesystemArchive, Launch, MachineDefinition, PreparedApplication, Resources},
    execution::ExecutionConfig,
    machine::{Machine, RunContext, StopReason, Timestamp},
    pv::{Inbox, Outbox, Response, Stream},
    rng::RngStream,
};
use seedbox_machine_pv::machine::pv::Factory;
use seedbox_test_time::{GuestProgress, HangGuard};
use std::{collections::VecDeque, fs, path::PathBuf, time::Duration};
struct TestClock(u64);
impl Clock for TestClock {
    fn now(&self) -> u64 {
        self.0
    }
}
struct TestRng;
impl RngStream for TestRng {
    fn fill_bytes(&mut self, bytes: &mut [u8]) {
        bytes.fill(0);
    }
}
fn input(name: &str) -> PathBuf {
    std::env::var_os(name).expect(name).into()
}
fn run_fixture(factory: &mut Factory, argument: String, block_bound: u64, factor: u32) -> String {
    let binary = fs::read(input("SEEDBOX_PV_PROGRESS_FIXTURE")).unwrap();
    let mut tar = tar::Builder::new(Vec::new());
    let mut header = tar::Header::new_gnu();
    header.set_mode(0o755);
    header.set_uid(0);
    header.set_gid(0);
    header.set_mtime(0);
    header.set_size(binary.len() as u64);
    header.set_cksum();
    tar.append_data(&mut header, "application", binary.as_slice())
        .unwrap();
    let definition = MachineDefinition {
        name: "cpu".into(),
        resources: Resources {
            memory_bytes: 128 << 20,
        },
        application: PreparedApplication {
            filesystem: FilesystemArchive::new(tar.into_inner().unwrap()).unwrap(),
            launch: Launch {
                argv: vec!["/application".into(), argument],
                environment: Default::default(),
                working_directory: "/".into(),
                user: "0:0".into(),
            },
        },
        disk: None,
        network: None,
    };
    let mut machine = factory.create(&definition).unwrap();
    let mut clock = TestClock(0);
    let mut rng = TestRng;
    let mut inbox = VecDeque::new();
    let mut outputs = Vec::new();
    let guard = HangGuard::new("public PV CPU worker transport", Duration::from_secs(300));
    // Bound translated blocks by one PV call each, plus a million calls for
    // loader/stdio/exit at the selected ns/call CPU factor. Linux boot/device
    // settlement gets a separate five simulated-second allowance; no app sleeps.
    let deadline = Duration::from_secs(5)
        + Duration::from_nanos((block_bound + 1_000_000) * u64::from(factor));
    let mut progress =
        GuestProgress::new("factory CPU boot/work/outcome", Duration::ZERO, deadline, 0).unwrap();
    let mut last_stop = None;
    loop {
        guard.remaining().unwrap();
        let limit = progress.next(Duration::from_nanos(clock.now()), Duration::from_millis(1))
            .unwrap_or_else(|error| panic!("{}: {error}; now={}; last_stop={last_stop:?}; outputs={outputs:?}; pending=application outcome", progress.phase(), clock.now()));
        let now = Timestamp::from_nanos(clock.now());
        let upto = Timestamp::from_nanos(limit.as_nanos().try_into().unwrap());
        let stop = machine
            .run(
                &mut RunContext {
                    execution: ExecutionConfig::new(factor).unwrap(),
                    worker: &mut (),
                    clock: &clock,
                    rng: &mut rng,
                    inbox: Inbox::new(&mut inbox, now),
                    outbox: Outbox::new(&mut outputs, now, upto),
                },
                upto,
            )
            .unwrap();
        assert!(!matches!(stop, StopReason::Exited { .. }), "{stop:?}");
        last_stop = Some(stop);
        clock.0 = upto.as_nanos();
        if let Some(code) = outputs.iter().find_map(|o| match o.payload {
            Response::ApplicationOutcome { code } => Some(code),
            _ => None,
        }) {
            assert_eq!(code, 0);
            break;
        }
    }
    let stream = |selected| {
        outputs
            .iter()
            .filter_map(|o| match &o.payload {
                Response::ApplicationOutput { stream, bytes } if *stream == selected => {
                    Some(bytes.as_slice())
                }
                _ => None,
            })
            .flatten()
            .copied()
            .collect::<Vec<_>>()
    };
    let stderr = stream(Stream::Stderr);
    assert!(stderr.is_empty(), "{}", String::from_utf8_lossy(&stderr));
    String::from_utf8(stream(Stream::Stdout)).unwrap()
}
fn measured(factory: &mut Factory, iterations: u64, factor: u32) -> u64 {
    // cpu-loop.c has one two-instruction block per iteration, with observable
    // clock samples around the CPU-only region.
    let stdout = run_fixture(factory, iterations.to_string(), iterations, factor);
    let delta = stdout
        .split("DELTA=")
        .nth(1)
        .expect(&stdout)
        .trim()
        .parse()
        .unwrap();
    println!("iterations={iterations} factor={factor}: {stdout}");
    delta
}
#[test]
#[ignore = "requires native PV worker, factory guest assets and CPU-loop state fixture"]
fn factory_progress_preserves_live_application_and_fault_state() {
    for budget in [1, 10_000] {
        let mut factory = Factory::new(
            &input("SEEDBOX_PV_WORKER"),
            &input("SEEDBOX_PV_ASSETS"),
            TEST_EPOCH_SECONDS,
        )
        .unwrap()
        .with_progress_budget(std::num::NonZeroU32::new(budget).unwrap());
        // 30,000 iterations through 16 unconditional branches plus state
        // assertions exercise both exhausted and non-exhausted budget paths.
        // The synchronous faults validate the application's signal context;
        // ARM has three, around a block's overwrite of its scratch register.
        let stdout = run_fixture(&mut factory, "--state".into(), 2_000_000, 1000);
        let faults = if cfg!(target_arch = "aarch64") { 3 } else { 1 };
        assert_eq!(
            stdout,
            format!("STATE=OK FAULTS={faults}\n"),
            "budget={budget}"
        );
    }
}
#[cfg(target_arch = "aarch64")]
#[test]
#[ignore = "requires native PV worker, factory guest assets and CPU-loop state fixture"]
fn factory_progress_keeps_the_applications_x18_in_every_block_shape() {
    for budget in [1, 97, 10_000] {
        let mut factory = Factory::new(
            &input("SEEDBOX_PV_WORKER"),
            &input("SEEDBOX_PV_ASSETS"),
            TEST_EPOCH_SECONDS,
        )
        .unwrap()
        .with_progress_budget(std::num::NonZeroU32::new(budget).unwrap());
        // The client keeps the budget in X18. The fixture names X18 in each
        // shape the client renames or swaps around, faults at the
        // instructions where a handler could see a borrowed register or a
        // stale X18, and repeats the shapes in threads and a forked child:
        // under a million blocks, bounded here by four. Its faults inside a
        // flushed fragment need userfaultfd, which this guest kernel lacks:
        // the fixture says so, and they run natively and under drrun. Last,
        // another thread signals a thread that exhausts its budget in every
        // block, which must keep charging for the signaller to run.
        let stdout = run_fixture(&mut factory, "--x18".into(), 4_000_000, 1000);
        assert_eq!(
            stdout, "X18=OK CHECKS=57 FLUSHED=UNAVAILABLE\n",
            "budget={budget}"
        );
    }
}
#[test]
#[ignore = "requires native PV worker, factory guest assets and CPU-loop exclusive fixture"]
fn factory_progress_keeps_an_exclusive_reservation_across_its_own_checkpoint() {
    for budget in [1, 97, 10_000] {
        let mut factory = Factory::new(
            &input("SEEDBOX_PV_WORKER"),
            &input("SEEDBOX_PV_ASSETS"),
            TEST_EPOCH_SECONDS,
        )
        .unwrap()
        .with_progress_budget(std::num::NonZeroU32::new(budget).unwrap());
        // Two threads' 1,000 compare-and-swap increments, each with a block
        // boundary between its exclusives. At budget 1 a checkpoint lands
        // between every pair; one that cleared the reservation would retry
        // until the simulated deadline.
        let stdout = run_fixture(&mut factory, "--exclusive".into(), 2_000_000, 1000);
        assert_eq!(stdout, "EXCLUSIVE=OK COUNT=2000\n", "budget={budget}");
    }
}
#[test]
#[ignore = "requires native PV worker, factory guest assets and existing CPU-loop fixture"]
fn factory_automatically_charges_cpu_work_and_execution_rate() {
    let mut factory = Factory::new(
        &input("SEEDBOX_PV_WORKER"),
        &input("SEEDBOX_PV_ASSETS"),
        TEST_EPOCH_SECONDS,
    )
    .unwrap();
    let short = measured(&mut factory, 200_000, 1000);
    let long = measured(&mut factory, 400_000, 1000);
    assert!(
        short > 1_000_000 && long > short * 3 / 2,
        "CPU work must advance time: {short}/{long}"
    );
    let slow = measured(&mut factory, 400_000, 2000);
    assert!(
        slow > long * 19 / 10 && slow < long * 21 / 10,
        "CPU rate must scale measured work: {long}/{slow}"
    );
}
