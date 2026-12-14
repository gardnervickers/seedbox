//! An ELF core of a stopped PV guest describes the kernel the guest runs:
//! read without drgn, it lists the processes the guest itself reports.
// HVF only: Linux ARM64 KVM has no architectural capture.
#![cfg(all(seedbox_pv, target_arch = "aarch64", target_os = "macos"))]
mod reader;

use seedbox_machine::{
    clock::{Clock, SimulationClock},
    machine::{Machine, RunContext, StopReason, Timestamp},
    pv::{Inbox, Outbox, Response, Stream},
    rng::RngStream,
    test_support::{prepared_image, TEST_EPOCH_SECONDS},
};
use seedbox_machine_pv::machine::pv::{Factory, Kernel, Retention};
use seedbox_test_time::{GuestProgress, HangGuard};
use std::{collections::VecDeque, fs, path::PathBuf, time::Duration};

struct FixtureRng(u8);
impl RngStream for FixtureRng {
    fn fill_bytes(&mut self, bytes: &mut [u8]) {
        for byte in bytes {
            *byte = self.0;
            self.0 = self.0.wrapping_add(1);
        }
    }
}

fn input(name: &str) -> PathBuf {
    std::env::var_os(name)
        .unwrap_or_else(|| panic!("set {name}"))
        .into()
}

/// The census line: its count and each `pid:comm`, in pid order.
fn census(stdout: &[u8]) -> Option<(usize, Vec<(i32, String)>)> {
    let text = std::str::from_utf8(stdout).ok()?;
    let line = text.lines().find(|l| l.starts_with("task-census "))?;
    if !text.contains('\n') {
        return None;
    }
    let mut fields = line.split(' ').skip(1);
    let count = fields.next()?.parse().ok()?;
    let processes = fields
        .map(|field| {
            let (pid, comm) = field.split_once(':').expect("pid:comm");
            (pid.parse().expect("pid"), comm.to_owned())
        })
        .collect();
    Some((count, processes))
}

#[test]
#[ignore = "requires a signed native PV worker, factory assets, SEEDBOX_PV_TASK_CENSUS \
            and SEEDBOX_PV_KERNEL_DEBUG (the machinePvKernelDebug output)"]
fn core_of_a_stopped_guest_lists_the_processes_it_reports() {
    let mut factory = Factory::new(
        &input("SEEDBOX_PV_WORKER"),
        &input("SEEDBOX_PV_ASSETS"),
        TEST_EPOCH_SECONDS,
    )
    .unwrap();
    let binary = fs::read(input("SEEDBOX_PV_TASK_CENSUS")).unwrap();
    let mut machine = factory
        .create(&prepared_image::definition(&binary, false))
        .unwrap();

    // Boot, launch and one pass over /proc: no sleep or compute loop.
    let guard = HangGuard::new("task census", Duration::from_secs(120));
    let mut progress =
        GuestProgress::new("task census", Duration::ZERO, Duration::from_secs(15), 0).unwrap();
    let clock = SimulationClock::new(0);
    let mut rng = FixtureRng(7);
    let mut inbox = VecDeque::new();
    let mut events = Vec::new();
    let mut stdout = Vec::new();
    let reported = loop {
        guard.remaining().unwrap();
        let now = Timestamp::from_nanos(clock.now());
        let upto = progress
            .next(Duration::from_nanos(clock.now()), Duration::from_millis(5))
            .unwrap_or_else(|e| panic!("{e}: {}", String::from_utf8_lossy(&stdout)));
        let upto = Timestamp::from_nanos(upto.as_nanos().try_into().unwrap());
        let stop = machine
            .run(
                &mut RunContext {
                    execution: Default::default(),
                    worker: &mut (),
                    clock: &clock,
                    rng: &mut rng,
                    inbox: Inbox::new(&mut inbox, now),
                    outbox: Outbox::new(&mut events, now, upto),
                },
                upto,
            )
            .unwrap();
        assert!(!matches!(stop, StopReason::Exited { .. }), "{events:?}");
        clock.set(upto.as_nanos());
        for event in events.drain(..) {
            if let Response::ApplicationOutput {
                stream: Stream::Stdout,
                bytes,
            } = event.payload
            {
                stdout.extend(bytes);
            }
        }
        if let Some(reported) = census(&stdout) {
            break reported;
        }
    };
    assert_eq!(reported.0, reported.1.len());

    let snapshot = machine.snapshot().unwrap();
    let kernel_dir = input("SEEDBOX_PV_KERNEL_DEBUG");
    let map = fs::read_to_string(kernel_dir.join("System.map")).unwrap();
    let kernel = Kernel::new(
        &fs::read(kernel_dir.join("Image")).unwrap(),
        &map,
        &fs::read_to_string(kernel_dir.join("kernel.config")).unwrap(),
    )
    .unwrap();
    let mut core = Vec::new();
    let info = snapshot.write_vmcore(&kernel, &mut core).unwrap();
    assert!(info.release.starts_with("6.12."), "{info:?}");
    // A snapshot kept in the worker is copied out for its core: the same one.
    machine.retain_snapshots(Retention {
        limit_bytes: u64::MAX,
        verify: false,
    });
    let retained = machine.snapshot().unwrap();
    assert!(retained.copied_pages().is_some(), "retained in the worker");
    let mut again = Vec::new();
    assert_eq!(retained.write_vmcore(&kernel, &mut again).unwrap(), info);
    assert!(again == core, "the retained snapshot's core differs");

    let init_task = map
        .lines()
        .find_map(|line| line.strip_suffix(" D init_task"))
        .map(|address| u64::from_str_radix(address, 16).unwrap())
        .expect("System.map lists init_task");
    let layout = reader::TaskLayout::from_vmlinux(&fs::read(kernel_dir.join("vmlinux")).unwrap());
    let core = reader::Core::new(&core);
    // The boot CPU's idle task names itself for its CPU.
    assert_eq!(core.comm(init_task + layout.comm), "swapper/0");
    let mut listed = reader::processes(&core, &layout, init_task);
    listed.sort();
    let pids = |list: &[(i32, String)]| list.iter().map(|(pid, _)| *pid).collect::<Vec<_>>();
    assert_eq!(pids(&listed), pids(&reported.1), "{listed:?}");
    // /proc extends some kernel threads' names (a long kthread's full name,
    // a workqueue worker's current queue) past the task's 15-byte comm.
    for ((pid, comm), (_, shown)) in listed.iter().zip(&reported.1) {
        assert!(shown.starts_with(comm.as_str()), "{pid}: {comm} vs {shown}");
    }
    // init and the census itself are user processes: their names are exact.
    assert_eq!(listed.first(), reported.1.first());
    assert_eq!(listed.last(), reported.1.last());
}
