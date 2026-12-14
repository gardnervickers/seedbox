//! Deleting a resource removes its files and reclaims the owned objects only
//! it referenced.
#![cfg(unix)]
use seedbox_api::*;
use seedbox_application::{
    definition,
    store::{ContentDigest, ContentStore},
};
use seedbox_artifacts::archive::Options;
use seedbox_server::{execution::ExecutionService, manager::Manager, test_support};
use std::{
    collections::BTreeSet,
    fs,
    path::{Path, PathBuf},
    sync::Arc,
};

const RAM: &[u8] = b"captured checkpoint RAM";

/// The files in `directory`, by name.
fn files(directory: &Path) -> BTreeSet<String> {
    match fs::read_dir(directory) {
        Ok(entries) => entries
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect(),
        Err(_) => BTreeSet::new(),
    }
}

/// The cache objects on disk, by name.
fn cache(root: &Path) -> BTreeSet<String> {
    files(&root.join("cache/sha256"))
}

/// Files in the owned store: objects, and staged files a failure left.
fn owned(root: &Path) -> usize {
    files(&root.join("owned/sha256")).len()
}

/// A server whose completed `source` captured checkpoint `capture` natively.
fn server(root: &Path) -> (Arc<Manager>, ExecutionService, ContentStore, SimulationId) {
    test_support::checkpoint::captured_source(root, RAM)
}

/// Submit and complete `spec` without executing it.
fn complete(
    manager: &Manager,
    execution: &ExecutionService,
    name: &str,
    spec: Option<SimulationSpec>,
) -> SimulationId {
    let mut request = test_support::resolved_request(name);
    if let Some(spec) = spec {
        request.spec = spec;
    }
    let id = execution.submit(request).unwrap().0.metadata.id;
    manager.begin(&id).unwrap();
    manager
        .update(&id, |s| s.status.phase = Phase::Completed)
        .unwrap();
    id
}

/// Submit and complete a branch from `capture` without executing it.
fn branch(
    manager: &Manager,
    execution: &ExecutionService,
    source: &SimulationId,
    name: &str,
) -> SimulationId {
    let resource = execution.checkpoint_definition(source, "capture").unwrap();
    complete(manager, execution, name, Some(resource.spec))
}

#[test]
fn deleting_a_branch_and_its_source_returns_the_cache_to_its_baseline() {
    let root = tempfile::tempdir().unwrap();
    let (manager, execution, store, source) = server(root.path());
    let baseline = cache(root.path());
    let ram = ContentDigest::of(RAM);
    let branched = branch(&manager, &execution, &source, "branch");
    // Captured state is owned, never cache content.
    assert_eq!(cache(root.path()), baseline);
    assert_eq!(
        store.owned_objects().unwrap(),
        BTreeSet::from([ram.clone()])
    );
    execution.delete(&branched).unwrap();
    // The source can still be branched: its exported capture stays.
    store.verify(&ram).unwrap();
    execution.delete(&source).unwrap();
    assert_eq!(cache(root.path()), baseline);
    assert!(store.owned_objects().unwrap().is_empty());
    assert_eq!(owned(root.path()), 0);
}

#[test]
fn deleting_an_unbranched_source_reclaims_its_export() {
    let root = tempfile::tempdir().unwrap();
    let (_manager, execution, store, source) = server(root.path());
    let baseline = cache(root.path());
    execution.checkpoint_definition(&source, "capture").unwrap();
    store.verify(&ContentDigest::of(RAM)).unwrap();
    execution.delete(&source).unwrap();
    assert_eq!(cache(root.path()), baseline);
}

#[test]
fn a_branch_keeps_the_captured_state_it_needs_after_its_source_is_deleted() {
    let root = tempfile::tempdir().unwrap();
    let (manager, execution, store, source) = server(root.path());
    let baseline = cache(root.path());
    let branched = branch(&manager, &execution, &source, "branch");
    let replayed = branch(&manager, &execution, &source, "replay");
    execution.delete(&source).unwrap();
    let InputSource::Resolved {
        definition: resolved,
    } = manager.describe(&branched).unwrap().spec.inputs
    else {
        unreachable!()
    };
    let start = root.path().join("start");
    let manifest = definition::materialize_start(&resolved, &store, &start)
        .unwrap()
        .unwrap();
    assert!(manifest.is_file());
    execution.delete(&branched).unwrap();
    store.verify(&ContentDigest::of(RAM)).unwrap();
    execution.delete(&replayed).unwrap();
    assert_eq!(cache(root.path()), baseline);
}

