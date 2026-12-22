#![cfg(seedbox_pv)]
//! Native guest service acceptance through this backend's public Machine factory.
use seedbox_machine::definition::BackendPolicy;
use seedbox_machine::test_support::guest_services::{applications, oom_outcome, shutdown, OomCase};
use seedbox_machine::test_support::prepared_application as prepared;
use seedbox_machine::test_support::TEST_EPOCH_SECONDS;
use std::{fs, path::PathBuf};
fn input(name: &str) -> PathBuf {
    std::env::var_os(name)
        .unwrap_or_else(|| panic!("set {name}"))
        .into()
}
#[cfg(seedbox_pv)]
fn pv() -> seedbox_machine_pv::machine::pv::PVMachine {
    let definition = prepared::definition(
        fs::read(input("SEEDBOX_PV_SERVICE_INITRD")).unwrap(),
        128 << 20,
    );
    let mut backend = seedbox_machine_pv::machine::pv::Factory::new(
        &input("SEEDBOX_PV_WORKER"),
        &input("SEEDBOX_PV_ASSETS"),
        TEST_EPOCH_SECONDS,
    )
    .unwrap();
    backend.create(&definition).unwrap()
}
#[cfg(seedbox_pv)]
#[test]
#[ignore = "requires native PV hypervisor, worker/kernel and SEEDBOX_PV_SERVICE_INITRD static helper+fixture"]
fn pv_native_application_controls_logs_and_outcome() {
    applications(pv());
}
#[cfg(seedbox_pv)]
#[test]
#[ignore = "requires native PV hypervisor, worker/kernel and SEEDBOX_PV_SERVICE_INITRD static helper+fixture"]
fn pv_native_shutdown_preserves_graceful_cleanup() {
    shutdown(pv());
}

/// Runs one case twice from a fresh guest, each with a retained replay.
fn oom(case: OomCase) {
    let run = || {
        let mut definition =
            prepared::definition(fs::read(input("SEEDBOX_PV_OOM_INITRD")).unwrap(), 128 << 20);
        definition
            .application
            .launch
            .argv
            .push(case.argument().into());
        let mut factory = seedbox_machine_pv::machine::pv::Factory::new(
            &input("SEEDBOX_PV_WORKER"),
            &input("SEEDBOX_PV_ASSETS"),
            TEST_EPOCH_SECONDS,
        )
        .unwrap()
        .with_policy(BackendPolicy {
            full_state: true,
            ..Default::default()
        })
        .unwrap();
        oom_outcome(factory.create(&definition).unwrap(), case, |snapshot| {
            seedbox_machine_pv::machine::pv::PVMachine::from_snapshot(
                &input("SEEDBOX_PV_WORKER"),
                snapshot,
            )
            .unwrap()
        })
    };
    assert_eq!(
        run(),
        run(),
        "{case:?}: independent fresh outputs, witness and full state"
    );
}

#[test]
#[ignore = "requires native PV, full-state policy and SEEDBOX_PV_OOM_INITRD"]
fn pv_native_oom_and_sigkill_have_distinct_reports_and_fresh_evidence() {
    oom(OomCase::Application);
    oom(OomCase::Sigkill);
}

/// The allocator waits for a victim that needs the one CPU to exit. Guest time
/// must pass while it retries, or the scheduler tick never comes.
#[test]
#[ignore = "requires native PV, full-state policy and SEEDBOX_PV_OOM_INITRD"]
fn pv_native_allocation_outlives_an_oom_kill_of_another_process() {
    oom(OomCase::OtherProcess);
}
