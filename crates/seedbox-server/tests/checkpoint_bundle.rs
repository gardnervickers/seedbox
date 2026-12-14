//! A checkpoint file restores its inputs on an empty server without the source
//! resource, registering nothing and executing nothing. Only captured
//! checkpoints become checkpoint files.
#![cfg(unix)]
use seedbox_api::*;
use seedbox_application::{
    definition,
    store::{ContentDigest, ContentStore},
};
use seedbox_artifacts::{
    archive::{self, Options},
    execution::CancellationToken,
    record::*,
};
use seedbox_server::test_support::{self, checkpoint::NeverExecute};
use seedbox_server::{
    catalogue::Catalogue,
    execution::ExecutionService,
    http::{router, ApiState},
    manager::Manager,
};
use std::{collections::BTreeMap, io::Write, path::Path, sync::Arc};
use tokio::io::{AsyncReadExt, AsyncSeekExt};

#[test]
fn checkpoint_file_restores_inputs_on_empty_server_without_source_resource() {
    let source = tempfile::tempdir().unwrap();
    let store = ContentStore::with_ephemeral_evidence(
        source.path().join("cache"),
        source.path().join("evidence"),
    );
    store.put(b"catalogue-only-binary").unwrap();
    let InputSource::Resolved { definition } =
        test_support::resolved_request("archive-source").spec.inputs
    else {
        unreachable!()
    };
    let mut definition = *definition;
    let ram = store.put(b"retained checkpoint RAM").unwrap();
    definition.start = seedbox_spec::definition::Start::Checkpoint {
        manifest: serde_json::json!({"state":{"world":{"input_program":{"inputs":[],"next":0,"admissions":[],"rejections":[]}}}, "ram":{"path":"asset:ram", "sha256":ram.hex()}}),
        assets: BTreeMap::from([(
            "ram".into(),
            seedbox_spec::definition::Asset(format!("sha256:{}", ram.hex())),
        )]),
    };
    let mut bytes = Vec::new();
    archive::export_checkpoint(&definition, &store, &mut bytes, &Options::default()).unwrap();
    drop(store);
    drop(source);

    let destination = tempfile::tempdir().unwrap();
    let manager = Arc::new(Manager::new(Catalogue::in_memory()));
    let store = ContentStore::with_ephemeral_evidence(
        destination.path().join("cache"),
        destination.path().join("evidence"),
    );
    let execution = ExecutionService::new(
        manager.clone(),
        destination.path().into(),
        store.clone(),
        Arc::new(NeverExecute),
    )
    .unwrap();
    let restored = execution
        .import_checkpoint_bundle(bytes.as_slice(), &Options::default())
        .unwrap();
    assert_eq!(restored, definition);
    assert_eq!(
        manager
            .read(|catalogue| Ok(catalogue.list().count()))
            .unwrap(),
        0
    );
    assert_eq!(store.read(&ram).unwrap(), b"retained checkpoint RAM");
    let mut request = test_support::resolved_request("new-from-file");
    request.spec = SimulationSpec::resolved(restored).unwrap();
    let new_run = manager.submit(request).unwrap().0;
    assert!(new_run.metadata.parent.is_none());
    assert_eq!(new_run.status.phase, Phase::Queued);
}