#[test]
fn a_checkpoint_file_keeps_its_state_until_the_branch_submitted_from_it_is_deleted() {
    let root = tempfile::tempdir().unwrap();
    let (manager, execution, store, source) = server(root.path());
    let baseline = cache(root.path());
    let ram = ContentDigest::of(RAM);
    let mut bytes = Vec::new();
    execution
        .export_checkpoint_bundle(&source, "capture", &Options::default(), |_| Ok(&mut bytes))
        .unwrap();
    execution.delete(&source).unwrap();
    assert_eq!(cache(root.path()), baseline);
    // Uploading the file owns its state again until a submission names it.
    let unrelated = complete(&manager, &execution, "unrelated", None);
    let definition = execution
        .import_checkpoint_bundle(bytes.as_slice(), &Options::default())
        .unwrap();
    assert_eq!(
        store.owned_objects().unwrap(),
        BTreeSet::from([ram.clone()])
    );
    execution.delete(&unrelated).unwrap();
    store.verify(&ram).unwrap();
    let spec = SimulationSpec::resolved(definition).unwrap();
    let branched = complete(&manager, &execution, "branch", Some(spec));
    let other = complete(&manager, &execution, "other", None);
    execution.delete(&other).unwrap();
    store.verify(&ram).unwrap();
    execution.delete(&branched).unwrap();
    assert_eq!(cache(root.path()), baseline);
    assert_eq!(owned(root.path()), 0);
}

#[test]
fn deleting_the_only_branch_submitted_from_an_upload_reclaims_its_state() {
    let root = tempfile::tempdir().unwrap();
    let (manager, execution, store, source) = server(root.path());
    let baseline = cache(root.path());
    let mut bytes = Vec::new();
    execution
        .export_checkpoint_bundle(&source, "capture", &Options::default(), |_| Ok(&mut bytes))
        .unwrap();
    execution.delete(&source).unwrap();
    let definition = execution
        .import_checkpoint_bundle(bytes.as_slice(), &Options::default())
        .unwrap();
    let spec = SimulationSpec::resolved(definition).unwrap();
    let branched = complete(&manager, &execution, "branch", Some(spec.clone()));
    execution.delete(&branched).unwrap();
    assert_eq!(cache(root.path()), baseline);
    assert!(store.owned_objects().unwrap().is_empty());
    assert_eq!(owned(root.path()), 0);
    let mut request = test_support::resolved_request("resubmitted");
    request.spec = spec;
    assert_eq!(
        execution.submit(request).unwrap_err().to_string(),
        format!(
            "checkpoint state for this definition was reclaimed when simulation {branched} was \
             deleted; export a checkpoint file to keep it"
        )
    );
}

/// Export `capture` to a checkpoint file and delete its source.
fn checkpoint_file(execution: &ExecutionService, source: &SimulationId) -> Vec<u8> {
    let mut bytes = Vec::new();
    execution
        .export_checkpoint_bundle(source, "capture", &Options::default(), |_| Ok(&mut bytes))
        .unwrap();
    execution.delete(source).unwrap();
    bytes
}

fn upload(execution: &ExecutionService, bytes: &[u8]) -> SimulationSpec {
    let definition = execution
        .import_checkpoint_bundle(bytes, &Options::default())
        .unwrap();
    SimulationSpec::resolved(definition).unwrap()
}

#[test]
fn an_upload_made_while_a_branch_exists_keeps_its_state_when_that_branch_is_deleted() {
    let root = tempfile::tempdir().unwrap();
    let (manager, execution, store, source) = server(root.path());
    let baseline = cache(root.path());
    let ram = ContentDigest::of(RAM);
    let bytes = checkpoint_file(&execution, &source);
    let first = upload(&execution, &bytes);
    let branched = complete(&manager, &execution, "branch", Some(first));
    // The branch existed at this upload, so it cannot release it.
    let second = upload(&execution, &bytes);
    execution.delete(&branched).unwrap();
    store.verify(&ram).unwrap();
    let again = complete(&manager, &execution, "again", Some(second));
    execution.delete(&again).unwrap();
    assert_eq!(cache(root.path()), baseline);
    assert_eq!(owned(root.path()), 0);
}

