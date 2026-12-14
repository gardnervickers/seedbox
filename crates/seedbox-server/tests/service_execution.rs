//! Host-only public-service composition tests. The injected executor is NOT a
//! native worker; comparison cases use synthetic witness digests. These tests
//! establish HTTP dispatch, comparison composition, retained error/verdict
//! separation and lifecycle ownership, not determinism,
//! native backend qualification, or checkpoint restoration.
#![cfg(unix)]

use seedbox_server::test_support;

use futures_util::StreamExt;
use seedbox_api::{ComparisonStatus, ErrorCode, ExecutionTermination, Phase, TestVerdict};
use seedbox_application::{
    execution::{
        CancellationToken, ExecutionBackend, ExecutionProfile, ExecutionReport, ExecutionRequest,
        FaultEvent, PreparedInputs, StopReason, WorkloadExit, SPAWN_ACTION,
    },
    store::{ContentDigest, ContentStore},
};
use seedbox_client::{Client, Error};
use seedbox_server::{
    catalogue::Catalogue,
    execution::{BackendProvider, Backends, ExecutionService},
    manager::Manager,
};
use std::{
    num::NonZeroUsize,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
    time::Duration,
};
use tokio::sync::Notify;

#[derive(Clone, Copy)]
enum Behavior {
    MissingWitness,
    BackendError,
    UntilCancelled,
    WithWitness,
    ChangingWitness,
    MissingJournal,
    /// Completes after the oracle spawned `replica` and crashed it, and
    /// retains that machine in a new Driver manifest.
    Spawning,
}

const SPAWNED_MANIFEST: &[u8] = b"host fixture manifest with replica";

struct FixtureProvider {
    calls: Arc<AtomicUsize>,
    entered: Arc<Notify>,
    behavior: Behavior,
}

impl BackendProvider for FixtureProvider {
    fn project(
        &self,
        _: &seedbox_application::config::Simulation,
        _: seedbox_spec::backend::CpuBackend,
        _: &ContentStore,
        _: &CancellationToken,
    ) -> seedbox_application::Result<Backends> {
        panic!("resolved submissions must not prepare project images")
    }
    fn retained(
        &self,
        inputs: &PreparedInputs,
        _: &ContentStore,
    ) -> seedbox_application::Result<Box<dyn ExecutionBackend>> {
        Ok(Box::new(FixtureExecutor {
            profile: inputs.profile.clone(),
            calls: self.calls.clone(),
            entered: self.entered.clone(),
            behavior: self.behavior,
        }))
    }
}