/// NEXT-100 case 97, server arm: a checkpoint the worker acknowledged only as
/// requested whose run ends before capture, and one refused because the run
/// completed, are never exported or branchable as checkpoints, even when the
/// engine had already written its native checkpoint file.
#[test]
fn terminated_pending_checkpoints_never_become_branchable() {
    let source = tempfile::tempdir().unwrap();
    let store = ContentStore::with_ephemeral_evidence(
        source.path().join("cache"),
        source.path().join("evidence"),
    );
    store.put(b"catalogue-only-binary").unwrap();
    let mut catalogue = Catalogue::in_memory();
    let mut simulation = catalogue
        .submit(test_support::resolved_request("pending-source"))
        .unwrap()
        .0;
    let id = simulation.metadata.id.clone();
    for phase in [Phase::Preparing, Phase::Running] {
        simulation.status.phase = phase;
        simulation = catalogue.update(simulation).unwrap();
    }
    let checkpoint = |name: &str| ControlRequest {
        request_id: name.into(),
        command: ControlCommand::Checkpoint,
    };
    catalogue
        .accept_control(&id, checkpoint("refused"))
        .unwrap();
    catalogue
        .acknowledge_control(
            &id,
            "refused",
            ControlState::Acknowledged {
                status: PlaybackStatus {
                    position: Default::default(),
                    rate: PlaybackRate::Paused,
                    achieved_rate: None,
                    stepping: false,
                    before_next_fault: false,
                    terminal: true,
                    application_ready: true,
                },
                error: Some(seedbox_engine_protocol::host_control::ControlError::Completed),
                intervention: None,
                detail: None,
                checkpoint: None,
            },
        )
        .unwrap();
    // The worker acknowledged this one as requested only, so the server keeps
    // its receipt accepted (worker::Error::Pending) until the run ends.
    catalogue
        .accept_control(&id, checkpoint("pending"))
        .unwrap();
    let manager = Arc::new(Manager::new(catalogue));
    let execution = ExecutionService::new(
        manager.clone(),
        source.path().into(),
        store.clone(),
        Arc::new(NeverExecute),
    )
    .unwrap();
    let attempt = source
        .path()
        .join("runs")
        .join(id.as_str())
        .join("owned-attempt");
    std::fs::create_dir_all(attempt.join("output/machines")).unwrap();
    // The engine published its capture, then ended before acknowledging it.
    let memory = attempt.join("ram.bin");
    std::fs::write(&memory, b"published but unacknowledged RAM").unwrap();
    let ram = seedbox_artifacts::store::ContentDigest::of(b"published but unacknowledged RAM");
    let native = serde_json::json!({"state":{"world":{"input_program":{"inputs":[],"next":0,"admissions":[],"rejections":[]}}}, "ram":{"path":std::path::absolute(&memory).unwrap(), "sha256":ram.hex()}});
    std::fs::write(
        attempt.join("output/machines/checkpoint-pending.json"),
        serde_json::to_vec(&native).unwrap(),
    )
    .unwrap();
    let InputSource::Resolved { definition: def } = &simulation.spec.inputs else {
        unreachable!()
    };
    let identity = RunIdentity {
        version: FORMAT_VERSION,
        seed: def.seed,
        configuration: simulation.spec.configuration.clone(),
        inputs: definition::prepared(def, &store).unwrap(),
        program: Vec::new(),
    };
    let record = RunRecord {
        run_id: seedbox_artifacts::store::ContentDigest::of(
            &serde_json::to_vec(&identity).unwrap(),
        ),
        identity,
        attempt: "owned-attempt".into(),
        log_policy: Default::default(),
        omitted_logs: BTreeMap::new(),
        outcome: Outcome::Pass,
        report: None,
        error: None,
        logs: BTreeMap::new(),
    };
    manager
        .retain_result(&id, def.clone(), record.clone())
        .unwrap();
    manager
        .update(&id, |resource| resource.status.phase = Phase::Completed)
        .unwrap();
    write_record(&attempt, &record).unwrap();
    seedbox_artifacts::interventions::Journal::initialize(&attempt.join("interventions.json"))
        .unwrap();
    std::fs::write(source.path().join("inputs").join(format!("{id}.json")), serde_json::to_vec(&serde_json::json!({"checkpoint":null,"prepared":record.identity.inputs,"attempt":std::path::absolute(&attempt).unwrap()})).unwrap()).unwrap();
    let receipts = manager
        .read(|catalogue| catalogue.checkpoints(&id))
        .unwrap();
    assert_eq!(receipts.len(), 2);
    let pending = receipts
        .iter()
        .find(|receipt| receipt.request.request_id == "pending")
        .unwrap();
    assert_eq!(pending.state, ControlState::Interrupted);
    for name in ["pending", "refused"] {
        assert!(
            execution.checkpoint_definition(&id, name).is_err(),
            "{name}"
        );
        assert!(execution
            .export_checkpoint_bundle(&id, name, &Options::default(), |_| Ok(Vec::new()))
            .is_err());
    }
    execution.delete(&id).unwrap();
}

/// Serve `execution` over HTTP on a Unix socket in `root`; `shutdown` is the
/// server's shutdown token.
fn serve(
    root: &Path,
    manager: Arc<Manager>,
    execution: ExecutionService,
    shutdown: &CancellationToken,
) -> seedbox_client::Client {
    let socket = root.join("api.sock");
    let listener = tokio::net::UnixListener::bind(&socket).unwrap();
    let (submissions, _) = tokio::sync::mpsc::channel(1);
    let state = ApiState::new(manager, submissions)
        .with_execution(Arc::new(execution))
        .with_shutdown(shutdown.clone());
    tokio::spawn(async move { axum::serve(listener, router(state)).await.unwrap() });
    seedbox_client::Client::connect_to(&socket).unwrap()
}