#[test]
fn a_branch_releases_every_earlier_upload_of_its_checkpoint_file() {
    let root = tempfile::tempdir().unwrap();
    let (manager, execution, store, source) = server(root.path());
    let baseline = cache(root.path());
    let bytes = checkpoint_file(&execution, &source);
    let [first, second] = [(); 2].map(|()| upload(&execution, &bytes));
    let branched = complete(&manager, &execution, "branch", Some(first));
    execution.delete(&branched).unwrap();
    assert_eq!(cache(root.path()), baseline);
    assert!(store.owned_objects().unwrap().is_empty());
    let mut request = test_support::resolved_request("again");
    request.spec = second;
    assert_eq!(
        execution.submit(request).unwrap_err().to_string(),
        format!(
            "checkpoint state for this definition was reclaimed when simulation {branched} was \
             deleted; export a checkpoint file to keep it"
        )
    );
    // Uploading the file again puts the state back.
    let third = upload(&execution, &bytes);
    let again = complete(&manager, &execution, "again", Some(third));
    execution.delete(&again).unwrap();
    assert_eq!(cache(root.path()), baseline);
    assert_eq!(owned(root.path()), 0);
}

#[test]
fn a_seed_range_source_with_an_active_member_is_refused_before_anything_is_removed() {
    let root = tempfile::tempdir().unwrap();
    let (manager, execution, _store, _) = server(root.path());
    let base = test_support::resolved_request("range");
    let source = execution
        .submit_seeds(SeedRangeRequest {
            metadata: Default::default(),
            options: Default::default(),
            request_id: base.request_id,
            spec: base.spec,
            count: 2,
        })
        .unwrap()
        .0
        .metadata
        .id;
    manager.begin(&source).unwrap();
    manager
        .update(&source, |s| s.status.phase = Phase::Completed)
        .unwrap();
    let member = manager.advance_seeds().unwrap().unwrap();
    let run = root.path().join("runs").join(source.as_str());
    let inputs = root.path().join("inputs").join(format!("{source}.json"));
    fs::create_dir_all(&run).unwrap();
    fs::write(run.join("output"), b"retained").unwrap();
    fs::write(&inputs, b"{}").unwrap();
    let before = manager.describe(&source).unwrap().metadata;
    let error = execution.delete(&source).unwrap_err();
    assert_eq!(
        error.to_string(),
        "invalid catalogue record: stop the seed range and wait for completion before deleting it"
    );
    assert!(run.join("output").is_file() && inputs.is_file());
    assert_eq!(manager.describe(&source).unwrap().metadata, before);
    assert!(
        !manager
            .read(|catalogue| catalogue.seed_range(&source))
            .unwrap()
            .stop_requested
    );
    // Once the member completes, the same deletion succeeds.
    manager.begin(&member).unwrap();
    manager
        .update(&member, |s| s.status.phase = Phase::Completed)
        .unwrap();
    execution.delete(&source).unwrap();
    assert!(!run.exists() && !inputs.exists());
    assert!(manager.describe(&member).is_ok());
}

#[test]
fn cache_inputs_with_the_same_bytes_are_never_reclaimed() {
    let root = tempfile::tempdir().unwrap();
    let (manager, execution, store, source) = server(root.path());
    let branched = branch(&manager, &execution, &source, "branch");
    // A cache input with the same bytes promotes the owned object.
    let ram = store.put(RAM).unwrap();
    assert!(store.owned_objects().unwrap().is_empty());
    execution.delete(&branched).unwrap();
    execution.delete(&source).unwrap();
    store.verify(&ram).unwrap();
}