struct FixtureExecutor {
    profile: ExecutionProfile,
    calls: Arc<AtomicUsize>,
    entered: Arc<Notify>,
    behavior: Behavior,
}
impl ExecutionBackend for FixtureExecutor {
    fn profile(&self) -> ExecutionProfile {
        self.profile.clone()
    }
    fn execute(
        &self,
        request: ExecutionRequest<'_>,
    ) -> seedbox_application::Result<ExecutionReport> {
        let attempt = self.calls.fetch_add(1, Ordering::SeqCst);
        // Only a spawning run's seed-range member runs another seed.
        assert!(
            request.seed == 123
                || (matches!(self.behavior, Behavior::Spawning) && request.seed == 124)
        );
        assert!(request.resume_checkpoint.is_none());
        assert!(request.output.is_dir());
        for (digest, path) in request.artifacts {
            assert_eq!(&ContentDigest::of(&std::fs::read(path)?), digest);
        }
        self.entered.notify_one();
        if matches!(self.behavior, Behavior::UntilCancelled) {
            seedbox_test_time::HangGuard::new(
                "wait for the fixture cancellation or socket signal",
                Duration::from_secs(60),
            )
            .wait_for(|| request.cancellation.is_cancelled().then_some(()))
            .unwrap();
        }
        if matches!(self.behavior, Behavior::WithWitness) && request.program.is_empty() {
            // Model one admitted interactive override. Replaying the exported
            // definition authors it directly and must not add it a second time.
            seedbox_artifacts::interventions::Journal::open(request.intervention_history.unwrap())?
                .append(seedbox_engine_protocol::intervention::Intervention {
                    request_id: "external".into(),
                    position: seedbox_engine_protocol::host_control::BoundaryPosition {
                        boundary_index: 1,
                        completed_rounds: 1,
                        simulated_time_ns: 10,
                    },
                    plan: seedbox_engine_protocol::control::Plan {
                        id: 1,
                        at_ns: 10,
                        deadline_ns: 510,
                        action: seedbox_api::FaultAction::ClockSkew {
                            handle: "clock-effect".into(),
                            machine: "oracle".into(),
                            offset_ns: Some(5),
                            max_offset_ns: None,
                        },
                    },
                })?;
        }
        if matches!(self.behavior, Behavior::MissingJournal) {
            std::fs::remove_file(request.intervention_history.unwrap())?;
        }
        Ok(ExecutionReport {
            reason: match self.behavior {
                Behavior::MissingWitness
                | Behavior::WithWitness
                | Behavior::ChangingWitness
                | Behavior::MissingJournal
                | Behavior::Spawning => StopReason::Completed,
                Behavior::BackendError => StopReason::Error,
                Behavior::UntilCancelled => StopReason::Cancelled,
            },
            workload_exit: if matches!(self.behavior, Behavior::UntilCancelled) {
                None
            } else {
                Some(WorkloadExit {
                    service: "oracle".into(),
                    code: 0,
                })
            },
            machines: if matches!(self.behavior, Behavior::Spawning) {
                vec!["oracle".into(), "replica".into()]
            } else {
                vec![]
            },
            detail: matches!(self.behavior, Behavior::BackendError)
                .then(|| "host fixture: interaction witness unavailable".into()),
            witness: match self.behavior {
                Behavior::WithWitness | Behavior::MissingJournal | Behavior::Spawning => {
                    Some(ContentDigest::of(b"host fixture witness"))
                }
                Behavior::ChangingWitness => Some(ContentDigest::of(&attempt.to_le_bytes())),
                _ => None,
            },
            full_state: None,
            faults: if matches!(self.behavior, Behavior::Spawning) {
                [(SPAWN_ACTION, 5), ("crash", 7)]
                    .into_iter()
                    .map(|(action, at)| FaultEvent {
                        requested_at_ns: at,
                        applied_at_ns: at,
                        service: "replica".into(),
                        action: action.into(),
                        detail: String::new(),
                    })
                    .collect()
            } else {
                Vec::new()
            },
            host_wait_ns: 0,
            simulated_time_ns: Some(42),
            properties: None,
        })
    }
    fn retain_spawned(
        &self,
        inputs: &mut PreparedInputs,
        _: &std::path::Path,
        store: &ContentStore,
    ) -> seedbox_application::Result<bool> {
        if !matches!(self.behavior, Behavior::Spawning) {
            return Ok(false);
        }
        let manifest = store.put(SPAWNED_MANIFEST)?;
        Ok(inputs
            .auxiliary
            .insert("driver-world/manifest".into(), manifest.clone())
            != Some(manifest))
    }
}

/// A resolved Driver-world submission whose retained closure names the
/// inert catalogue binary as its executable and manifest.
fn driver_world_request(id: &str) -> seedbox_api::SubmitRequest {
    let mut request = test_support::resolved_request(id);
    let seedbox_api::InputSource::Resolved { definition } = &mut request.spec.inputs else {
        unreachable!()
    };
    let binary = ContentDigest::of(b"catalogue-only-binary");
    let execution = &mut definition.runtime.execution;
    execution["semantic_parameters"]["engine"] = serde_json::json!({
        "kind": "driver-world-v1",
        "simulator_version": "host-fixture",
        "host_os": "host-fixture",
        "host_arch": "host-fixture",
        "guest_arch": seedbox_driver_execution::driver_world::platform::architecture_name(
            definition.architecture,
        ),
        "engine_timebase": "host-fixture",
    });
    execution["driver_world"] =
        serde_json::json!({"manifest": binary, "executable": binary, "objects": []});
    request.spec = seedbox_api::SimulationSpec::resolved(definition.as_ref().clone()).unwrap();
    request
}

struct HostService {
    _directory: tempfile::TempDir,
    client: Client,
    calls: Arc<AtomicUsize>,
    entered: Arc<Notify>,
    cancellation: CancellationToken,
    server: tokio::task::JoinHandle<Result<(), seedbox_server::execution::Error>>,
    _cancel_on_drop: CancelOnDrop,
}
// A failed assertion must also release a waiting fixture executor.
struct CancelOnDrop(CancellationToken);
impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