/// An empty server that never executes.
fn empty(root: &Path) -> (Arc<Manager>, ExecutionService, ContentStore) {
    let manager = Arc::new(Manager::new(Catalogue::in_memory()));
    let store = ContentStore::with_ephemeral_evidence(root.join("cache"), root.join("evidence"));
    let execution = ExecutionService::new(
        manager.clone(),
        root.into(),
        store.clone(),
        Arc::new(NeverExecute),
    )
    .unwrap();
    (manager, execution, store)
}

/// Captured state larger than a transfer block, so blocks fill and the last
/// one is partial.
fn large_ram() -> Vec<u8> {
    (0..5 * 1024 * 1024 + 7)
        .map(|i: u32| (i % 251) as u8)
        .collect()
}

#[tokio::test]
async fn checkpoint_files_stream_over_http_without_spools_in_both_directions() {
    let ram = large_ram();
    let source = tempfile::Builder::new().tempdir_in("/tmp").unwrap();
    let (manager, execution, _store, id) =
        test_support::checkpoint::captured_source(source.path(), &ram);
    let client = serve(source.path(), manager, execution, &Default::default());
    let mut file = tokio::fs::File::from_std(tempfile::tempfile().unwrap());
    let size = client
        .export_checkpoint_bundle(&id, "capture", &mut file, BUNDLE_MAX_BYTES, || false)
        .await
        .unwrap();
    assert_eq!(file.metadata().await.unwrap().len(), size);

    let destination = tempfile::Builder::new().tempdir_in("/tmp").unwrap();
    let (manager, execution, store) = empty(destination.path());
    let client = serve(destination.path(), manager, execution, &Default::default());
    file.rewind().await.unwrap();
    let restored = client
        .import_checkpoint_bundle(file, BUNDLE_MAX_BYTES, || false)
        .await
        .unwrap();
    let digest = ContentDigest::of(&ram);
    assert!(archive::checkpoint_export(&restored, &store, &Options::default()).is_ok());
    let mut copy = Vec::new();
    store.copy_to(&digest, &mut copy).unwrap();
    assert_eq!(copy, ram);

    // An invalid upload is answered with the reader's error, not a dropped
    // connection, even though the reader stops before the body ends.
    let mut invalid = tokio::fs::File::from_std(tempfile::tempfile().unwrap());
    tokio::io::AsyncWriteExt::write_all(&mut invalid, &vec![1; 3 * 1024 * 1024])
        .await
        .unwrap();
    invalid.rewind().await.unwrap();
    let error = client
        .import_checkpoint_bundle(invalid, BUNDLE_MAX_BYTES, || false)
        .await
        .unwrap_err();
    assert!(
        matches!(error, seedbox_client::Error::Rejected { .. }),
        "{error}"
    );
}

#[tokio::test]
async fn an_object_that_fails_verification_ends_the_export_short_and_the_client_refuses_it() {
    let ram = large_ram();
    let source = tempfile::Builder::new().tempdir_in("/tmp").unwrap();
    let (manager, execution, _store, id) =
        test_support::checkpoint::captured_source(source.path(), &ram);
    // The closure's catalogue binary is read only by the export itself.
    let binary = source
        .path()
        .join("cache/sha256")
        .join(ContentDigest::of(b"catalogue-only-binary").hex());
    let mut bytes = std::fs::read(&binary).unwrap();
    bytes[0] ^= 1;
    // The server's store hashed it at put; a changed stamp withdraws that
    // trust, so the export hashes it again.
    seedbox_artifacts::test_support::rewrite_in_place(&binary, &bytes);
    let client = serve(source.path(), manager, execution, &Default::default());
    let mut file = tokio::fs::File::from_std(tempfile::tempfile().unwrap());
    let error = client
        .export_checkpoint_bundle(&id, "capture", &mut file, BUNDLE_MAX_BYTES, || false)
        .await
        .unwrap_err();
    assert!(
        !matches!(error, seedbox_client::Error::Rejected { .. }),
        "the length was declared before the object was read: {error}"
    );
    let mut written = Vec::new();
    file.rewind().await.unwrap();
    file.read_to_end(&mut written).await.unwrap();
    assert!(!written.ends_with(&[0; 1024]), "the end blocks were sent");
}

