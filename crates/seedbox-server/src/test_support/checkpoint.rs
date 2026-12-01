//! A server holding a captured checkpoint, without hardware: for tests of
//! export, import and reclamation.
use crate::{
    catalogue::Catalogue,
    execution::{BackendProvider, Backends, ExecutionService},
    manager::Manager,
};
use seedbox_api::*;
use seedbox_application::{
    definition,
    execution::{CancellationToken, PreparedInputs},
    store::{ContentDigest, ContentStore},
};
use std::{fs, path::Path, sync::Arc};

/// Backends for tests that never prepare or execute.
pub struct NeverExecute;
impl BackendProvider for NeverExecute {
    fn project(
        &self,
        _: &seedbox_application::config::Simulation,
        _: seedbox_spec::backend::CpuBackend,
        _: &ContentStore,
        _: &CancellationToken,
    ) -> seedbox_application::Result<Backends> {
        panic!("these tests never prepare images")
    }
    fn retained(
        &self,
        _: &PreparedInputs,
        _: &ContentStore,
    ) -> seedbox_application::Result<Box<dyn seedbox_application::execution::ExecutionBackend>>
    {
        panic!("these tests never execute")
    }
}

/// A server in `root` whose completed `source` captured checkpoint `capture`
/// natively, with `ram` as its only captured state.
pub fn captured_source(
    root: &Path,
    ram: &[u8],
) -> (Arc<Manager>, ExecutionService, ContentStore, SimulationId) {
    let store = ContentStore::with_ephemeral_evidence(root.join("cache"), root.join("evidence"))
        .with_owned_objects(root.join("owned"));
    // Inputs the cache already holds are never reclaimed.
    store.put(b"catalogue-only-binary").unwrap();
    let mut catalogue = Catalogue::in_memory();
    let mut simulation = catalogue
        .submit(super::resolved_request("source"))
        .unwrap()
        .0;
    let id = simulation.metadata.id.clone();
    for phase in [Phase::Preparing, Phase::Running] {
        simulation.status.phase = phase;
        simulation = catalogue.update(simulation).unwrap();
    }
    let request = ControlRequest {
        request_id: "capture".into(),
        command: ControlCommand::Checkpoint,
    };
    catalogue.accept_control(&id, request).unwrap();
    let state = ControlState::Acknowledged {
        status: PlaybackStatus {
            position: Default::default(),
            rate: PlaybackRate::Paused,
            achieved_rate: None,
            stepping: false,
            before_next_fault: false,
            terminal: false,
            application_ready: true,
        },
        error: None,
        intervention: None,
        detail: None,
        checkpoint: Some(CheckpointStatus {
            request_id: "capture".into(),
            position: Default::default(),
            state: CheckpointState::Captured,
        }),
    };
    catalogue
        .acknowledge_control(&id, "capture", state)
        .unwrap();
    simulation.status.phase = Phase::Completed;
    catalogue.update(simulation).unwrap();
    let manager = Arc::new(Manager::new(catalogue));
    let execution = ExecutionService::new(
        manager.clone(),
        root.into(),
        store.clone(),
        Arc::new(NeverExecute),
    )
    .unwrap();
    let attempt = root.join("runs").join(id.as_str()).join("attempt");
    fs::create_dir_all(attempt.join("output/machines")).unwrap();
    let memory = std::path::absolute(attempt.join("ram.bin")).unwrap();
    fs::write(&memory, ram).unwrap();
    let native = serde_json::json!({
        "state": {"world": {"input_program": {"inputs": [], "next": 0, "admissions": [], "rejections": []}}},
        "ram": {"path": memory, "sha256": ContentDigest::of(ram).hex()},
    });
    fs::write(
        attempt.join("output/machines/checkpoint-capture.json"),
        serde_json::to_vec(&native).unwrap(),
    )
    .unwrap();
    seedbox_artifacts::interventions::Journal::initialize(&attempt.join("interventions.json"))
        .unwrap();
    let InputSource::Resolved {
        definition: resolved,
    } = &manager.describe(&id).unwrap().spec.inputs
    else {
        unreachable!()
    };
    let prepared = definition::prepared(resolved, &store).unwrap();
    fs::write(
        root.join("inputs").join(format!("{id}.json")),
        serde_json::to_vec(&serde_json::json!({
            "checkpoint": null,
            "prepared": prepared,
            "attempt": std::path::absolute(&attempt).unwrap(),
        }))
        .unwrap(),
    )
    .unwrap();
    (manager, execution, store, id)
}