impl HostService {
    async fn start(behavior: Behavior) -> Self {
        let directory = tempfile::tempdir().unwrap();
        let store = ContentStore::new(directory.path().join("store"));
        // Match test_support::resolved_request's complete catalogue fixture closure.
        // These inert bytes are materialized for the host executor, never booted.
        store.put(b"catalogue-only-binary").unwrap();
        let manager = Arc::new(Manager::new(Catalogue::in_memory()));
        let calls = Arc::new(AtomicUsize::new(0));
        let entered = Arc::new(Notify::new());
        let service = Arc::new(
            ExecutionService::new(
                manager.clone(),
                directory.path().join("execution"),
                store,
                Arc::new(FixtureProvider {
                    calls: calls.clone(),
                    entered: entered.clone(),
                    behavior,
                }),
            )
            .unwrap(),
        );
        let cancellation = CancellationToken::default();
        let socket = directory.path().join("api.sock");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let server = tokio::spawn(seedbox_server::serve(
            listener,
            manager.clone(),
            service,
            NonZeroUsize::new(1).unwrap(),
            cancellation.clone(),
        ));
        let client = Client::connect_to(&socket).unwrap();
        Self {
            _directory: directory,
            client,
            calls,
            entered,
            _cancel_on_drop: CancelOnDrop(cancellation.clone()),
            cancellation,
            server,
        }
    }
    async fn completed(&self, id: &seedbox_api::SimulationId) -> seedbox_api::Simulation {
        completed(&self.client, id).await
    }
    async fn shutdown(self) {
        self.cancellation.cancel();
        self.server.await.unwrap().unwrap();
    }
}

async fn completed(client: &Client, id: &seedbox_api::SimulationId) -> seedbox_api::Simulation {
    let mut stream = client.watch(id).await.unwrap();
    while let Some(resource) = stream.next().await {
        let resource = resource.unwrap();
        if resource.status.phase == Phase::Completed {
            return resource;
        }
    }
    panic!("watch closed before completion")
}

/// A service given an executables directory materializes the engine there,
/// not under its own root, and a later service over the same directory (the
/// next server session, with a store that has no memory of the copy) runs
/// the same file.
#[tokio::test]
async fn services_given_one_executables_directory_run_one_engine_file() {
    use std::os::unix::fs::MetadataExt;
    tokio::time::timeout(Duration::from_secs(60), async {
        let directory = tempfile::tempdir().unwrap();
        let executables = directory.path().join("executables");
        let engine = executables.join(ContentDigest::of(b"catalogue-only-binary").hex());
        let mut inodes = Vec::new();
        for session in ["first", "second"] {
            let store = ContentStore::new(directory.path().join("store"));
            store.put(b"catalogue-only-binary").unwrap();
            let manager = Arc::new(Manager::new(Catalogue::in_memory()));
            let root = directory.path().join(session);
            let service = Arc::new(
                ExecutionService::new(
                    manager.clone(),
                    root.clone(),
                    store,
                    Arc::new(FixtureProvider {
                        calls: Arc::default(),
                        entered: Arc::new(Notify::new()),
                        behavior: Behavior::WithWitness,
                    }),
                )
                .unwrap()
                .with_executables(executables.clone()),
            );
            let cancellation = CancellationToken::default();
            let _cancel_on_drop = CancelOnDrop(cancellation.clone());
            let socket = root.join("api.sock");
            let listener = tokio::net::UnixListener::bind(&socket).unwrap();
            let server = tokio::spawn(seedbox_server::serve(
                listener,
                manager,
                service,
                NonZeroUsize::new(1).unwrap(),
                cancellation.clone(),
            ));
            let client = Client::connect_to(&socket).unwrap();
            let accepted = client.submit(&driver_world_request(session)).await.unwrap();
            let run = completed(&client, &accepted.metadata.id).await;
            assert_eq!(run.status.verdict(), TestVerdict::Passed);
            assert!(!root.join("executables").exists());
            inodes.push(std::fs::metadata(&engine).unwrap().ino());
            cancellation.cancel();
            server.await.unwrap().unwrap();
        }
        assert_eq!(inodes[0], inodes[1]);
    })
    .await
    .expect("host executables run exceeded its hang guard");
}