/// An export that fails before its length is declared, here an unknown
/// checkpoint, is still answered with a structured error.
#[tokio::test]
async fn an_export_that_fails_before_its_length_is_a_structured_error() {
    let source = tempfile::Builder::new().tempdir_in("/tmp").unwrap();
    let (manager, execution, _store, id) =
        test_support::checkpoint::captured_source(source.path(), b"captured RAM");
    let client = serve(source.path(), manager, execution, &Default::default());
    let mut file = tokio::fs::File::from_std(tempfile::tempfile().unwrap());
    let error = client
        .export_checkpoint_bundle(&id, "missing", &mut file, BUNDLE_MAX_BYTES, || false)
        .await
        .unwrap_err();
    assert!(
        matches!(error, seedbox_client::Error::Rejected { .. }),
        "{error}"
    );
    assert_eq!(file.metadata().await.unwrap().len(), 0);
}

/// Only a download that goes ahead closes its connection after the body, so
/// no later request on that connection inherits its widened send buffer; a
/// refused one leaves the connection open for the next request.
#[tokio::test]
async fn a_checkpoint_download_closes_its_connection_and_a_refused_one_does_not() {
    use std::io::{BufRead, Read};
    let source = tempfile::Builder::new().tempdir_in("/tmp").unwrap();
    let (manager, execution, _store, id) =
        test_support::checkpoint::captured_source(source.path(), b"captured RAM");
    let socket = source.path().join("api.sock");
    let listener = tokio::net::UnixListener::bind(&socket).unwrap();
    let (submissions, _) = tokio::sync::mpsc::channel(1);
    let state = ApiState::new(manager, submissions).with_execution(Arc::new(execution));
    let service =
        router(state).into_make_service_with_connect_info::<seedbox_server::http::Connection>();
    tokio::spawn(async move { axum::serve(listener, service).await.unwrap() });
    tokio::task::spawn_blocking(move || {
        let stream = std::os::unix::net::UnixStream::connect(socket).unwrap();
        // Containment only: a connection left open fails the EOF read below.
        stream
            .set_read_timeout(Some(std::time::Duration::from_secs(60)))
            .unwrap();
        let mut reader = std::io::BufReader::new(stream.try_clone().unwrap());
        let mut request = |checkpoint: &str| {
            write!(
                &stream,
                "GET /v1/simulations/{id}/checkpoints/{checkpoint}/bundle HTTP/1.1\r\nHost: seedbox\r\n\r\n"
            )
            .unwrap();
            let mut status = String::new();
            reader.read_line(&mut status).unwrap();
            let (mut length, mut close) = (0, false);
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                if line == "\r\n" {
                    break;
                }
                let (name, value) = line.split_once(':').unwrap();
                match name.to_ascii_lowercase().as_str() {
                    "content-length" => length = value.trim().parse().unwrap(),
                    "connection" => close = value.trim().eq_ignore_ascii_case("close"),
                    _ => {}
                }
            }
            let mut body = vec![0; length];
            reader.read_exact(&mut body).unwrap();
            (status, close)
        };
        let (status, close) = request("missing");
        assert!(status.starts_with("HTTP/1.1 4"), "{status}");
        assert!(!close, "a refused download closed its connection");
        let (status, close) = request("capture");
        assert!(status.starts_with("HTTP/1.1 200"), "{status}");
        assert!(close, "a download left its connection open");
        let mut rest = Vec::new();
        reader.read_to_end(&mut rest).unwrap();
        assert!(rest.is_empty());
    })
    .await
    .unwrap();
}

/// Deleting the source while its checkpoint file streams waits for nothing
/// and removes nothing the file still needs; the object goes at the next
/// reclamation instead.
#[test]
fn a_deletion_during_an_export_neither_waits_for_it_nor_shortens_it() {
    struct DeleteOnFirstWrite<'a> {
        execution: &'a ExecutionService,
        source: &'a SimulationId,
        deleted: bool,
        bytes: Vec<u8>,
    }
    impl Write for DeleteOnFirstWrite<'_> {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            if !self.deleted {
                // On this thread: it would deadlock if the export still held
                // the evidence lock.
                self.execution.delete(self.source).unwrap();
                self.deleted = true;
            }
            self.bytes.write(bytes)
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let ram = large_ram();
    let source = tempfile::tempdir().unwrap();
    let (_manager, execution, store, id) =
        test_support::checkpoint::captured_source(source.path(), &ram);
    let mut output = DeleteOnFirstWrite {
        execution: &execution,
        source: &id,
        deleted: false,
        bytes: Vec::new(),
    };
    execution
        .export_checkpoint_bundle(&id, "capture", &Options::default(), |_| Ok(&mut output))
        .unwrap();
    assert!(output.deleted);
    let destination = tempfile::tempdir().unwrap();
    let (_manager, imported, target) = empty(destination.path());
    imported
        .import_checkpoint_bundle(output.bytes.as_slice(), &Options::default())
        .unwrap();
    let digest = ContentDigest::of(&ram);
    target.verify(&digest).unwrap();
    store.verify(&digest).unwrap();
    // Nothing names it once the stream ends: a graceful stop reclaims it
    // rather than promoting it.
    assert!(execution.promote_named_content().unwrap().is_empty());
    assert!(store.verify(&digest).is_err());
}