#[test]
fn a_branch_whose_state_was_reclaimed_is_refused_before_admission_until_its_file_returns() {
    let root = tempfile::tempdir().unwrap();
    let (manager, execution, _store, source) = server(root.path());
    let fetched = execution.checkpoint_definition(&source, "capture").unwrap();
    let mut bytes = Vec::new();
    execution
        .export_checkpoint_bundle(&source, "capture", &Options::default(), |_| Ok(&mut bytes))
        .unwrap();
    let branched = complete(&manager, &execution, "branch", Some(fetched.spec.clone()));
    execution.delete(&source).unwrap();
    execution.delete(&branched).unwrap();
    let mut request = test_support::resolved_request("resubmitted");
    request.spec = fetched.spec;
    let error = execution.submit(request.clone()).unwrap_err();
    assert_eq!(
        error.to_string(),
        format!(
            "checkpoint state for checkpoint capture of simulation {source} was reclaimed when \
             simulation {branched} was deleted; export a checkpoint file to keep it"
        )
    );
    assert_eq!(
        manager
            .read(|catalogue| Ok(catalogue.list().count()))
            .unwrap(),
        0
    );
    // Uploading the checkpoint file puts the state back.
    execution
        .import_checkpoint_bundle(bytes.as_slice(), &Options::default())
        .unwrap();
    execution.submit(request).unwrap();
}

/// The attempt directory of `source`, and a bodies directory of its checkpoint
/// `capture` inside it.
fn attempt_and_bodies(root: &Path, source: &SimulationId) -> (PathBuf, PathBuf) {
    let attempt = root.join("runs").join(source.as_str()).join("attempt");
    let bodies = std::path::absolute(attempt.join("output/machines").join(format!(
        "{}fixture",
        seedbox_artifacts::checkpoint::bodies_prefix("capture")
    )))
    .unwrap();
    fs::create_dir_all(&bodies).unwrap();
    (attempt, bodies)
}

fn write_capture(attempt: &Path, binaries: serde_json::Value) {
    let mut native = serde_json::json!({
        "state": {"world": {"input_program": {"inputs": [], "next": 0, "admissions": [], "rejections": []}}},
    });
    native
        .as_object_mut()
        .unwrap()
        .extend(binaries.as_object().unwrap().clone());
    fs::write(
        attempt.join("output/machines/checkpoint-capture.json"),
        serde_json::to_vec(&native).unwrap(),
    )
    .unwrap();
}

/// A fetch copies the captured files into the store and removes the
/// checkpoint's bodies only once its checkpoint is pinned. One that fails
/// partway leaves them all, so a reclamation in between cannot lose what a
/// retry needs. Other files of the run it copies, such as a spawned machine's
/// configs that the running source still reads, stay.
#[test]
fn a_fetch_removes_only_its_bodies_and_only_after_pinning_them() {
    let root = tempfile::tempdir().unwrap();
    let (manager, execution, store, source) = server(root.path());
    let (attempt, bodies) = attempt_and_bodies(root.path(), &source);
    let ram = bodies.join("ram.bin");
    let disk = bodies.join("disk.bin");
    fs::write(&ram, RAM).unwrap();
    fs::write(&disk, b"changed after capture").unwrap();
    let config = std::path::absolute(attempt.join("output/machines/spawn/m/config-0")).unwrap();
    fs::create_dir_all(config.parent().unwrap()).unwrap();
    fs::write(&config, b"spawned machine config").unwrap();
    // Visited in key order: the RAM is copied before the disk fails.
    write_capture(
        &attempt,
        serde_json::json!({
            "a_ram": {"path": ram, "sha256": ContentDigest::of(RAM).hex()},
            "b_disk": {"path": disk, "sha256": ContentDigest::of(b"captured disk").hex()},
            "c_config": {"path": config, "sha256": ContentDigest::of(b"spawned machine config").hex()},
        }),
    );
    assert!(execution.checkpoint_definition(&source, "capture").is_err());
    assert!(ram.exists() && disk.exists());
    // Nothing pinned the RAM's object, so an unrelated deletion reclaims it.
    let unrelated = complete(&manager, &execution, "unrelated", None);
    execution.delete(&unrelated).unwrap();
    assert!(store.verify(&ContentDigest::of(RAM)).is_err());
    fs::write(&disk, b"captured disk").unwrap();
    let branched = branch(&manager, &execution, &source, "branch");
    assert!(
        !bodies.exists(),
        "the bodies and their directory are removed"
    );
    assert_eq!(fs::read(&config).unwrap(), b"spawned machine config");
    // A second fetch finds the objects and needs no body file.
    let replayed = branch(&manager, &execution, &source, "replay");
    for id in [branched, replayed, source] {
        execution.delete(&id).unwrap();
    }
    assert!(store.owned_objects().unwrap().is_empty());
}