#[test]
fn retained_old_and_new_engines_with_different_policy_digests_are_not_comparable() {
    use seedbox_application::orchestration::{LogPolicy, Outcome, RunIdentity, RunRecord};

    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("execution");
    let store = ContentStore::new(directory.path().join("store"));
    store.put(b"catalogue-only-binary").unwrap();
    let manager = Arc::new(Manager::new(Catalogue::in_memory()));
    let service = ExecutionService::new(
        manager.clone(),
        root.clone(),
        store.clone(),
        Arc::new(FixtureProvider {
            calls: Arc::new(AtomicUsize::new(0)),
            entered: Arc::new(Notify::new()),
            behavior: Behavior::MissingWitness,
        }),
    )
    .unwrap();
    let mut retained = Vec::new();
    for (name, engine, policy) in [
        ("old", b"old-engine".as_slice(), b"old-policy".as_slice()),
        ("new", b"new-engine".as_slice(), b"new-policy".as_slice()),
    ] {
        let mut request = test_support::resolved_request(name);
        let seedbox_api::InputSource::Resolved { definition } = &mut request.spec.inputs else {
            panic!("expected complete retained inputs");
        };
        definition.runtime.execution["backend"] = "driver-pv".into();
        definition.runtime.execution["semantic_parameters"]["engine"] = serde_json::to_value(
            seedbox_driver_execution::driver_world::DriverExecutor::descriptor(
                seedbox_driver_execution::driver_world::platform::architecture_name(
                    definition.architecture,
                ),
            ),
        )
        .unwrap();
        definition.runtime.execution["driver_world"] = serde_json::json!({
            "manifest": store.put(b"metadata-only Driver manifest").unwrap(),
            "executable": store.put(engine).unwrap(),
            "objects": [],
        });
        let prepared = seedbox_application::definition::prepared(definition, &store).unwrap();
        let identity = RunIdentity {
            version: seedbox_artifacts::record::FORMAT_VERSION,
            seed: 123,
            configuration: request.spec.configuration.clone(),
            inputs: prepared.clone(),
            program: Vec::new(),
        };
        let record = RunRecord {
            run_id: ContentDigest::of(&serde_json::to_vec(&identity).unwrap()),
            attempt: name.into(),
            identity,
            log_policy: LogPolicy::default(),
            omitted_logs: Default::default(),
            outcome: Outcome::Pass,
            report: Some(ExecutionReport {
                reason: StopReason::Completed,
                workload_exit: Some(WorkloadExit {
                    service: "oracle".into(),
                    code: 0,
                }),
                machines: vec![],
                detail: None,
                witness: Some(ContentDigest::of(policy)),
                full_state: None,
                faults: Vec::new(),
                host_wait_ns: 0,
                simulated_time_ns: None,
                properties: None,
            }),
            error: None,
            logs: Default::default(),
        };
        let definition = definition.clone();
        let (resource, _) = manager.submit(request).unwrap();
        let id = resource.metadata.id;
        manager
            .retain_result(&id, definition, record.clone())
            .unwrap();
        manager
            .update(&id, |resource| {
                resource.status.phase = Phase::Completed;
                resource.status.oracle_exit_code = Some(0);
                resource.status.termination = Some(ExecutionTermination::OracleExited);
            })
            .unwrap();
        retained.push((id, record));
    }
    let [(old_id, old), (new_id, new)] = retained.as_slice() else {
        unreachable!();
    };
    assert_ne!(
        old.identity.inputs.executable().unwrap(),
        new.identity.inputs.executable().unwrap()
    );
    assert_eq!(
        old.identity.inputs.profile.semantic_parameters,
        new.identity.inputs.profile.semantic_parameters
    );
    // The digest-only comparator would call this MISMATCH, not missing evidence.
    // The real service must establish input compatibility before reporting it.
    let evidence = seedbox_artifacts::record::compare((old_id, old), (new_id, new));
    assert_eq!(evidence.status, ComparisonStatus::Mismatch);
    assert_eq!(evidence.witness_matches, Some(false));
    assert_eq!(
        service.compare(old_id, old_id).unwrap().status,
        ComparisonStatus::Match
    );
    let comparison = service.compare(old_id, new_id).unwrap();
    assert_eq!(comparison.status, ComparisonStatus::NotComparable);
    assert_eq!(comparison.witness_matches, Some(false));
    assert_eq!(
        service.compare(new_id, old_id).unwrap().status,
        ComparisonStatus::NotComparable
    );
}