/// A graceful stop's reclamation waits for a checkpoint file still streaming
/// from a deleted source, so its objects go instead of being promoted.
#[test]
fn finishing_transfers_waits_for_a_streaming_export_and_refuses_new_ones() {
    struct Held {
        started: Option<std::sync::mpsc::Sender<()>>,
        release: std::sync::mpsc::Receiver<()>,
        released: Arc<std::sync::atomic::AtomicBool>,
    }
    impl Write for Held {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            // Hold the first write until released.
            if let Some(started) = self.started.take() {
                started.send(()).unwrap();
                self.release
                    .recv_timeout(std::time::Duration::from_secs(60))
                    .unwrap();
            }
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    impl Drop for Held {
        fn drop(&mut self) {
            self.released
                .store(true, std::sync::atomic::Ordering::Release);
        }
    }
    let ram = large_ram();
    let source = tempfile::tempdir().unwrap();
    let (_manager, execution, store, id) =
        test_support::checkpoint::captured_source(source.path(), &ram);
    let (started, export_started) = std::sync::mpsc::channel();
    let (release, held) = std::sync::mpsc::channel();
    let released = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let writer = Held {
        started: Some(started),
        release: held,
        released: released.clone(),
    };
    std::thread::scope(|scope| {
        let export = scope.spawn(|| {
            execution.export_checkpoint_bundle(&id, "capture", &Options::default(), |_| Ok(writer))
        });
        export_started
            .recv_timeout(std::time::Duration::from_secs(60))
            .unwrap();
        let shutdown = scope.spawn(|| {
            execution.finish_transfers().unwrap();
            let released = released.load(std::sync::atomic::Ordering::Acquire);
            (released, execution.promote_named_content().unwrap())
        });
        // Once finishing has begun, a new export is refused.
        let refused = loop {
            match execution.export_checkpoint_bundle(&id, "capture", &Options::default(), |_| {
                Ok(std::io::sink())
            }) {
                Err(error) => break error.to_string(),
                Ok(()) if shutdown.is_finished() => break "finished without refusing".into(),
                Ok(()) => {}
            }
        };
        assert!(refused.contains("server is stopping"), "{refused}");
        // Deleted while its file streams: only the pin keeps the object.
        execution.delete(&id).unwrap();
        release.send(()).unwrap();
        export.join().unwrap().unwrap();
        let (released, promoted) = shutdown.join().unwrap();
        assert!(released, "finishing returned while the export still wrote");
        assert!(promoted.is_empty(), "{promoted:?}");
        assert!(store.verify(&ContentDigest::of(&ram)).is_err());
    });
}

/// A client that stops sending mid-upload gets an answer when the server
/// shuts down, instead of holding the request.
#[tokio::test]
async fn shutdown_answers_an_upload_whose_client_stopped_sending() {
    let destination = tempfile::Builder::new().tempdir_in("/tmp").unwrap();
    let (manager, execution, _store) = empty(destination.path());
    let shutdown = CancellationToken::default();
    let _client = serve(destination.path(), manager, execution, &shutdown);
    let socket = destination.path().join("api.sock");
    let mut stream = tokio::task::spawn_blocking(move || {
        let mut stream = std::os::unix::net::UnixStream::connect(socket).unwrap();
        write!(
            stream,
            "POST /v1/checkpoint-bundles HTTP/1.1\r\nHost: seedbox\r\nContent-Type: {CHECKPOINT_CONTENT_TYPE}\r\nContent-Length: 100000000\r\n\r\n"
        )
        .unwrap();
        stream.write_all(&[0; 4096]).unwrap();
        stream
    })
    .await
    .unwrap();
    shutdown.cancel();
    let status = tokio::task::spawn_blocking(move || {
        let mut line = String::new();
        std::io::BufRead::read_line(&mut std::io::BufReader::new(&mut stream), &mut line).unwrap();
        line
    })
    .await
    .unwrap();
    assert!(status.starts_with("HTTP/1.1 503"), "{status}");
}