/// A graceful stop reclaims what nothing names and promotes what a remaining
/// resource names into the cache, where the next session finds it.
#[test]
fn a_graceful_stop_promotes_only_what_a_remaining_resource_names() {
    let root = tempfile::tempdir().unwrap();
    let (manager, execution, store, source) = server(root.path());
    let baseline = cache(root.path());
    let ram = ContentDigest::of(RAM);
    let branched = branch(&manager, &execution, &source, "branch");
    execution.delete(&source).unwrap();
    let unnamed = store.put_reader_owned(&b"named by nothing"[..]).unwrap();
    assert_eq!(
        execution.promote_named_content().unwrap(),
        vec![ram.clone()]
    );
    assert_eq!(owned(root.path()), 0);
    let mut expected = baseline.clone();
    expected.insert(ram.hex().to_owned());
    assert_eq!(cache(root.path()), expected);
    let next = ContentStore::new(root.path().join("cache"));
    next.verify(&ram).unwrap();
    assert!(next.verify(&unnamed).is_err());
    // Promoted, it is a cache input now: deleting the branch keeps it.
    execution.delete(&branched).unwrap();
    store.verify(&ram).unwrap();
}

/// A graceful stop promotes a checkpoint fetched from a remaining source,
/// which a saved definition may name, but not an upload no simulation was
/// submitted from: that ends with the session, as a `run FILE` rejected
/// after its upload leaves it, and the file uploads again next time.
#[test]
fn a_graceful_stop_drops_an_unsubmitted_upload_and_keeps_a_fetched_checkpoint() {
    let root = tempfile::tempdir().unwrap();
    let (_manager, execution, store, source) = server(root.path());
    let baseline = cache(root.path());
    let ram = ContentDigest::of(RAM);
    // Fetched from the source, which remains.
    execution.checkpoint_definition(&source, "capture").unwrap();
    // Uploaded from another server's checkpoint file, never submitted.
    let elsewhere = tempfile::tempdir().unwrap();
    let uploaded = b"uploaded checkpoint RAM";
    let upload = ContentDigest::of(uploaded);
    let (_, other, _, captured) =
        test_support::checkpoint::captured_source(elsewhere.path(), uploaded);
    execution
        .import_checkpoint_bundle(
            checkpoint_file(&other, &captured).as_slice(),
            &Options::default(),
        )
        .unwrap();
    assert_eq!(
        store.owned_objects().unwrap(),
        BTreeSet::from([ram.clone(), upload.clone()])
    );
    assert_eq!(
        execution.promote_named_content().unwrap(),
        vec![ram.clone()]
    );
    assert_eq!(owned(root.path()), 0);
    let mut expected = baseline;
    expected.insert(ram.hex().to_owned());
    assert_eq!(cache(root.path()), expected);
}

/// A body whose object the cache already holds, copied by a failed fetch or
/// identical to another body, is removed as well.
#[test]
fn a_retried_fetch_removes_bodies_already_in_the_cache() {
    let root = tempfile::tempdir().unwrap();
    let (manager, execution, store, source) = server(root.path());
    let (attempt, bodies) = attempt_and_bodies(root.path(), &source);
    let ram = bodies.join("ram.bin");
    let again = bodies.join("ram-again.bin");
    let disk = bodies.join("disk.bin");
    fs::write(&ram, RAM).unwrap();
    fs::write(&again, RAM).unwrap();
    fs::write(&disk, b"changed after capture").unwrap();
    write_capture(
        &attempt,
        serde_json::json!({
            "a_ram": {"path": ram, "sha256": ContentDigest::of(RAM).hex()},
            "b_disk": {"path": disk, "sha256": ContentDigest::of(b"captured disk").hex()},
            "c_ram": {"path": again, "sha256": ContentDigest::of(RAM).hex()},
        }),
    );
    assert!(execution.checkpoint_definition(&source, "capture").is_err());
    store.verify(&ContentDigest::of(RAM)).unwrap();
    // No reclamation in between: the retry finds the RAM's object.
    fs::write(&disk, b"captured disk").unwrap();
    let branched = branch(&manager, &execution, &source, "branch");
    assert!(
        !bodies.exists(),
        "the bodies and their directory are removed"
    );
    for id in [branched, source] {
        execution.delete(&id).unwrap();
    }
    assert!(store.owned_objects().unwrap().is_empty());
}