#[tokio::test]
async fn public_dispatch_retains_oracle_and_missing_witness_errors_without_comparability() {
    tokio::time::timeout(Duration::from_secs(60), async {
        for (behavior, diagnostic) in [
            (
                Behavior::MissingWitness,
                "completed workload is missing its execution witness",
            ),
            (
                Behavior::BackendError,
                "host fixture: interaction witness unavailable",
            ),
        ] {
            let host = HostService::start(behavior).await;
            let request = test_support::resolved_request("host-execution");
            let accepted = host.client.submit(&request).await.unwrap();
            let id = &accepted.metadata.id;
            let completed = host.completed(id).await;
            assert_eq!(completed.status.oracle_exit_code, Some(0));
            assert_eq!(completed.status.verdict(), TestVerdict::Passed);
            assert!(matches!(&completed.status.termination,
                Some(ExecutionTermination::Error { message }) if message.contains(diagnostic)));
            assert_eq!(host.calls.load(Ordering::SeqCst), 1);
            // Idempotent transport retries never dispatch a second execution.
            assert_eq!(host.client.submit(&request).await.unwrap().metadata.id, *id);
            let comparison = host.client.compare(id, id).await.unwrap();
            assert_eq!(comparison.status, ComparisonStatus::NotComparable);
            assert_eq!(comparison.witness_matches, None);
            let before = host.client.describe(id).await.unwrap();
            let _ = host.client.world(id).await.unwrap();
            let _ = host.client.timeline(id).await.unwrap();
            let mut events = host.client.events_with(id, false).await.unwrap();
            let mut history = Vec::new();
            while let Some(delivery) = events.next().await {
                match delivery.unwrap() {
                    seedbox_api::EventDelivery::Event { observation, .. } => history.push(observation.event),
                    seedbox_api::EventDelivery::Closed => {},
                    seedbox_api::EventDelivery::Gap { .. } => panic!("unexpected host fixture event gap"),
                }
            }
            assert!(history.contains(&seedbox_api::EventKind::OracleExited { code: 0 }));
            assert!(history.contains(&seedbox_api::EventKind::ExecutionTerminated {
                termination: completed.status.termination.clone().unwrap(),
            }));
            let mut logs = host.client.logs_with(id, "oracle", false).await.unwrap();
            // There is intentionally no worker observation transport in this
            // fixture. Its absent final watermark must stay visible to readers.
            assert_eq!(logs.next().await.unwrap().unwrap(), seedbox_api::LogDelivery::Entry {
                sequence: 1, entry: seedbox_api::LogEntry::SourceUnavailable,
            });
            assert_eq!(logs.next().await.unwrap().unwrap(), seedbox_api::LogDelivery::Closed);
            assert!(logs.next().await.is_none());
            assert!(host.client.checkpoints(id).await.unwrap().is_empty());
            assert_eq!(host.client.describe(id).await.unwrap(), before);
            assert_eq!(host.calls.load(Ordering::SeqCst), 1);
            assert!(matches!(
                host.client.checkpoint_definition(id, "uncaptured").await,
                Err(Error::Rejected {
                    code: ErrorCode::InvalidRequest,
                    message,
                }) if message == "invalid catalogue record: checkpoint uncaptured has not been captured"
            ));
            assert!(matches!(
                host.client
                    .request_control::<seedbox_api::ControlReceipt>(
                        id,
                        &seedbox_api::ControlRequest {
                            request_id: "terminal-step".into(),
                            command: seedbox_api::ControlCommand::Step,
                        }
                    )
                    .await,
                Err(Error::Rejected {
                    code: ErrorCode::Conflict,
                    ..
                })
            ));
            assert_eq!(host.client.stop(id).await.unwrap().status, before.status);
            // Reusing the frozen public definition reruns the same host inputs;
            // absent witnesses remain NOT_COMPARABLE rather than becoming MATCH.
            let derived = host
                .client
                .derive(
                    id,
                    &seedbox_api::DeriveRequest {
                        request_id: "derive-host".into(),
                        source_created_at_unix_ms: before.metadata.created_at_unix_ms,
                        included: Vec::new(),
                        start_paused: false,
                    },
                )
                .await
                .unwrap();
            let repeated = host.completed(&derived.metadata.id).await;
            assert_eq!(repeated.status.verdict(), TestVerdict::Passed);
            assert_eq!(repeated.status.termination, completed.status.termination);
            assert_eq!(host.calls.load(Ordering::SeqCst), 2);
            assert_eq!(
                host.client
                    .compare(id, &derived.metadata.id)
                    .await
                    .unwrap()
                    .status,
                ComparisonStatus::NotComparable
            );
            host.client.delete(id).await.unwrap();
            // The derived definition owns its closure; removing its source must
            // not remove the descendant or erase its retained evidence error.
            assert_eq!(
                host.client
                    .describe(&derived.metadata.id)
                    .await
                    .unwrap()
                    .status,
                repeated.status
            );
            host.client.delete(&derived.metadata.id).await.unwrap();
            assert!(matches!(
                host.client.describe(id).await,
                Err(Error::Rejected {
                    code: ErrorCode::NotFound,
                    ..
                })
            ));
            host.shutdown().await;
        }
    })
    .await
    .expect("host service dispatch did not finish before the infrastructure hang guard expired");
}

// These are synthetic witnesses for comparison composition, not proof of native determinism.
#[tokio::test]
async fn interactive_fault_replays_via_resolved_definition() {
    tokio::time::timeout(Duration::from_secs(60), async {
        let host = HostService::start(Behavior::WithWitness).await;
        let source = host
            .client
            .submit(&test_support::resolved_request("interactive-host-fixture"))
            .await
            .unwrap();
        host.completed(&source.metadata.id).await;
        let recorded = host.client.describe(&source.metadata.id).await.unwrap();
        assert!(matches!(
            recorded.spec.inputs,
            seedbox_api::InputSource::Resolved { .. }
        ));
        assert_eq!(
            recorded.spec.program,
            vec![seedbox_spec::definition::Override {
                id: "external".into(),
                at_ns: 10,
                timeout_ns: 500,
                action: serde_json::to_value(seedbox_api::FaultAction::ClockSkew {
                    handle: "clock-effect".into(),
                    machine: "oracle".into(),
                    offset_ns: Some(5),
                    max_offset_ns: None,
                })
                .unwrap(),
            }]
        );
        let source_runs = host
            ._directory
            .path()
            .join("execution/runs")
            .join(source.metadata.id.as_str());
        let attempt = std::fs::read_dir(source_runs.join("attempts"))
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        let sealed = seedbox_application::orchestration::inspect(&attempt).unwrap();
        let portable: Vec<_> = sealed
            .identity
            .program
            .iter()
            .map(|input| seedbox_spec::definition::Override {
                id: input.key.clone(),
                at_ns: input.at_ns,
                timeout_ns: input.timeout_ns,
                action: serde_json::to_value(&input.action).unwrap(),
            })
            .collect();
        assert_eq!(
            portable, recorded.spec.program,
            "journal sealing and definition export must produce the same program"
        );
        // Replay needs only the resolved definition and its binary closure.
        std::fs::remove_dir_all(source_runs).unwrap();
        let replay = host
            .client
            .submit_definition(&serde_json::to_value(&recorded).unwrap(), false)
            .await
            .unwrap();
        host.completed(&replay.metadata.id).await;
        let replayed = host.client.describe(&replay.metadata.id).await.unwrap();
        assert_eq!(replayed.spec, recorded.spec);
        let comparison = host
            .client
            .compare(&source.metadata.id, &replay.metadata.id)
            .await
            .unwrap();
        assert_eq!(comparison.status, ComparisonStatus::Match);
        assert_eq!(comparison.witness_matches, Some(true));
        assert_eq!(host.calls.load(Ordering::SeqCst), 2);
        // Seed exploration can still reuse preparation for an independent program,
        // even when the source's live journal and attempt no longer exist.
        let mut prepared = test_support::resolved_request("prepared-host-fixture");
        prepared.spec = recorded.spec.clone();
        prepared.spec.inputs = seedbox_api::InputSource::Prepared {
            simulation: source.metadata.id.clone(),
        };
        prepared.spec.program[0].id = "independent-program".into();
        let expected = prepared.spec.program.clone();
        let fresh = host.client.submit(&prepared).await.unwrap();
        host.completed(&fresh.metadata.id).await;
        assert_eq!(
            host.client
                .describe(&fresh.metadata.id)
                .await
                .unwrap()
                .spec
                .program,
            expected
        );
        assert_eq!(host.calls.load(Ordering::SeqCst), 3);
        host.shutdown().await;
    })
    .await
    .expect("interactive host fixture exceeded its hang guard");
}

fn driver_closure(spec: &seedbox_api::SimulationSpec) -> &serde_json::Value {
    let seedbox_api::InputSource::Resolved { definition } = &spec.inputs else {
        panic!("a run records its resolved definition")
    };
    &definition.runtime.execution["driver_world"]
}

fn manifest(contents: &[u8]) -> serde_json::Value {
    serde_json::to_value(ContentDigest::of(contents)).unwrap()
}

// A spawned machine is absent from the configuration and the initial
// guests, and joins the run's own retained closure only after it stops.
// The catalogue keeps the submitted definition; describing the run adds
// the closure, so its replay boots the spawned machine.
#[tokio::test]
async fn spawning_run_completes_and_its_definition_replays_the_spawned_machine() {
    tokio::time::timeout(Duration::from_secs(60), async {
        let host = HostService::start(Behavior::Spawning).await;
        let source = host
            .client
            .submit(&driver_world_request("spawning-host-fixture"))
            .await
            .unwrap();
        let completed = host.completed(&source.metadata.id).await;
        assert_eq!(
            completed.status.termination,
            Some(ExecutionTermination::OracleExited)
        );
        assert_eq!(completed.status.verdict(), TestVerdict::Passed);
        assert_eq!(
            driver_closure(&completed.spec)["manifest"],
            manifest(b"catalogue-only-binary")
        );
        let recorded = host.client.describe(&source.metadata.id).await.unwrap();
        assert_eq!(
            driver_closure(&recorded.spec)["manifest"],
            manifest(SPAWNED_MANIFEST)
        );
        let replay = host
            .client
            .submit_definition(&serde_json::to_value(&recorded).unwrap(), false)
            .await
            .unwrap();
        let replayed = host.completed(&replay.metadata.id).await;
        assert_eq!(replayed.status.verdict(), TestVerdict::Passed);
        assert_eq!(replayed.spec, recorded.spec);
        assert_eq!(
            host.client
                .compare(&source.metadata.id, &replay.metadata.id)
                .await
                .unwrap()
                .status,
            ComparisonStatus::Match
        );
        host.shutdown().await;
    })
    .await
    .expect("spawning host fixture exceeded its hang guard");
}

// A seed-range member's inputs are the source's submitted definition, never
// what the source run's spawns added to its own record.
#[tokio::test]
async fn seed_range_members_of_a_spawning_run_start_from_its_submitted_definition() {
    tokio::time::timeout(Duration::from_secs(60), async {
        let host = HostService::start(Behavior::Spawning).await;
        let request = driver_world_request("spawning-seed-range");
        let range = host
            .client
            .submit_seeds(&seedbox_api::SeedRangeRequest {
                options: request.options,
                metadata: request.metadata,
                request_id: request.request_id,
                spec: request.spec,
                count: 2,
            })
            .await
            .unwrap();
        let source = host.completed(&range.source).await;
        assert_eq!(source.status.verdict(), TestVerdict::Passed);
        let recorded = host.client.describe(&range.source).await.unwrap();
        assert_eq!(
            driver_closure(&recorded.spec)["manifest"],
            manifest(SPAWNED_MANIFEST)
        );
        // Each fixture execution signals its entry; a member is admitted
        // before it executes.
        let member = loop {
            let status = host.client.seed_range(&range.source).await.unwrap();
            if let Some(member) = status.members.get(1) {
                break member.metadata.id.clone();
            }
            host.entered.notified().await;
        };
        let member = host.completed(&member).await;
        assert_eq!(member.spec.seed, Some(124));
        assert_eq!(driver_closure(&member.spec), driver_closure(&source.spec));
        assert_eq!(
            driver_closure(&member.spec)["manifest"],
            manifest(b"catalogue-only-binary")
        );
        host.shutdown().await;
    })
    .await
    .expect("spawning seed-range host fixture exceeded its hang guard");
}

// These are synthetic witnesses for comparison composition, not proof of native determinism.
#[tokio::test]
async fn completed_comparison_uses_owned_evidence_not_attempt_files() {
    tokio::time::timeout(Duration::from_secs(60), async {
        for behavior in [Behavior::WithWitness, Behavior::ChangingWitness] {
            let host = HostService::start(behavior).await;
            let accepted = host
                .client
                .submit(&test_support::resolved_request("compare-host"))
                .await
                .unwrap();
            host.completed(&accepted.metadata.id).await;
            let baseline = host.client.describe(&accepted.metadata.id).await.unwrap();
            if matches!(behavior, Behavior::WithWitness) {
                assert_eq!(baseline.spec.program.len(), 1);
            }
            let replay = host
                .client
                .submit_definition(&serde_json::to_value(&baseline).unwrap(), false)
                .await
                .unwrap();
            host.completed(&replay.metadata.id).await;
            let mut changed = test_support::resolved_request("changed-input");
            let seedbox_api::InputSource::Resolved { definition } = &mut changed.spec.inputs else {
                unreachable!()
            };
            definition.network.latency_ns += 1;
            changed.spec =
                seedbox_api::SimulationSpec::resolved(definition.as_ref().clone()).unwrap();
            let changed = host.client.submit(&changed).await.unwrap();
            host.completed(&changed.metadata.id).await;
            // No retained-input pointer, attempt manifest or journal remains.
            // Completed comparison must not reconstruct its evidence from any of them.
            std::fs::remove_dir_all(host._directory.path().join("execution/inputs")).unwrap();
            std::fs::remove_dir_all(host._directory.path().join("execution/runs")).unwrap();
            let comparison = host
                .client
                .compare(&baseline.metadata.id, &replay.metadata.id)
                .await
                .unwrap();
            assert_eq!(
                comparison.status,
                if matches!(behavior, Behavior::WithWitness) {
                    ComparisonStatus::Match
                } else {
                    ComparisonStatus::Mismatch
                }
            );
            assert_eq!(
                host.client
                    .compare(&baseline.metadata.id, &changed.metadata.id)
                    .await
                    .unwrap()
                    .status,
                ComparisonStatus::NotComparable
            );
            host.shutdown().await;
        }
    })
    .await
    .expect("host comparison exceeded its hang guard");
}

#[tokio::test]
async fn comparing_with_an_unknown_simulation_is_not_found() {
    tokio::time::timeout(Duration::from_secs(60), async {
        let host = HostService::start(Behavior::WithWitness).await;
        let accepted = host
            .client
            .submit(&test_support::resolved_request("compare-known"))
            .await
            .unwrap();
        host.completed(&accepted.metadata.id).await;
        let known = &accepted.metadata.id;
        let unknown: seedbox_api::SimulationId = "23456789".parse().unwrap();
        for (baseline, simulation) in [(known, &unknown), (&unknown, known)] {
            let error = host.client.compare(baseline, simulation).await.unwrap_err();
            assert!(
                matches!(&error, Error::Rejected { code: ErrorCode::NotFound, message }
                    if *message == format!("simulation not found: {unknown}")),
                "{error}"
            );
        }
        host.shutdown().await;
    })
    .await
    .expect("unknown comparison exceeded its hang guard");
}

#[tokio::test]
async fn missing_final_journal_completes_with_explicit_error_and_no_comparable_evidence() {
    tokio::time::timeout(Duration::from_secs(60), async {
        let host = HostService::start(Behavior::MissingJournal).await;
        let accepted = host.client.submit(&test_support::resolved_request("missing-journal")).await.unwrap();
        let completed = host.completed(&accepted.metadata.id).await;
        assert!(matches!(completed.status.termination, Some(ExecutionTermination::Error { ref message }) if message.contains("intervention history not found")), "{:?}", completed.status.termination);
        assert_eq!(host.client.compare(&accepted.metadata.id, &accepted.metadata.id).await.unwrap().status, ComparisonStatus::NotComparable);
        host.shutdown().await;
    }).await.expect("missing journal finalization exceeded its hang guard");
}

#[tokio::test]
async fn public_stop_and_service_shutdown_cancel_dispatched_host_execution() {
    tokio::time::timeout(Duration::from_secs(60), async {
        for shutdown in [false, true] {
            let host = HostService::start(Behavior::UntilCancelled).await;
            let accepted = host
                .client
                .submit(&test_support::resolved_request("cancel-host"))
                .await
                .unwrap();
            host.entered.notified().await;
            let control = seedbox_api::ControlRequest {
                request_id: "pending-step".into(),
                command: seedbox_api::ControlCommand::Step,
            };
            assert_eq!(
                host.client
                    .request_control::<seedbox_api::ControlReceipt>(&accepted.metadata.id, &control)
                    .await
                    .unwrap()
                    .state,
                seedbox_api::ControlState::Accepted
            );
            // Subscribe before shutdown closes the listener. Graceful shutdown
            // must still deliver completion to an existing public observer.
            let mut observation = host.client.watch(&accepted.metadata.id).await.unwrap();
            if shutdown {
                host.cancellation.cancel();
            } else {
                host.client.stop(&accepted.metadata.id).await.unwrap();
            }
            let completed = loop {
                let resource = observation
                    .next()
                    .await
                    .expect("watch closed before completion")
                    .unwrap();
                if resource.status.phase == Phase::Completed {
                    break resource;
                }
            };
            assert!(observation.next().await.is_none());
            assert_eq!(
                completed.status.termination,
                Some(ExecutionTermination::Stopped)
            );
            assert_eq!(completed.status.verdict(), TestVerdict::Incomplete);
            assert_eq!(host.calls.load(Ordering::SeqCst), 1);
            if !shutdown {
                let receipt = host
                    .client
                    .control_receipt::<seedbox_api::ControlReceipt>(
                        &accepted.metadata.id,
                        "pending-step",
                    )
                    .await
                    .unwrap();
                assert_eq!(receipt.state, seedbox_api::ControlState::Interrupted);
                assert_eq!(
                    host.client
                        .request_control::<seedbox_api::ControlReceipt>(
                            &accepted.metadata.id,
                            &control
                        )
                        .await
                        .unwrap(),
                    receipt
                );
                host.client.delete(&accepted.metadata.id).await.unwrap();
            }
            host.shutdown().await;
        }
    })
    .await
    .expect(
        "host service cancellation did not finish before the infrastructure hang guard expired",
    );
}
