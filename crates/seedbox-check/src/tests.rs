mod source_cache;

use super::{policy::*, process::*, run::*};
use serde_json::json;
use std::{collections::VecDeque, fs, path::PathBuf, time::Duration};
#[derive(Default)]
struct Spy {
    jobs: Vec<Job>,
    replies: VecDeque<Outcome>,
}
impl Commands for Spy {
    fn execute(&mut self, job: &Job) -> std::io::Result<Outcome> {
        self.jobs.push(job.clone());
        Ok(self.replies.pop_front().unwrap_or_default())
    }
}
#[test]
fn check_runs_disable_incremental_without_mutating_caller_settings() {
    for setting in [None, Some("0"), Some("1")] {
        let mut environment = env(&[("CARGO_TARGET_DIR", "/agent-cache")]);
        if let Some(value) = setting {
            environment.insert("CARGO_INCREMENTAL".into(), value.into());
        }
        let c = Checks::new(Spy::default(), "/fixture".into(), environment.clone());
        let job = c.job("build", words(&["cargo", "build", "--locked"]));
        assert_eq!(job.environment["CARGO_INCREMENTAL"], "0");
        assert_eq!(job.environment["CARGO_TARGET_DIR"], "/agent-cache");
        assert_eq!(
            environment.get("CARGO_INCREMENTAL").map(String::as_str),
            setting
        );
    }
}
fn strings(values: &[&str]) -> Vec<String> {
    words(values)
}
fn env(values: &[(&str, &str)]) -> Environment {
    values
        .iter()
        .map(|(k, v)| ((*k).into(), (*v).into()))
        .collect()
}
fn fixture() -> Temporary {
    Temporary::in_directory(&std::env::temp_dir(), "seedbox-check-unit-").unwrap()
}
fn host() -> Host {
    let mut h = Host::local();
    h.system = "Linux".into();
    h.machine = "x86_64".into();
    h.kvm = Some(String::new());
    h.tools.extend(strings(&["nix", "podman"]));
    h.root_prefix = Some(vec![]);
    h
}
fn checks(root: &std::path::Path) -> Checks<Spy> {
    Checks::new(Spy::default(), root.into(), Environment::new())
}
fn suites(names: &[&str]) -> Vec<Suite> {
    expand(&strings(names)).unwrap()
}
// A cross-process readiness file is a publication event, not merely an inode.
// Keep incomplete contents private until same-directory rename publishes them.
fn publish_ready_file(
    path: &std::path::Path,
    contents: &[u8],
    pending_complete: impl FnOnce(&std::path::Path),
) {
    let pending = path.with_extension("pending");
    fs::write(&pending, contents).unwrap();
    pending_complete(&pending);
    fs::rename(pending, path).unwrap();
}
#[test]
fn readiness_is_published_only_after_complete_contents_are_written() {
    let t = fixture();
    let ready = t.0.join("ready");
    publish_ready_file(&ready, b"12345", |pending| {
        assert!(
            !ready.exists(),
            "a reader must not see the unpublished file"
        );
        assert_eq!(fs::read(pending).unwrap(), b"12345");
    });
    assert_eq!(
        fs::read_to_string(&ready).unwrap().parse::<u32>().unwrap(),
        12345
    );
    assert!(!ready.with_extension("pending").exists());
}
fn artifact(path: &std::path::Path, name: &str, test: bool) -> String {
    json!({"reason":"compiler-artifact","executable":path,"target":{"name":name},"profile":{"test":test}}).to_string()
}

#[test]
fn test_machine_suites_are_explicit_and_require_inputs() {
    let temp = fixture();
    let root = &temp.0;
    let h = host();
    assert_eq!(
        suites(&["machine-tcg"]),
        [Suite::Portable, Suite::MachineTcg]
    );
    assert!(!suites(&["linux"]).contains(&Suite::MachineTcg));
    let missing = requirements(Suite::MachineTcg, &h, &Environment::new(), root);
    for key in machine_inputs(Suite::MachineTcg) {
        assert!(missing.iter().any(|r| r.contains(&key)), "{key}");
    }
    assert!(!missing.iter().any(|r| r.contains("/dev/kvm")));
    for key in machine_inputs(Suite::MachinePv) {
        assert!(
            requirements(Suite::MachinePv, &h, &Environment::new(), root)
                .iter()
                .any(|r| r.contains(&key))
        );
    }
    let mut arm = h.clone();
    arm.machine = "aarch64".into();
    assert!(
        requirements(Suite::MachineTcg, &arm, &Environment::new(), root)
            .contains(&"requires Linux x86-64".into())
    );
    let mut denied = h.clone();
    denied.kvm = Some("denied".into());
    assert!(
        requirements(Suite::MachinePv, &denied, &Environment::new(), root)
            .iter()
            .any(|r| r.contains("/dev/kvm"))
    );
    let executable = root.join("input");
    install_executable(&executable, "fixture");
    let mut inputs = Environment::new();
    for key in machine_inputs(Suite::MachineTcg) {
        let path = if key.ends_with("_ASSETS") || key == "SEEDBOX_TCG_LINUX" {
            root
        } else {
            &executable
        };
        inputs.insert(key, path.to_string_lossy().into());
    }
    // The public-service tests need the normal runtime package as well.
    assert_eq!(
        requirements(Suite::MachineTcg, &denied, &inputs, root),
        [format!(
            "{SERVICE_RUNTIME} is missing; run cargo xtask build-assets"
        )]
    );
    fs::create_dir_all(root.join("build/assets")).unwrap();
    fs::write(root.join(SERVICE_RUNTIME), "runtime").unwrap();
    assert!(requirements(Suite::MachineTcg, &denied, &inputs, root).is_empty());
    for key in ["SEEDBOX_TCG_ASSETS", "SEEDBOX_TCG_LINUX"] {
        let value = inputs.remove(key).unwrap();
        assert_eq!(
            requirements(Suite::MachineTcg, &denied, &inputs, root),
            [format!("set {key} to an existing directory")]
        );
        inputs.insert(key.into(), executable.to_string_lossy().into());
        assert_eq!(
            requirements(Suite::MachineTcg, &denied, &inputs, root),
            [format!("set {key} to an existing directory")]
        );
        inputs.insert(key.into(), value);
    }
    // Both suites need the explicit backend-neutral cpu-loop input; TCG
    // still needs no KVM to use it.
    assert!(machine_inputs(Suite::MachinePv).contains(&CPU_LOOP_FIXTURE.to_string()));
    let value = inputs.remove(CPU_LOOP_FIXTURE).unwrap();
    assert_eq!(
        requirements(Suite::MachineTcg, &denied, &inputs, root),
        [format!("set {CPU_LOOP_FIXTURE} to an existing file")]
    );
    inputs.insert(CPU_LOOP_FIXTURE.into(), value);
    for key in [
        "SEEDBOX_TCG_CLOCK_APPLICATION",
        "SEEDBOX_TCG_NETWORK_APPLICATION",
        "SEEDBOX_TCG_TERMINAL_APPLICATION",
        "SEEDBOX_PV_CLOCK_APPLICATION",
        "SEEDBOX_PV_NETWORK_APPLICATION",
    ] {
        let value = inputs.remove(key).unwrap();
        assert_eq!(
            requirements(Suite::MachineTcg, &denied, &inputs, root),
            [format!("set {key} to an existing file")]
        );
        inputs.insert(key.into(), root.to_string_lossy().into());
        assert_eq!(
            requirements(Suite::MachineTcg, &denied, &inputs, root),
            [format!("set {key} to an existing file")]
        );
        inputs.insert(key.into(), value);
    }
}
#[test]
fn test_raw_machine_requirements_do_not_acquire_etcd_oci_or_cli_inputs() {
    let temp = fixture();
    let runtime = temp.0.join(SERVICE_RUNTIME);
    fs::create_dir_all(runtime.parent().unwrap()).unwrap();
    fs::write(runtime, "runtime fixture").unwrap();
    let binary = temp.0.join("native-fixture");
    install_executable(&binary, "fixture");
    let mut no_engine = host();
    no_engine.tools.remove("podman");
    assert!(!no_engine.engine(&Environment::new()));
    for suite in [Suite::MachinePv, Suite::MachineTcg, Suite::PvTranslator] {
        let inputs: Environment = machine_inputs(suite)
            .into_iter()
            .map(|key| {
                assert_ne!(key, "SEEDBOX_ETCD_CLI");
                let path = if key.ends_with("_ASSETS") || key == "SEEDBOX_TCG_LINUX" {
                    &temp.0
                } else {
                    &binary
                };
                (key, path.to_string_lossy().into_owned())
            })
            .collect();
        assert!(requirements(suite, &no_engine, &inputs, &temp.0).is_empty());
    }
}

#[test]
fn translator_suite_runs_guest_fixtures_without_an_engine_or_retained_runtime() {
    let temp = fixture();
    let root = &temp.0;
    assert_eq!(
        suites(&["pv-translator-x86"]),
        [Suite::Portable, Suite::PvTranslator]
    );
    assert!(!suites(&["linux", "mac"]).contains(&Suite::PvTranslator));
    assert!(!Suite::PvTranslator.applications());
    // It submits no public service, so it needs no retained runtime package.
    assert!(service_targets(Suite::PvTranslator).is_empty());
    let h = host();
    let missing = requirements(Suite::PvTranslator, &h, &Environment::new(), root);
    assert!(!missing.iter().any(|r| r.contains(SERVICE_RUNTIME)));
    for key in machine_inputs(Suite::PvTranslator) {
        assert!(missing.iter().any(|r| r.contains(&key)), "{key}");
    }
    // The PV suite selects the same boundary cases through its unfiltered
    // ignored library run, so it declares their inputs too.
    for key in BOUNDARY_INPUTS {
        assert!(
            machine_inputs(Suite::MachinePv).contains(&key.to_string()),
            "{key}"
        );
    }
    let mut denied = h.clone();
    denied.kvm = Some("denied".into());
    assert!(
        requirements(Suite::PvTranslator, &denied, &Environment::new(), root)
            .iter()
            .any(|r| r.contains("/dev/kvm"))
    );
    let executable = root.join("input");
    install_executable(&executable, "fixture");
    let inputs: Environment = machine_inputs(Suite::PvTranslator)
        .into_iter()
        .map(|key| {
            let path = if key.ends_with("_ASSETS") {
                root
            } else {
                &executable
            };
            (key, path.to_string_lossy().into_owned())
        })
        .collect();
    assert!(requirements(Suite::PvTranslator, &h, &inputs, root).is_empty());
    let runs = machine_suite_runs(&suites(&["pv-translator-x86"]), &Environment::new(), root);
    assert_eq!(
        runs.iter()
            .map(|job| job.args.join(" "))
            .collect::<Vec<_>>(),
        [
            "cargo test -p seedbox-machine-pv --locked --lib -- --ignored machine::pv::boundary_tests::",
            "cargo test -p seedbox-machine-pv --locked --test pv_progress -- --ignored",
            "cargo test -p seedbox-driver --locked --test pv_instructions -- --ignored",
        ]
    );
    assert_eq!(
        runs.iter().map(|job| job.name.as_str()).collect::<Vec<_>>(),
        [
            "pv-translator-x86/seedbox-machine-pv/--lib/",
            "pv-translator-x86/seedbox-machine-pv/--test/pv_progress",
            "pv-translator-x86/seedbox-driver/--test/pv_instructions",
        ]
    );
    // One metered guest at a time by default; an explicit count still wins.
    for job in &runs {
        assert_eq!(job.environment["RUST_TEST_THREADS"], "1");
    }
    for job in machine_suite_runs(
        &suites(&["pv-translator-x86"]),
        &env(&[("RUST_TEST_THREADS", "4")]),
        root,
    ) {
        assert_eq!(job.environment["RUST_TEST_THREADS"], "4");
    }
}

#[test]
fn test_etcd_smoke_target_is_discovered_only_by_oci_linux_apps_feature() {
    let metadata = json!({"packages": [{"name":"renamed-cli",
        "metadata":{"seedbox-check":{"suites":{"linux-apps":["etcd-prep-tests"]}}},
        "features":{"etcd-prep-tests":[]}, "targets":[
        {"name":"etcd_service_native", "kind":["test"], "required-features":["etcd-prep-tests"]}
    ]}]});
    for (names, expected) in [
        (vec!["linux-apps"], vec!["etcd_service_native"]),
        (vec!["machine-pv-x86", "machine-tcg"], vec![]),
        (vec!["mac-apps"], vec![]),
    ] {
        let discovered = suite_test_targets(&metadata, &suites(&names)).unwrap();
        let targets: Vec<_> = discovered
            .into_iter()
            .flat_map(|tests| tests.targets)
            .collect();
        assert_eq!(targets, strings(&expected));
    }
}

#[test]
fn test_missing_tcg_list_exits_two_without_probing_kvm_or_building() {
    let temp = fixture();
    let mut c = checks(&temp.0);
    let o = options(strings(&["machine-tcg", "--list"])).unwrap();
    let observed = observe(&mut c, &o.suites).unwrap();
    assert!(c.commands.jobs.is_empty());
    assert_eq!(coordinate(&mut c, &observed, &o).unwrap(), 2);
    assert!(c.commands.jobs.is_empty());
}
#[test]
fn dynamorio_suite_is_unprivileged_native_and_requires_prepared_inputs() {
    let temp = fixture();
    let mut c = checks(&temp.0);
    let options = options(strings(&["dynamorio", "--list"])).unwrap();
    assert_eq!(options.suites, [Suite::Portable, Suite::Dynamorio]);
    let observed = observe(&mut c, &options.suites).unwrap();
    assert!(c.commands.jobs.is_empty(), "must not probe KVM or sudo");
    assert_eq!(coordinate(&mut c, &observed, &options).unwrap(), 2);
    assert!(
        c.commands.jobs.is_empty(),
        "missing fixtures fail before builds"
    );
    let mut h = host();
    h.kvm = None;
    h.tools.clear();
    h.root_prefix = None;
    let release_only = env(&[("SEEDBOX_DYNAMORIO_FIXTURES", temp.0.to_str().unwrap())]);
    fs::create_dir_all(temp.0.join("bin")).unwrap();
    fs::create_dir_all(temp.0.join("runtime/bin64")).unwrap();
    fs::create_dir_all(temp.0.join("lib")).unwrap();
    install_executable(&temp.0.join("runtime/bin64/drrun"), "fixture");
    install_executable(&temp.0.join("bin/application"), "fixture");
    fs::write(temp.0.join("lib/libpreserve.so"), "fixture").unwrap();
    assert!(requirements(Suite::Dynamorio, &h, &release_only, &temp.0)
        .iter()
        .any(|reason| reason.contains("SEEDBOX_DYNAMORIO_DEBUG_FIXTURES")));
    fs::create_dir_all(temp.0.join("runtime/lib64/debug")).unwrap();
    fs::write(
        temp.0.join("runtime/lib64/debug/libdynamorio.so"),
        "fixture",
    )
    .unwrap();
    install_executable(&temp.0.join("bin/unix-supervisor"), "fixture");
    install_executable(&temp.0.join("bin/unix-signal-models-itimer"), "fixture");
    assert!(
        requirements(Suite::Dynamorio, &h, &release_only, &temp.0)
            .iter()
            .any(|reason| reason.contains("SEEDBOX_DYNAMORIO_DEBUG_FIXTURES")),
        "release input never implicitly supplies debug fixtures"
    );
    let env = env(&[
        ("SEEDBOX_DYNAMORIO_FIXTURES", temp.0.to_str().unwrap()),
        ("SEEDBOX_DYNAMORIO_DEBUG_FIXTURES", temp.0.to_str().unwrap()),
    ]);
    h.machine = "aarch64".into();
    assert!(requirements(Suite::Dynamorio, &h, &env, &temp.0)
        .iter()
        .any(|reason| reason.contains("unix-lifecycle_model")));
    install_executable(&temp.0.join("bin/unix-lifecycle_model"), "fixture");
    for arch in ["x86_64", "aarch64"] {
        h.machine = arch.into();
        assert!(requirements(Suite::Dynamorio, &h, &env, &temp.0).is_empty());
    }
    h.system = "Darwin".into();
    assert!(requirements(Suite::Dynamorio, &h, &env, &temp.0)
        .contains(&"requires Linux x86-64 or ARM64".into()));
}

#[test]
fn test_default_is_portable_only() {
    assert_eq!(options(vec![]).unwrap().suites, [Suite::Portable]);
    assert_eq!(suites(&["portable"]), [Suite::Portable]);
}
#[test]
fn test_groups_and_implied_suites_expand_in_documented_order() {
    for (names, expected) in [
        (
            &["linux"][..],
            vec![Suite::Portable, Suite::LinuxOci, Suite::LinuxApps],
        ),
        (&["mac"][..], vec![Suite::Portable, Suite::MacApps]),
        (&["mac-apps"][..], vec![Suite::Portable, Suite::MacApps]),
    ] {
        assert_eq!(suites(names), expected);
    }
    assert_eq!(
        suites(&["linux-apps", "portable", "linux-oci", "linux-apps"]),
        suites(&["linux-oci", "linux-apps"])
    );
    for retired in ["linux-kvm", "linux-guests", "mac-hvf", "mac-guests"] {
        assert!(expand(&strings(&[retired])).is_err(), "{retired}");
    }
}
#[test]
fn test_workspace_suite_targets_preserve_portable_linux_mac_and_pause_selection() {
    use seedbox_exec::Guarded;
    let output = std::process::Command::new(env!("CARGO"))
        .current_dir(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../.."))
        .args([
            "metadata",
            "--no-deps",
            "--format-version=1",
            "--locked",
            "--offline",
        ])
        .guarded_output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let metadata = serde_json::from_slice(&output.stdout).unwrap();
    for names in [vec!["portable"], vec!["machine-pv-x86", "machine-tcg"]] {
        assert!(suite_test_targets(&metadata, &suites(&names))
            .unwrap()
            .is_empty());
    }
    for (names, expected) in [
        (
            vec!["dynamorio"],
            vec![SuiteTests {
                package: "seedbox-machine".into(),
                features: strings(&["dynamorio-tests"]),
                targets: strings(&["dynamorio"]),
            }],
        ),
        (
            vec!["dynamorio-isolated"],
            vec![SuiteTests {
                package: "seedbox-machine".into(),
                features: strings(&["dynamorio-isolated-tests"]),
                targets: strings(&["dynamorio_isolated"]),
            }],
        ),
        (
            vec!["linux"],
            vec![
                SuiteTests {
                    package: "seedbox".into(),
                    features: strings(&["application-tests", "etcd-prep-tests"]),
                    targets: strings(&["applications", "etcd_service_native"]),
                },
                SuiteTests {
                    package: "seedbox-application".into(),
                    features: strings(&["oci-tests"]),
                    targets: strings(&["oci_engine"]),
                },
            ],
        ),
        (
            vec!["mac"],
            vec![SuiteTests {
                package: "seedbox".into(),
                features: strings(&["application-tests"]),
                targets: strings(&["applications"]),
            }],
        ),
        (
            vec!["linux-pause"],
            vec![SuiteTests {
                package: "seedbox".into(),
                features: strings(&["retained-run-tests"]),
                targets: strings(&["host_pause"]),
            }],
        ),
        (
            vec!["mac-apps-long"],
            vec![SuiteTests {
                package: "seedbox".into(),
                features: strings(&["long-application-tests"]),
                targets: strings(&["determinism", "long_applications"]),
            }],
        ),
        (
            vec!["linux-apps-long"],
            vec![SuiteTests {
                package: "seedbox".into(),
                features: strings(&["long-application-tests"]),
                targets: strings(&["determinism", "long_applications"]),
            }],
        ),
    ] {
        assert_eq!(
            suite_test_targets(&metadata, &suites(&names)).unwrap(),
            expected
        );
    }
}

#[test]
fn test_suite_discovery_follows_new_packages_features_and_required_features() {
    let metadata = json!({"packages":[
        {"name":"unregistered", "targets":[{"name":"not-selected", "kind":["test"], "required-features":["native"]}]},
        {"name":"new-package", "metadata":{"seedbox-check":{"suites":{
            "linux-oci":["native"], "linux-apps":["native", "extra"], "mac-apps":["extra"]
        }}}, "features":{"native":[], "extra":[]}, "targets":[
            {"name":"ordinary", "kind":["test"]},
            {"name":"native-test", "kind":["test"], "required-features":["native"]},
            {"name":"combined", "kind":["test"], "required-features":["native", "extra"]},
            {"name":"helper", "kind":["bin"], "required-features":["native"]}
        ]}
    ]});
    assert_eq!(
        suite_test_targets(&metadata, &suites(&["linux-oci"])).unwrap(),
        vec![SuiteTests {
            package: "new-package".into(),
            features: strings(&["native"]),
            targets: strings(&["native-test"])
        }]
    );
    assert_eq!(
        suite_test_targets(&metadata, &suites(&["linux"])).unwrap(),
        vec![SuiteTests {
            package: "new-package".into(),
            features: strings(&["extra", "native"]),
            targets: strings(&["combined", "native-test"])
        }]
    );
}

#[test]
fn test_invalid_suite_declarations_fail_instead_of_silently_skipping_tests() {
    assert!(suite_test_targets(&json!({}), &suites(&["linux"])).is_err());
    for (declarations, error) in [
        (json!([]), "must map suites"),
        (
            json!({"typo":["native"]}),
            "unknown seedbox-check suite typo",
        ),
        (json!({"linux-oci":"native"}), "must contain a feature list"),
        (json!({"linux-oci":[false]}), "feature must be a string"),
        (json!({"linux-oci":["typo"]}), "unknown feature typo"),
        (
            json!({"linux-oci":["native"]}),
            "no integration targets require",
        ),
    ] {
        let metadata = json!({"packages":[{"name":"new-package", "metadata":{"seedbox-check":{"suites":declarations}}, "features":{"native":[]}, "targets":[]}]});
        assert!(
            suite_test_targets(&metadata, &suites(&["linux"]))
                .unwrap_err()
                .contains(error),
            "{error}"
        );
    }
}
#[test]
fn test_hardware_targets_follow_cargo_declarations() {
    let metadata = json!({"packages":[{"name":"seedbox","targets":[{"name":"portable","kind":["test"]},{"name":"image_engine","kind":["test"],"required-features":["oci-tests"]},{"name":"combined","kind":["test"],"required-features":["oci-tests","application-tests"]},{"name":"library","kind":["lib"],"required-features":["oci-tests"]}]}]});
    assert_eq!(
        feature_test_targets(&metadata, "seedbox", &strings(&["oci-tests"])).unwrap(),
        strings(&["image_engine"])
    );
    assert_eq!(
        feature_test_targets(
            &metadata,
            "seedbox",
            &strings(&["application-tests", "oci-tests"])
        )
        .unwrap(),
        strings(&["combined", "image_engine"])
    );
    assert!(feature_test_targets(&metadata, "seedbox", &[])
        .unwrap()
        .is_empty());
}
#[test]
fn test_apps_suite_reports_missing_root() {
    let t = fixture();
    let mut h = host();
    h.root_prefix = None;
    assert!(
        requirements(Suite::LinuxApps, &h, &Environment::new(), &t.0)
            .contains(&"requires root or passwordless sudo".into())
    );
}
#[test]
fn test_oci_suite_needs_an_engine_but_no_kvm_or_root() {
    let t = fixture();
    let mut h = host();
    h.kvm = Some("no such device".into());
    h.root_prefix = None;
    assert!(requirements(Suite::LinuxOci, &h, &Environment::new(), &t.0).is_empty());
    h.tools.clear();
    assert!(requirements(
        Suite::LinuxOci,
        &h,
        &env(&[("DOCKER_HOST", "unix:///fixture")]),
        &t.0
    )
    .is_empty());
    let m = requirements(Suite::LinuxOci, &h, &Environment::new(), &t.0);
    assert_eq!(m.len(), 1);
    assert!(m[0].contains("no Docker-compatible engine"));
}
#[test]
fn test_an_engine_socket_counts_without_binaries() {
    let t = fixture();
    let path = t.0.join("socket");
    let _listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
    let mut h = host();
    h.tools.clear();
    h.sockets = vec![(path, true)];
    assert!(h.engine(&Environment::new()));
    let paths = socket_candidates(&env(&[
        ("HOME", "/home/fixture"),
        ("XDG_RUNTIME_DIR", "/run/user/1000"),
    ]));
    assert!(paths.contains(&PathBuf::from("/home/fixture/.docker/run/docker.sock")));
    assert!(paths.contains(&PathBuf::from("/run/user/1000/podman/podman.sock")));
}
#[test]
fn test_a_root_only_engine_socket_needs_root_for_oci() {
    let t = fixture();
    let p = t.0.join("podman.sock");
    let _listener = std::os::unix::net::UnixListener::bind(&p).unwrap();
    let e = env(&[("DOCKER_HOST", &format!("unix://{}", p.display()))]);
    let mut h = host();
    h.sockets = vec![(p.clone(), true)];
    assert!(!h.engine_needs_root(&e));
    h.sockets = vec![(p, false)];
    assert!(h.engine_needs_root(&e));
    assert!(requirements(Suite::LinuxOci, &h, &e, &t.0).is_empty());
    h.root_prefix = None;
    let m = requirements(Suite::LinuxOci, &h, &e, &t.0);
    assert_eq!(m.len(), 1);
    assert!(m[0].contains("not writable by this user"));
    assert!(!h.engine_needs_root(&env(&[("DOCKER_HOST", "tcp://127.0.0.1:2375")])));
}
#[test]
fn test_x86_only_suites_refuse_arm_linux() {
    let t = fixture();
    let mut h = host();
    h.machine = "aarch64".into();
    assert!(requirements(Suite::LinuxOci, &h, &Environment::new(), &t.0)
        .contains(&"requires Linux x86-64".into()));
}
#[test]
fn test_platform_mismatch_is_unavailable() {
    let t = fixture();
    let h = host();
    assert_eq!(
        requirements(Suite::MacApps, &h, &Environment::new(), &t.0),
        ["requires macOS on Apple Silicon"]
    );
    let mut mac = h;
    mac.system = "Darwin".into();
    mac.machine = "arm64".into();
    assert_eq!(
        requirements(Suite::LinuxApps, &mac, &Environment::new(), &t.0),
        ["requires Linux"]
    );
    assert!(requirements(Suite::Portable, &mac, &Environment::new(), &t.0).is_empty());
}
#[test]
fn test_long_application_suites_are_in_no_group_and_share_their_short_hosts() {
    assert_eq!(
        suites(&["mac-apps-long"]),
        [Suite::Portable, Suite::MacAppsLong]
    );
    assert!(!suites(&["mac", "linux"]).contains(&Suite::MacAppsLong));
    assert!(!suites(&["mac", "linux"]).contains(&Suite::LinuxAppsLong));
    let t = fixture();
    let mut mac = host();
    mac.system = "Darwin".into();
    mac.machine = "arm64".into();
    let linux = host();
    for h in [&mac, &linux] {
        for (long, short) in [
            (Suite::MacAppsLong, Suite::MacApps),
            (Suite::LinuxAppsLong, Suite::LinuxApps),
        ] {
            assert_eq!(
                requirements(long, h, &Environment::new(), &t.0),
                requirements(short, h, &Environment::new(), &t.0)
            );
            assert!(long.applications());
        }
    }
}
#[test]
fn test_mac_apps_requirements() {
    let t = fixture();
    let mut h = host();
    h.system = "Darwin".into();
    h.machine = "arm64".into();
    h.mac_major = 15;
    h.hvf = true;
    h.tools.insert("codesign".into());
    assert!(requirements(Suite::MacApps, &h, &Environment::new(), &t.0).is_empty());
    h.mac_major = 14;
    assert_eq!(
        requirements(Suite::MacApps, &h, &Environment::new(), &t.0),
        ["requires macOS 15+"]
    );
}
#[test]
fn test_build_admission_needs_tools_not_cached_assets() {
    let mut h = host();
    let e = env(&[("SEEDBOX_ASSET_DIR", "/stale")]);
    assert!(build_requirements(&h, &e).is_empty());
    h.system = "Darwin".into();
    assert!(build_requirements(&h, &e).is_empty());
    assert!(build_requirements(&h, &env(&[("SEEDBOX_ASSET_BUILDER", "")])).is_empty());
    h.tools.clear();
    assert!(build_requirements(&h, &env(&[("SEEDBOX_ASSET_BUILDER", "")]))[0].contains("CLI"));
    assert!(build_requirements(&h, &e)[0].contains("CLI"));
    h.system = "Linux".into();
    assert!(build_requirements(&h, &e)[0].contains("nix"));
}
#[test]
fn test_complete_build_replaces_ambient_runtime_overrides() {
    let t = fixture();
    let mut e = Environment::new();
    e.insert("SEEDBOX_ASSET_DIR".into(), "/stale".into());
    assert!(select_build(&mut e, &t.0).is_err());
    for name in ["seedbox", "driver-runtime.tar.gz"] {
        fs::write(t.0.join(name), "").unwrap();
    }
    select_build(&mut e, &t.0).unwrap();
    assert_eq!(e.len(), 1);
    assert_eq!(e["SEEDBOX_TEST_CLI"], t.0.join("seedbox").to_str().unwrap());
}
#[test]
fn test_privileged_execution_forwards_asset_directory_and_engine() {
    let e = env(&[
        ("SEEDBOX_ASSET_DIR", "/slot"),
        ("DOCKER_HOST", "unix:///engine"),
        ("GH_TOKEN", "fixture"),
    ]);
    let command = privileged(
        Some(&strings(&["sudo", "-n", "env"])),
        strings(&["/test"]),
        &e,
    );
    assert_eq!(
        command,
        strings(&[
            "sudo",
            "-n",
            "env",
            "DOCKER_HOST=unix:///engine",
            "SEEDBOX_ASSET_DIR=/slot",
            "/test"
        ])
    );
}
#[test]
fn test_unmet_selected_suite_fails_before_any_build() {
    let t = fixture();
    let mut h = host();
    h.system = "Darwin".into();
    h.machine = "arm64".into();
    for args in [strings(&["--list", "mac-apps"]), strings(&["mac-apps"])] {
        let mut c = checks(&t.0);
        assert_eq!(coordinate(&mut c, &h, &options(args).unwrap()).unwrap(), 2);
        assert!(c.commands.jobs.is_empty());
    }
}
#[test]
fn test_unknown_suite_is_a_usage_error() {
    assert!(options(strings(&["linux-everything"]))
        .unwrap_err()
        .contains("unknown suite"));
}
#[test]
fn test_discovers_all_test_artifacts_and_ignores_build_outputs() {
    let a = artifact(std::path::Path::new("/new/test-a"), "new-a", true);
    let output = [
        a.clone(),
        artifact(std::path::Path::new("/new/test-b"), "new-b", true),
        artifact(std::path::Path::new("/cli"), "cli", false),
        a,
    ]
    .join("\n");
    assert_eq!(
        test_artifacts(&output).unwrap(),
        vec![
            ("/new/test-a".into(), "new-a".into()),
            ("/new/test-b".into(), "new-b".into())
        ]
    );
}
#[test]
fn native_tests_own_short_scratch_through_privileged_and_direct_execution() {
    struct ScratchSpy {
        scratch: Vec<PathBuf>,
        privileged: bool,
    }
    impl Commands for ScratchSpy {
        fn execute(&mut self, job: &Job) -> std::io::Result<Outcome> {
            if job.capture {
                assert_eq!(job.environment["TMPDIR"], "/caller/long/build/scratch");
                return Ok(Outcome {
                    code: 0,
                    stdout: [
                        artifact(std::path::Path::new("/fixture/first"), "first", true),
                        artifact(std::path::Path::new("/fixture/second"), "second", true),
                    ]
                    .join("\n"),
                });
            }
            let scratch = PathBuf::from(&job.environment["TMPDIR"]);
            assert!(scratch.is_dir());
            assert_eq!(scratch.parent(), Some(std::path::Path::new("/tmp")));
            assert!(scratch.as_os_str().len() < 32);
            assert!(!self.scratch.contains(&scratch));
            if self.privileged {
                assert_eq!(&job.args[..3], &["sudo", "-n", "env"]);
                assert!(job.args.contains(&format!("TMPDIR={}", scratch.display())));
            } else {
                assert!(job.args[0].starts_with("/fixture/"));
            }
            fs::write(scratch.join("owned-file"), b"fixture")?;
            self.scratch.push(scratch);
            Ok(Outcome::default())
        }
    }
    for prefix in [
        None,
        Some(Vec::new()),
        Some(strings(&["sudo", "-n", "env"])),
    ] {
        let t = fixture();
        let mut c = Checks::new(
            ScratchSpy {
                scratch: Vec::new(),
                privileged: prefix.as_ref().is_some_and(|p| !p.is_empty()),
            },
            t.0.clone(),
            env(&[("TMPDIR", "/caller/long/build/scratch")]),
        );
        cargo_tests(
            &mut c,
            "seedbox",
            strings(&["cargo", "test", "-p", "seedbox"]),
            &strings(&["application-tests"]),
            prefix.as_deref(),
            false,
        )
        .unwrap();
        assert_eq!(c.commands.scratch.len(), 2);
        assert!(c.commands.scratch.iter().all(|p| !p.exists()));
        assert_eq!(c.environment["TMPDIR"], "/caller/long/build/scratch");
    }
}

#[test]
fn test_machine_suites_default_to_two_test_threads_in_their_child_only() {
    let e = env(&[("PATH", "/bin")]);
    let runs = machine_suite_runs(
        &suites(&["machine-tcg", "machine-pv-x86"]),
        &e,
        std::path::Path::new("/fixture"),
    );
    assert!(!runs.is_empty());
    for job in runs {
        assert_eq!(
            job.environment,
            env(&[("PATH", "/bin"), ("RUST_TEST_THREADS", "2")])
        );
    }
    assert_eq!(e, env(&[("PATH", "/bin")]));
}
#[test]
fn test_machine_suites_keep_an_explicit_test_thread_count() {
    for value in ["1", "8"] {
        let e = env(&[("RUST_TEST_THREADS", value)]);
        for job in machine_suite_runs(
            &suites(&["machine-tcg", "machine-pv-x86"]),
            &e,
            std::path::Path::new("/fixture"),
        ) {
            assert_eq!(job.environment["RUST_TEST_THREADS"], value);
        }
    }
}
#[test]
fn test_machine_suites_do_not_force_serial_execution() {
    let runs = machine_suite_runs(
        &suites(&["machine-tcg", "machine-pv-x86"]),
        &Environment::new(),
        std::path::Path::new("/fixture"),
    );
    let expected = [
        "cargo test -p seedbox-machine-tcg --locked --lib -- --ignored",
        "cargo test -p seedbox-machine-tcg --locked --test native_machine -- --ignored",
        "cargo test -p seedbox-driver --locked --test native_driver -- --ignored tcg",
        "cargo test -p seedbox-driver --locked --test tcg_shutdown -- --ignored",
        "cargo test -p seedbox-driver --locked --test driver_guest_services -- --ignored tcg",
        "cargo test -p seedbox-machine-tcg --locked --test guest_services -- --ignored tcg",
        "cargo test -p seedbox-machine-tcg --locked --test prepared_application -- --ignored tcg",
        "cargo test -p seedbox-machine-tcg --locked --test simulation_control -- --ignored tcg",
        "cargo test -p seedbox-server --locked --features tcg-tests --test native_service --",
        "cargo test -p seedbox-machine-pv --locked --lib -- --ignored",
        "cargo test -p seedbox-machine-pv --locked --test native_machine -- --ignored",
        "cargo test -p seedbox-driver --locked --test native_driver -- --ignored pv",
        "cargo test -p seedbox-machine-pv --locked --test pv_progress -- --ignored",
        "cargo test -p seedbox-driver --locked --test native_pv_driver -- --ignored",
        "cargo test -p seedbox-driver --locked --test pv_instructions -- --ignored",
        "cargo test -p seedbox-driver --locked --test driver_guest_services -- --ignored pv",
        "cargo test -p seedbox-machine-pv --locked --test guest_services -- --ignored pv",
        "cargo test -p seedbox-machine-pv --locked --test prepared_application -- --ignored pv",
        "cargo test -p seedbox-machine-pv --locked --test simulation_control -- --ignored pv",
        "cargo test -p seedbox-server --locked --features kvm-tests,worker-failure-tests --test native_service --",
    ]
    .map(|line| {
        line.split_whitespace()
            .map(String::from)
            .collect::<Vec<_>>()
    });
    assert_eq!(
        runs.iter().map(|job| job.args.clone()).collect::<Vec<_>>(),
        expected
    );
    assert_eq!(
        runs.iter()
            .map(|job| job.args.clone())
            .collect::<std::collections::BTreeSet<_>>()
            .len(),
        20
    );
    assert_eq!(
        runs.iter().map(|job| job.name.as_str()).collect::<Vec<_>>(),
        [
            "machine-tcg/seedbox-machine-tcg/--lib/",
            "machine-tcg/seedbox-machine-tcg/--test/native_machine",
            "machine-tcg/seedbox-driver/--test/native_driver",
            "machine-tcg/seedbox-driver/--test/tcg_shutdown",
            "machine-tcg/seedbox-driver/--test/driver_guest_services",
            "machine-tcg/seedbox-machine-tcg/--test/guest_services",
            "machine-tcg/seedbox-machine-tcg/--test/prepared_application",
            "machine-tcg/seedbox-machine-tcg/--test/simulation_control",
            "machine-tcg/seedbox-server/--test/native_service",
            "machine-pv-x86/seedbox-machine-pv/--lib/",
            "machine-pv-x86/seedbox-machine-pv/--test/native_machine",
            "machine-pv-x86/seedbox-driver/--test/native_driver",
            "machine-pv-x86/seedbox-machine-pv/--test/pv_progress",
            "machine-pv-x86/seedbox-driver/--test/native_pv_driver",
            "machine-pv-x86/seedbox-driver/--test/pv_instructions",
            "machine-pv-x86/seedbox-driver/--test/driver_guest_services",
            "machine-pv-x86/seedbox-machine-pv/--test/guest_services",
            "machine-pv-x86/seedbox-machine-pv/--test/prepared_application",
            "machine-pv-x86/seedbox-machine-pv/--test/simulation_control",
            "machine-pv-x86/seedbox-server/--test/native_service"
        ]
    );
    for job in runs {
        assert!(!job.args.iter().any(|arg| arg.starts_with("--test-threads")));
    }
}
#[test]
fn test_machine_suites_schedule_feature_gated_public_service_targets_unfiltered() {
    for (suite, kind) in [
        ("machine-tcg", Suite::MachineTcg),
        ("machine-pv-x86", Suite::MachinePv),
    ] {
        let targets = service_targets(kind);
        let runs = machine_suite_runs(
            &suites(&[suite]),
            &Environment::new(),
            std::path::Path::new("/fixture"),
        );
        let service: Vec<_> = runs
            .iter()
            .filter(|job| job.args.iter().any(|a| a == "seedbox-server"))
            .collect();
        assert_eq!(service.len(), targets.len(), "{suite}");
        for (job, (target, features)) in service.iter().zip(targets) {
            assert_eq!(
                job.args,
                strings(&[
                    "cargo",
                    "test",
                    "-p",
                    "seedbox-server",
                    "--locked",
                    "--features",
                    features,
                    "--test",
                    target,
                    "--",
                ])
            );
            // Feature-gated, not ignored: no --ignored and no libtest filter,
            // so run_machine's --list counts and then runs the whole target.
            assert!(!job.args.iter().any(|a| a == "--ignored"));
            assert_eq!(job.args.last().unwrap(), "--");
            assert_eq!(job.name, format!("{suite}/seedbox-server/--test/{target}"));
        }
    }
}
#[test]
fn test_machine_suites_schedule_every_native_server_target() {
    // A feature-gated server target outside every suite would compile and
    // never run; each native_* target must belong to a machine suite.
    let tests = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../seedbox-server/tests");
    let mut present = std::collections::BTreeSet::new();
    for entry in fs::read_dir(tests).unwrap() {
        let entry = entry.unwrap();
        let name = entry.file_name().into_string().unwrap();
        // A target is a file `native_x.rs` or a directory `native_x/main.rs`.
        let target = if entry.path().join("main.rs").is_file() {
            Some(name.as_str())
        } else {
            name.strip_suffix(".rs")
        };
        if let Some(target) = target.filter(|t| t.starts_with("native_")) {
            present.insert(target.to_owned());
        }
    }
    let scheduled: std::collections::BTreeSet<_> = [Suite::MachineTcg, Suite::MachinePv]
        .into_iter()
        .flat_map(|suite| service_targets(suite).iter().map(|(t, _)| t.to_string()))
        .collect();
    assert_eq!(scheduled, present);
}
#[test]
fn test_service_release_build_uses_the_target_the_service_tests_read() {
    // The service tests resolve release/seedbox under CARGO_TARGET_DIR, so the
    // release build must keep it (and the checkout target when it is unset).
    for environment in [
        env(&[("PATH", "/bin"), ("CARGO_TARGET_DIR", "/agent-cache")]),
        env(&[("PATH", "/bin")]),
    ] {
        let job = service_release_build(&environment, std::path::Path::new("/fixture"));
        assert_eq!(
            job.args,
            strings(&["cargo", "build", "--release", "--locked", "-p", "seedbox"])
        );
        assert_eq!(job.environment, environment);
    }
}
#[test]
fn test_worker_failure_monitor_build_serves_the_pv_service_target() {
    // `cargo test` builds no dependency binaries, so the monitor has its own
    // build job, and only the PV service target enables the case that reads it.
    let environment = env(&[("PATH", "/bin"), ("CARGO_TARGET_DIR", "/agent-cache")]);
    let job = worker_failure_monitor_build(&environment, std::path::Path::new("/fixture"));
    assert_eq!(
        job.args,
        strings(&[
            "cargo",
            "build",
            "--locked",
            "-p",
            "seedbox-driver-execution",
            "--features",
            "worker-failure",
            "--bin",
            "seedbox-lifetime-fixture"
        ])
    );
    assert_eq!(job.environment, environment);
    for (suite, enabled) in [(Suite::MachinePv, true), (Suite::MachineTcg, false)] {
        assert_eq!(
            service_targets(suite)
                .iter()
                .any(|(_, features)| features.contains("worker-failure-tests")),
            enabled
        );
    }
}
#[test]
fn test_unselected_machine_suites_have_no_runs() {
    assert!(machine_suite_runs(
        &suites(&["linux-oci"]),
        &Environment::new(),
        std::path::Path::new("/fixture")
    )
    .is_empty());
}
#[test]
fn test_privileged_execution_forwards_only_explicit_test_inputs() {
    assert_eq!(
        privileged(
            Some(&strings(&["sudo", "-n", "env"])),
            strings(&["/test"]),
            &env(&[
                ("SEEDBOX_TEST_KERNEL", "/kernel"),
                ("TMPDIR", "/tmp/owned"),
                ("UNRELATED_SECRET", "fixture")
            ])
        ),
        strings(&[
            "sudo",
            "-n",
            "env",
            "SEEDBOX_TEST_KERNEL=/kernel",
            "TMPDIR=/tmp/owned",
            "/test"
        ])
    );
}
#[test]
fn test_a_failed_step_does_not_hide_later_checks() {
    let t = fixture();
    let mut c = Checks::new(Real, t.0.clone(), std::env::vars().collect());
    assert!(!c.step("failed", strings(&["/bin/sh", "-c", "exit 7"])));
    assert!(c.step(
        "later",
        strings(&["/bin/sh", "-c", "printf later > marker"])
    ));
    assert!(c.failed);
    assert!(t.0.join("marker").exists());
}

#[test]
fn portable_list_observes_and_executes_nothing() {
    let t = fixture();
    let mut c = checks(&t.0);
    let o = options(strings(&["--list"])).unwrap();
    let h = observe(&mut c, &o.suites).unwrap();
    assert_eq!(coordinate(&mut c, &h, &o).unwrap(), 0);
    assert!(c.commands.jobs.is_empty());
}
#[test]
fn portable_failure_blocks_all_native_work_but_not_outer_prerequisites() {
    let t = fixture();
    let mut c = checks(&t.0);
    // Workspace fmt fails; the standalone fmt steps beside it and clippy
    // pass; shell discovery fails.
    let mut replies = vec![Outcome {
        code: 1,
        stdout: String::new(),
    }];
    replies.resize_with(STANDALONE_PACKAGES.len() + 2, Outcome::default);
    replies.push(Outcome {
        code: 1,
        stdout: String::new(),
    });
    c.commands.replies.extend(replies);
    let o = options(strings(&["linux-oci"])).unwrap();
    assert_eq!(coordinate(&mut c, &host(), &o).unwrap(), 1);
    let standalone_fmt = STANDALONE_PACKAGES
        .iter()
        .map(|p| format!("fmt {}", p.manifest.trim_end_matches("/Cargo.toml")));
    assert_eq!(
        c.commands
            .jobs
            .iter()
            .map(|j| j.name.clone())
            .collect::<Vec<_>>(),
        std::iter::once("fmt".to_string())
            .chain(standalone_fmt)
            .chain(["clippy".into(), "shell-discovery".into()])
            .collect::<Vec<_>>()
    );
    // Clippy type-checks every feature-gated target; there is no second
    // all-features test build.
    assert_eq!(
        c.commands.jobs[STANDALONE_PACKAGES.len() + 1].args,
        strings(&[
            "cargo",
            "clippy",
            "--workspace",
            "--all-targets",
            "--all-features",
            "--locked",
            "--",
            "-D",
            "warnings"
        ])
    );
}
#[test]
fn empty_native_selection_and_empty_artifacts_are_errors() {
    let t = fixture();
    let mut c = checks(&t.0);
    let job = machine_suite_runs(&suites(&["machine-pv-x86"]), &Environment::new(), &t.0).remove(0);
    assert!(run_machine(&mut c, job)
        .unwrap_err()
        .contains("no native tests"));
    assert_eq!(c.commands.jobs.len(), 1);
    assert!(cargo_tests(
        &mut c,
        "seedbox",
        strings(&["cargo", "test"]),
        &[],
        None,
        false
    )
    .unwrap_err()
    .contains("no test executables"));
}
#[test]
fn test_time_policy_failure_blocks_backend_execution() {
    let t = fixture();
    let file = t.0.join("crates/example/src/lib.rs");
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    fs::write(
        file,
        "#[cfg(test)] fn not_a_signal(){std::thread::sleep(delay);}",
    )
    .unwrap();
    let mut c = checks(&t.0);
    portable(&mut c).unwrap();
    assert!(c.failed);
    assert_eq!(
        c.commands
            .jobs
            .iter()
            .map(|job| job.name.as_str())
            .collect::<Vec<_>>(),
        ["shell-discovery"]
    );
    assert_eq!(c.timings.len(), 2);
}
#[test]
fn portable_order_is_single_owned() {
    let t = fixture();
    let mut c = checks(&t.0);
    c.environment
        .insert("CARGO_TARGET_DIR".into(), "/workspace".into());
    portable(&mut c).unwrap();
    let jobs = &c.commands.jobs;
    let mut standalone = checks(&t.0);
    assert!(standalone_packages(&mut standalone, std::env::consts::OS));
    assert_eq!(
        jobs.iter().map(|j| j.name.as_str()).collect::<Vec<_>>(),
        ["shell-discovery", "workspace-tests"]
            .into_iter()
            .chain(standalone.commands.jobs.iter().map(|j| j.name.as_str()))
            .collect::<Vec<_>>()
    );
    assert!(jobs[1].environment.contains_key("CARGO_TARGET_DIR"));
    assert_eq!(
        jobs[1].args,
        strings(&["cargo", "test", "--workspace", "--locked"])
    );
    let labels = [
        "shell-syntax",
        "test-time-policy",
        "workspace-tests",
        "standalone-packages",
    ];
    assert_eq!(c.timings.len(), labels.len());
    for (row, label) in c.timings.iter().zip(labels) {
        assert!(row.starts_with(&format!("timing: portable/{label}: ")));
        assert!(row.contains(" seconds (user "));
        assert!(row.contains(", sys "));
    }
}
#[test]
fn standalone_packages_are_checked_through_their_manifests_under_the_target_dir() {
    let t = fixture();
    // Unset, absolute and relative (against the checkout) CARGO_TARGET_DIR.
    let cases = [
        (None, t.0.join("target/standalone-packages")),
        (Some("/shared"), "/shared/standalone-packages".into()),
        (
            Some("agent/target"),
            t.0.join("agent/target/standalone-packages"),
        ),
    ];
    for ((dir, target), os) in cases
        .iter()
        .flat_map(|case| ["linux", "macos"].map(|os| (case, os)))
    {
        let target = target.to_str().unwrap();
        let mut c = checks(&t.0);
        if let Some(dir) = dir {
            c.environment
                .insert("CARGO_TARGET_DIR".into(), (*dir).into());
        }
        assert!(standalone_packages(&mut c, os));
        let jobs: Vec<_> = c
            .commands
            .jobs
            .iter()
            .map(|j| (j.name.as_str(), j.args.join(" ")))
            .collect();
        let profile = "harness/acceptance/images/profile";
        let properties = "harness/acceptance/images/properties";
        let mut expected = vec![
            (
                format!("clippy {profile}"),
                format!("cargo clippy --manifest-path {profile}/Cargo.toml --target-dir {target} --all-targets --locked -- -D warnings"),
            ),
            (
                format!("test {profile}"),
                format!("cargo test --manifest-path {profile}/Cargo.toml --target-dir {target} --locked"),
            ),
        ];
        // The property probe is Linux-only: elsewhere only its format,
        // which `standalone_fmt` checks.
        if os == "linux" {
            expected.extend([
                (
                    format!("clippy {properties}"),
                    format!("cargo clippy --manifest-path {properties}/Cargo.toml --target-dir {target} --all-targets --locked -- -D warnings"),
                ),
                (
                    format!("test {properties}"),
                    format!("cargo test --manifest-path {properties}/Cargo.toml --target-dir {target} --locked"),
                ),
            ]);
        }
        let expected: Vec<_> = expected
            .iter()
            .map(|(name, args)| (name.as_str(), args.clone()))
            .collect();
        assert_eq!(jobs, expected, "{os} {dir:?}");
        assert!(c.commands.jobs.iter().all(|j| j.cwd == t.0));
    }
}
#[test]
fn standalone_formatting_is_checked_through_each_manifest_on_every_host() {
    let t = fixture();
    let mut c = checks(&t.0);
    // The profile oracle's fmt fails; the probe's still runs.
    c.commands.replies.push_back(Outcome {
        code: 1,
        stdout: String::new(),
    });
    assert!(!standalone_fmt(&mut c));
    let jobs: Vec<_> = c
        .commands
        .jobs
        .iter()
        .map(|j| (j.name.as_str(), j.args.join(" ")))
        .collect();
    let profile = "harness/acceptance/images/profile";
    let properties = "harness/acceptance/images/properties";
    assert_eq!(
        jobs,
        [
            (
                format!("fmt {profile}").as_str(),
                format!("cargo fmt --manifest-path {profile}/Cargo.toml --check")
            ),
            (
                format!("fmt {properties}").as_str(),
                format!("cargo fmt --manifest-path {properties}/Cargo.toml --check")
            ),
        ]
    );
}
#[test]
fn a_failed_standalone_check_fails_portable_without_hiding_the_others() {
    let t = fixture();
    let mut c = checks(&t.0);
    // shell discovery, workspace tests, then the profile oracle's clippy fails.
    c.commands.replies.extend([
        Outcome::default(),
        Outcome::default(),
        Outcome {
            code: 1,
            stdout: String::new(),
        },
    ]);
    portable(&mut c).unwrap();
    assert!(c.failed);
    let names: Vec<_> = c.commands.jobs.iter().map(|j| j.name.as_str()).collect();
    assert_eq!(names[2], "clippy harness/acceptance/images/profile");
    assert!(names.contains(&"test harness/acceptance/images/profile"));
}
#[test]
fn standalone_packages_are_their_own_workspaces_in_this_checkout() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    for package in STANDALONE_PACKAGES {
        let manifest = fs::read_to_string(root.join(package.manifest)).unwrap();
        assert!(
            manifest.lines().any(|line| line.trim() == "[workspace]"),
            "{}",
            package.manifest
        );
        let lock = std::path::Path::new(package.manifest).with_file_name("Cargo.lock");
        assert!(root.join(&lock).is_file(), "{}", lock.display());
    }
}
#[test]
fn every_nested_workspace_in_this_checkout_is_a_standalone_package() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    // Ask Git, as portable's shell discovery does, rather than walk the tree:
    // it lists tracked and new unignored files, so it skips target dirs and
    // does not descend into submodules (vendor/dynamorio), which are not ours.
    let mut git = std::process::Command::new("git");
    git.current_dir(&root).args([
        "ls-files",
        "-z",
        "--cached",
        "--others",
        "--exclude-standard",
        "*/Cargo.toml",
    ]);
    let output = seedbox_exec::output(&mut git).unwrap();
    assert!(output.status.success(), "{output:?}");
    let listed: Vec<_> = STANDALONE_PACKAGES.iter().map(|p| p.manifest).collect();
    let mut nested = Vec::new();
    for manifest in String::from_utf8(output.stdout).unwrap().split('\0') {
        let Ok(text) = fs::read_to_string(root.join(manifest)) else {
            continue; // empty entry, or deleted but not yet staged
        };
        if text.lines().any(|line| {
            let line = line.trim();
            line == "[workspace]" || line.starts_with("[workspace.")
        }) {
            nested.push(manifest.to_string());
        }
    }
    let missing: Vec<_> = nested
        .iter()
        .filter(|m| !listed.contains(&m.as_str()))
        .collect();
    assert!(
        missing.is_empty(),
        "own workspaces missing from STANDALONE_PACKAGES: {missing:?}"
    );
    // Discovery must see the listed packages, or it checks nothing.
    assert_eq!(nested.len(), listed.len(), "{nested:?}");
}
#[test]
fn process_timeout_reaps_owned_descendants() {
    if let Some(root) = std::env::var_os("SEEDBOX_CHECK_TIMEOUT_CHILD") {
        let root = PathBuf::from(root);
        let mut real = Real::install_signals().unwrap();
        let mut job = Job::new(
            "timeout",
            strings(&["/bin/sh", "-c", "sleep 20 & echo $! > descendant; wait"]),
            &std::env::vars().collect(),
            &root,
        );
        job.timeout = Some(Duration::from_millis(150));
        assert_eq!(
            real.execute(&job).unwrap_err().kind(),
            std::io::ErrorKind::TimedOut
        );
        // Parsing proves the descendant started; only Linux checks it was reaped.
        #[cfg_attr(not(target_os = "linux"), allow(unused_variables))]
        let pid: libc::pid_t = fs::read_to_string(root.join("descendant"))
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        #[cfg(target_os = "linux")]
        {
            assert_eq!(unsafe { libc::kill(pid, 0) }, -1);
            assert_eq!(
                std::io::Error::last_os_error().raw_os_error(),
                Some(libc::ESRCH)
            );
        }
        return;
    }
    let t = fixture();
    let mut e: Environment = std::env::vars().collect();
    e.insert(
        "SEEDBOX_CHECK_TIMEOUT_CHILD".into(),
        t.0.to_string_lossy().into(),
    );
    let mut job = Job::new(
        "isolated-timeout",
        vec![
            std::env::current_exe().unwrap().to_string_lossy().into(),
            "--exact".into(),
            "tests::process_timeout_reaps_owned_descendants".into(),
        ],
        &e,
        &t.0,
    );
    job.capture = true;
    job.timeout = Some(Duration::from_secs(5));
    let result = Real.execute(&job).unwrap();
    assert_eq!(result.code, 0);
    assert!(
        result.stdout.contains("1 passed; 0 failed"),
        "timeout child test did not execute: {}",
        result.stdout
    );
}
#[test]
fn process_interruption_cleans_group_and_does_not_start_later_commands() {
    if let Some(root) = std::env::var_os("SEEDBOX_CHECK_SIGNAL_CHILD") {
        let root = PathBuf::from(root);
        let ready = root.clone();
        let pid = std::process::id();
        let waiter = std::thread::spawn(move || {
            seedbox_test_time::HangGuard::new(
                "positive worker publication before signal readiness; retain 2s for contended shell startup",
                Duration::from_secs(2),
            ).wait_for(|| ready.join("worker").is_file().then_some(())).unwrap();
            publish_ready_file(&ready.join("ready"), pid.to_string().as_bytes(), |_| {});
        });
        let mut real = Real::install_signals().unwrap();
        let mut job = Job::new(
            "interrupt",
            strings(&[
                "/bin/sh",
                "-c",
                "sleep 20 & echo $! > descendant; echo $$ > worker; wait",
            ]),
            &std::env::vars().collect(),
            &root,
        );
        job.timeout = Some(Duration::from_secs(3));
        assert_eq!(
            real.execute(&job).unwrap_err().kind(),
            std::io::ErrorKind::Interrupted
        );
        waiter.join().unwrap();
        let later = Job::new(
            "later",
            strings(&["/bin/sh", "-c", "touch should-not-exist"]),
            &std::env::vars().collect(),
            &root,
        );
        assert_eq!(
            real.execute(&later).unwrap_err().kind(),
            std::io::ErrorKind::Interrupted
        );
        assert!(!root.join("should-not-exist").exists());
        #[cfg(target_os = "linux")]
        for name in ["worker", "descendant"] {
            let pid: libc::pid_t = fs::read_to_string(root.join(name))
                .unwrap()
                .trim()
                .parse()
                .unwrap();
            assert_eq!(unsafe { libc::kill(pid, 0) }, -1);
            assert_eq!(
                std::io::Error::last_os_error().raw_os_error(),
                Some(libc::ESRCH)
            );
        }
        return;
    }
    let t = fixture();
    let ready = t.0.clone();
    let sender =
        std::thread::spawn(move || {
            seedbox_test_time::HangGuard::new(
            "positive atomic checker readiness before SIGTERM; retain 3s loaded-host startup room",
            Duration::from_secs(3),
        ).wait_for(|| ready.join("ready").is_file().then_some(())).unwrap();
            let pid: libc::pid_t = fs::read_to_string(ready.join("ready"))
                .unwrap()
                .parse()
                .unwrap();
            assert_eq!(unsafe { libc::kill(pid, libc::SIGTERM) }, 0);
        });
    let mut e: Environment = std::env::vars().collect();
    e.insert(
        "SEEDBOX_CHECK_SIGNAL_CHILD".into(),
        t.0.to_string_lossy().into(),
    );
    let mut job = Job::new(
        "isolated-interrupt",
        vec![
            std::env::current_exe().unwrap().to_string_lossy().into(),
            "--exact".into(),
            "tests::process_interruption_cleans_group_and_does_not_start_later_commands".into(),
        ],
        &e,
        &t.0,
    );
    job.capture = true;
    job.timeout = Some(Duration::from_secs(5));
    let result = Real.execute(&job).unwrap();
    assert_eq!(result.code, 0);
    assert!(
        result.stdout.contains("1 passed; 0 failed"),
        "interruption child test did not execute: {}",
        result.stdout
    );
    sender.join().unwrap();
}

#[test]
fn release_bundle_uses_cargos_exact_current_cli_not_an_old_target_path() {
    let current = artifact(
        std::path::Path::new("/custom-cache/release/seedbox"),
        "seedbox",
        false,
    );
    let test = artifact(std::path::Path::new("/tests/seedbox"), "seedbox", true);
    let other = artifact(std::path::Path::new("/other-bin"), "other", false);
    assert_eq!(
        release_cli_artifact(&[test, other, current.clone(), current.clone()].join("\n")).unwrap(),
        PathBuf::from("/custom-cache/release/seedbox")
    );
    assert!(release_cli_artifact("").is_err());
    assert!(release_cli_artifact(
        &[
            current,
            artifact(std::path::Path::new("/second/seedbox"), "seedbox", false)
        ]
        .join("\n")
    )
    .is_err());
    assert!(release_cli_artifact(&artifact(
        std::path::Path::new("relative"),
        "seedbox",
        false
    ))
    .is_err());
}

#[test]
fn timing_uses_self_plus_reaped_children_and_preserves_units() {
    let before = CpuSample {
        own: Cpu {
            user: 1.25,
            system: 0.5,
        },
        children: Cpu {
            user: 2.5,
            system: 0.25,
        },
    };
    let after = CpuSample {
        own: Cpu {
            user: 1.75,
            system: 0.75,
        },
        children: Cpu {
            user: 4.5,
            system: 1.0,
        },
    };
    assert_eq!(
        timing_row("shell-syntax", 1.125, before, after),
        "timing: portable/shell-syntax: 1.125 seconds (user 2.500, sys 1.000)"
    );
    assert_eq!(
        timing_row("workspace-tests", 0.0, before, before),
        "timing: portable/workspace-tests: 0.000 seconds (user 0.000, sys 0.000)"
    );
}
#[test]
fn shell_timing_covers_discovery_and_all_checks_including_failure() {
    let t = fixture();
    for name in ["a.sh", "b.sh"] {
        fs::write(t.0.join(name), "").unwrap();
    }
    let mut c = checks(&t.0);
    c.commands.replies.extend([
        Outcome {
            code: 0,
            stdout: "a.sh\0b.sh\0".into(),
        },
        Outcome::default(),
        Outcome {
            code: 1,
            stdout: String::new(),
        },
    ]);
    portable(&mut c).unwrap();
    assert!(c.failed);
    assert_eq!(
        c.commands
            .jobs
            .iter()
            .map(|j| j.name.as_str())
            .collect::<Vec<_>>(),
        ["shell-discovery", "shell-syntax", "shell-syntax"]
    );
    assert_eq!(c.timings.len(), 1);
    assert!(c.timings[0].starts_with("timing: portable/shell-syntax: "));
    assert!(c.timings[0].contains(" seconds (user "));
    assert!(c.timings[0].contains(", sys "));
    let mut failed = checks(&t.0);
    failed.commands.replies.push_back(Outcome {
        code: 1,
        stdout: String::new(),
    });
    portable(&mut failed).unwrap();
    assert_eq!(failed.commands.jobs.len(), 1);
    assert_eq!(failed.timings.len(), 1);
}
#[test]
fn timing_error_rows_do_not_hide_the_underlying_failure() {
    let t = fixture();
    let mut c = checks(&t.0);
    let result: Result<(), String> =
        timed(&mut c, "shell-syntax", |_| Err("discovery failed".into()));
    assert_eq!(result.unwrap_err(), "discovery failed");
    assert_eq!(c.timings.len(), 1);
    assert!(c.timings[0].starts_with("timing: portable/shell-syntax: "));
    assert!(c.commands.jobs.is_empty());
}

fn wrapper_job(
    root: &std::path::Path,
    wrapper: &str,
    args: &[&str],
    environment: &Environment,
) -> Job {
    let checkout = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .unwrap();
    let bash = std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
        .map(|directory| directory.join("bash"))
        .find(|path| executable(path))
        .expect("run checker tests inside nix develop, which supplies bash");
    let mut command = vec![
        bash.to_string_lossy().into(),
        "-c".into(),
        "exec \"$@\" 2>&1".into(),
        "wrapper-test".into(),
        bash.to_string_lossy().into(),
    ];
    command.push(
        checkout
            .join("harness")
            .join(wrapper)
            .to_string_lossy()
            .into(),
    );
    command.extend(strings(args));
    let mut job = Job::new("wrapper", command, environment, root);
    job.capture = true;
    job.timeout = Some(Duration::from_secs(3));
    job
}
#[test]
fn compatibility_wrappers_only_exec_the_supplied_tool_and_preserve_arguments() {
    let t = fixture();
    let tool = t.0.join("coordinator with spaces");
    install_executable(
        &tool,
        "#!/bin/sh\nprintf 'arg:%s\\n' \"$@\"\nprintf 'cwd:%s\\n' \"$PWD\"\nprintf 'incremental:%s\\n' \"${CARGO_INCREMENTAL-unset}\"\n",
    );
    let e = env(&[
        ("PATH", "/no-tools"),
        ("SEEDBOX_CHECK", tool.to_str().unwrap()),
        ("CARGO_INCREMENTAL", "1"),
    ]);
    let result = Real
        .execute(&wrapper_job(&t.0, "check.sh", &["portable", "--list"], &e))
        .unwrap();
    assert_eq!(result.code, 0);
    assert!(result.stdout.starts_with("arg:portable\narg:--list\n"));
    assert!(result.stdout.contains("incremental:0\n"));
    let checkout = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .unwrap();
    assert!(result
        .stdout
        .contains(&format!("cwd:{}\n", checkout.display())));
}
#[test]
fn missing_provisioned_tool_is_actionable_and_has_no_build_fallback() {
    let t = fixture();
    for environment in [
        env(&[("PATH", "/no-tools")]),
        env(&[("PATH", "/no-tools"), ("SEEDBOX_CHECK", "/missing/checker")]),
    ] {
        let result = Real
            .execute(&wrapper_job(&t.0, "check.sh", &["--list"], &environment))
            .unwrap();
        assert_eq!(result.code, 2);
        assert!(result.stdout.contains("nix develop"));
        assert!(result.stdout.contains("never builds or downloads"));
    }
}
#[test]
fn malformed_unix_arguments_are_rejected_without_lossy_suite_acceptance() {
    use std::os::unix::ffi::OsStringExt;
    let bad = std::ffi::OsString::from_vec(b"portable\xff".to_vec());
    let error = arguments(vec![bad]).unwrap_err();
    assert!(error.contains("argument 1"));
    assert!(error.contains("non-UTF-8"));
    assert!(error.contains("--help"));
    assert_eq!(
        arguments(vec!["portable".into(), "--list".into()]).unwrap(),
        strings(&["portable", "--list"])
    );
    assert!(options(arguments(vec!["λ".into()]).unwrap())
        .unwrap_err()
        .contains("unknown suite"));
}

#[test]
fn oci_artifacts_follow_actual_package_feature_and_socket_permissions() {
    let t = fixture();
    let socket = t.0.join("engine.sock");
    let binary = t.0.join("oci-test");
    for target in ["oci_engine", "newly_discovered_oci_target"] {
        for accessible in [false, true] {
            let mut h = host();
            h.sockets = vec![(socket.clone(), accessible)];
            h.root_prefix = Some(strings(&["sudo", "-n", "env", "PATH=/fixture/shell"]));
            let e = env(&[
                ("DOCKER_HOST", &format!("unix://{}", socket.display())),
                ("CARGO_TARGET_DIR", "/workspace-cache"),
                ("GH_TOKEN", "not-forwarded"),
            ]);
            assert!(requirements(Suite::LinuxOci, &h, &e, &t.0).is_empty());
            let mut c = Checks::new(Spy::default(), t.0.clone(), e);
            c.commands.replies.push_back(Outcome {
                code: 0,
                stdout: artifact(&binary, target, true),
            });
            let requires_root = h.engine_needs_root(&c.environment);
            assert_eq!(requires_root, !accessible);
            cargo_tests(
                &mut c,
                "seedbox-application",
                strings(&[
                    "cargo",
                    "test",
                    "-p",
                    "seedbox-application",
                    "--locked",
                    "--test",
                    target,
                ]),
                &strings(&["oci-tests"]),
                h.root_prefix.as_deref(),
                requires_root,
            )
            .unwrap();
            assert_eq!(c.commands.jobs.len(), 2);
            assert_eq!(
                c.commands.jobs[0].args,
                strings(&[
                    "cargo",
                    "test",
                    "-p",
                    "seedbox-application",
                    "--locked",
                    "--test",
                    target,
                    "--features",
                    "oci-tests",
                    "--no-run",
                    "--message-format=json"
                ])
            );
            assert_eq!(
                c.commands.jobs[0].environment["CARGO_TARGET_DIR"],
                "/workspace-cache"
            );
            let mut expected = Vec::new();
            if !accessible {
                expected = strings(&["sudo", "-n", "env", "PATH=/fixture/shell"]);
                expected.push(format!("DOCKER_HOST=unix://{}", socket.display()));
                expected.push(format!(
                    "TMPDIR={}",
                    c.commands.jobs[1].environment["TMPDIR"]
                ));
            }
            expected.extend([binary.to_string_lossy().into(), "--test-threads=1".into()]);
            assert_eq!(c.commands.jobs[1].args, expected);
        }
    }
    // Root-only sockets do not elevate unrelated application feature artifacts.
    let mut c = checks(&t.0);
    c.commands.replies.push_back(Outcome {
        code: 0,
        stdout: artifact(&binary, "unrelated", true),
    });
    cargo_tests(
        &mut c,
        "seedbox-application",
        strings(&["cargo", "test"]),
        &strings(&["unrelated-feature"]),
        Some(&strings(&["sudo", "-n", "env"])),
        true,
    )
    .unwrap();
    assert_eq!(
        c.commands.jobs[1].args,
        vec![
            binary.to_string_lossy().into_owned(),
            "--test-threads=1".to_string()
        ]
    );
}
#[test]
fn malformed_environment_is_fallible_without_lossy_paths_or_value_disclosure() {
    use std::os::unix::ffi::OsStringExt;
    let error = environment_values([(
        std::ffi::OsString::from_vec(b"NAME\xff".to_vec()),
        "secret-value".into(),
    )])
    .unwrap_err();
    assert!(error.contains("variable name"));
    assert!(error.contains("non-UTF-8"));
    assert!(!error.contains("secret"));
    let error = environment_values([(
        "SEEDBOX_TEST_KERNEL".into(),
        std::ffi::OsString::from_vec(b"secret-path\xff".to_vec()),
    )])
    .unwrap_err();
    assert!(error.contains("SEEDBOX_TEST_KERNEL"));
    assert!(error.contains("non-UTF-8"));
    assert!(error.contains("UTF-8 value"));
    assert!(!error.contains("secret-path"));
    assert_eq!(
        environment_values([("SEEDBOX_TEST_KERNEL".into(), "/valid/λ".into())]).unwrap(),
        env(&[("SEEDBOX_TEST_KERNEL", "/valid/λ")])
    );
}

#[test]
fn invalid_captured_process_stdout_is_invalid_data_and_fails_the_caller() {
    let t = fixture();
    let mut c = Checks::new(Real, t.0.clone(), std::env::vars().collect());
    let mut job = c.job(
        "shell-discovery",
        strings(&[
            "/bin/sh",
            "-c",
            "printf 'private-prefix\\377private-suffix.sh\\000'",
        ]),
    );
    job.capture = true;
    let error = c.commands.execute(&job).unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
    let message = error.to_string();
    assert!(message.contains("shell-discovery"));
    assert!(message.contains("UTF-8"));
    assert!(!message.contains("private-prefix"));
    assert!(!message.contains("private-suffix"));
    // A second independent invocation exercises the Checks failure accumulator,
    // not a retry accepting the first operation's invalid output.
    assert!(c.run(job).is_none());
    assert!(c.failed);
}
#[test]
fn valid_unicode_captured_process_stdout_is_preserved() {
    let t = fixture();
    let mut c = Checks::new(Real, t.0.clone(), std::env::vars().collect());
    let mut job = c.job(
        "unicode-output",
        strings(&["/bin/sh", "-c", "printf 'λ雪\\n'"]),
    );
    job.capture = true;
    assert_eq!(c.run(job).unwrap(), "λ雪\n");
    assert!(!c.failed);
}

/// Write an executable fixture with forks excluded until it is closed: sibling
/// tests in this binary spawn through `seedbox_exec` and must not copy its
/// writable descriptor (ETXTBSY). The checker cannot dev-depend on
/// seedbox-test, which it checks, so it uses the lock directly.
fn install_executable(path: &std::path::Path, contents: &str) {
    use std::os::unix::fs::PermissionsExt;
    let _writing = seedbox_exec::writing();
    fs::write(path, contents).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

#[test]
fn scan_only_policy_mode_is_explicit_and_cannot_select_other_work() {
    assert!(
        options(strings(&["--test-time-policy"]))
            .unwrap()
            .test_time_policy
    );
    assert!(!options(vec![]).unwrap().test_time_policy);
    for other in ["portable", "linux-apps", "--list", "--probe-linux"] {
        assert_eq!(
            options(strings(&["--test-time-policy", other])).unwrap_err(),
            "--test-time-policy must be used without suites or other modes"
        );
    }
}

#[test]
fn scan_only_stage_reports_success_findings_and_parse_failure() {
    let t = fixture();
    let file = t.0.join("crates/example/tests/fixture.rs");
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    fs::write(
        &file,
        "fn f(){activity::Controlled::sleep_until(&timer,deadline);}",
    )
    .unwrap();
    assert_eq!(test_time_policy_stage(&t.0).unwrap(), 0);
    fs::write(&file, "fn f(){tokio::time::sleep(delay);}").unwrap();
    assert_eq!(test_time_policy_stage(&t.0).unwrap(), 1);
    fs::write(&file, "not Rust").unwrap();
    assert!(test_time_policy_stage(&t.0)
        .unwrap_err()
        .contains("fixture.rs"));
}

#[cfg(target_os = "linux")]
#[test]
fn isolated_dr_requires_positive_preflights_without_root_or_kvm_probes() {
    let temp = fixture();
    for name in ["bin", "lib", "runtime/bin64", "cgroup"] {
        fs::create_dir_all(temp.0.join(name)).unwrap();
    }
    for name in [
        "bin/seedbox-dr-isolate",
        "bin/unix-pid1",
        "bin/unix-eagain",
        "bin/unix-supervisor",
        "bin/application",
        "runtime/bin64/drrun",
    ] {
        install_executable(&temp.0.join(name), "fixture");
    }
    fs::write(temp.0.join("lib/libpreserve.so"), "fixture").unwrap();
    let mut c = checks(&temp.0);
    c.environment = env(&[
        ("SEEDBOX_DYNAMORIO_FIXTURES", temp.0.to_str().unwrap()),
        (
            "SEEDBOX_DYNAMORIO_CGROUP_ROOT",
            temp.0.join("cgroup").to_str().unwrap(),
        ),
    ]);
    c.commands.replies.push_back(Outcome {
        code: 2,
        ..Outcome::default()
    });
    c.commands.replies.push_back(Outcome::default());
    let options = options(strings(&["dynamorio-isolated", "--list"])).unwrap();
    let h = observe(&mut c, &options.suites).unwrap();
    assert_eq!(coordinate(&mut c, &h, &options).unwrap(), 2);
    assert_eq!(c.commands.jobs.len(), 2);
    assert!(c.commands.jobs.iter().all(|j| j.args[1] == "preflight"));
    assert!(
        requirements(Suite::DynamorioIsolated, &h, &c.environment, &temp.0)
            .iter()
            .any(|s| s.contains("pid1 capability preflight"))
    );
    let h = observe(&mut c, &options.suites).unwrap();
    assert_eq!(coordinate(&mut c, &h, &options).unwrap(), 0);
}

#[cfg(target_os = "linux")]
#[test]
fn process_tree_boundary_reaps_nested_new_groups() {
    use std::io::{Read, Write};
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    };
    const MODE: &str = "SEEDBOX_CHECK_TREE_MODE";
    let mode = std::env::var(MODE).unwrap_or_default();
    if mode == "fixture" {
        use std::os::unix::process::CommandExt;
        let depth: u32 = std::env::var("SEEDBOX_CHECK_TREE_DEPTH")
            .unwrap_or_else(|_| "0".into())
            .parse()
            .unwrap();
        let _child = if depth < 2 {
            let mut command = std::process::Command::new(std::env::current_exe().unwrap());
            command
                .args([
                    "--exact",
                    "tests::process_tree_boundary_reaps_nested_new_groups",
                    "--nocapture",
                ])
                .env("SEEDBOX_CHECK_TREE_DEPTH", (depth + 1).to_string())
                .process_group(0);
            Some(seedbox_exec::spawn(&mut command).unwrap())
        } else {
            None
        };
        unsafe {
            libc::signal(libc::SIGTERM, libc::SIG_IGN);
        }
        println!("tree stdout preserved");
        eprintln!("tree stderr preserved");
        let mut ready = UnixStream::connect("ready.sock").unwrap();
        ready.write_all(&std::process::id().to_ne_bytes()).unwrap();
        let mut ack = [0];
        ready.read_exact(&mut ack).unwrap();
        if depth == 0 {
            if let Ok(code) = std::env::var("SEEDBOX_CHECK_TREE_EXIT") {
                std::process::exit(code.parse().unwrap());
            }
        }
        // Explicitly refuse TERM in all three fixtures to exercise escalation.
        unsafe {
            libc::signal(libc::SIGTERM, libc::SIG_IGN);
            loop {
                libc::pause();
            }
        }
    }
    if !mode.is_empty() {
        let listener = UnixListener::bind("ready.sock").unwrap();
        listener.set_nonblocking(true).unwrap();
        let expired = Arc::new(AtomicBool::new(false));
        let trigger = expired.clone();
        let cancel = mode.starts_with("cancel");
        let timeout = mode.starts_with("timeout");
        let owner = std::process::id();
        let observer = std::thread::spawn(move || {
            let mut identities = Vec::new();
            let mut streams = Vec::new();
            for _ in 0..3 {
                let (mut stream, _) =
                    seedbox_test_time::HangGuard::new("fixture readiness", Duration::from_secs(30))
                        .wait_for(|| match listener.accept() {
                            Ok(pair) => Some(pair),
                            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => None,
                            Err(e) => panic!("accept fixture: {e}"),
                        })
                        .unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(30)))
                    .unwrap();
                let mut bytes = [0; 4];
                stream.read_exact(&mut bytes).unwrap();
                let pid = u32::from_ne_bytes(bytes);
                let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) };
                assert!(fd >= 0);
                identities.push(unsafe { OwnedFd::from_raw_fd(fd as i32) });
                streams.push(stream);
            }
            for mut stream in streams {
                stream.write_all(&[1]).unwrap();
            }
            if cancel {
                unsafe {
                    libc::kill(owner as i32, libc::SIGTERM);
                }
            } else if timeout {
                trigger.store(true, Ordering::Release);
            }
            identities
        });
        let mut real = Real::install_signals().unwrap();
        let source = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../vendor/dynamorio/seedbox-tests/dynamorio/unix/supervisor.c");
        let compile = Job::new(
            "actual fixture supervisor",
            vec![
                "cc".into(),
                "-Wall".into(),
                "-Wextra".into(),
                "-Werror".into(),
                source.to_string_lossy().into(),
                "-o".into(),
                "supervisor".into(),
            ],
            &std::env::vars().collect(),
            &std::env::current_dir().unwrap(),
        );
        assert_eq!(real.execute(&compile).unwrap().code, 0);

        let mut environment: Environment = std::env::vars().collect();
        environment.insert(MODE.into(), "fixture".into());
        if mode == "success" || mode == "failure" {
            environment.insert(
                "SEEDBOX_CHECK_TREE_EXIT".into(),
                if mode == "success" { "0" } else { "7" }.into(),
            );
        }
        let mut job = Job::new(
            "tree",
            vec![
                "./supervisor".into(),
                std::env::current_exe().unwrap().to_string_lossy().into(),
                "--exact".into(),
                "tests::process_tree_boundary_reaps_nested_new_groups".into(),
                "--nocapture".into(),
            ],
            &environment,
            &std::env::current_dir().unwrap(),
        );
        if mode.ends_with("direct") {
            job.args.remove(0);
        }
        job.capture = true;
        let result = real.execute_until(&job, |start| {
            expired.load(Ordering::Acquire) || start.elapsed() >= Duration::from_secs(30)
        });
        if mode == "success" || mode == "failure" {
            let result = result.unwrap();
            assert_eq!(result.code, if mode == "success" { 0 } else { 7 });
            assert!(result.stdout.contains("tree stdout preserved"));
        } else {
            let error = result.unwrap_err();
            eprintln!("actual checker boundary: {mode}: {error}");
            assert!(error.to_string().contains("tree stdout preserved"));
            assert_eq!(
                error.kind(),
                if cancel {
                    std::io::ErrorKind::Interrupted
                } else {
                    std::io::ErrorKind::TimedOut
                }
            );
        }
        for identity in observer.join().unwrap() {
            let mut poll = libc::pollfd {
                fd: identity.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            assert_eq!(unsafe { libc::poll(&mut poll, 1, 30000) }, 1);
            assert_ne!(poll.revents & libc::POLLIN, 0);
            // Signal zero still succeeds for a zombie. ESRCH proves this
            // pidfd's task was reaped, independently of PID reuse.
            assert_eq!(
                unsafe {
                    libc::syscall(
                        libc::SYS_pidfd_send_signal,
                        identity.as_raw_fd(),
                        0,
                        std::ptr::null::<libc::siginfo_t>(),
                        0,
                    )
                },
                -1
            );
            assert_eq!(
                std::io::Error::last_os_error().raw_os_error(),
                Some(libc::ESRCH)
            );
        }
        assert_eq!(
            unsafe { libc::waitpid(-1, std::ptr::null_mut(), libc::WNOHANG) },
            -1
        );
        assert_eq!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::ECHILD)
        );
        return;
    }
    for mode in [
        "timeout",
        "cancel",
        "timeout-direct",
        "cancel-direct",
        "success",
        "failure",
    ] {
        let t = fixture();
        let mut environment: Environment = std::env::vars().collect();
        environment.insert(MODE.into(), mode.into());
        let mut job = Job::new(
            "tree boundary",
            vec![
                std::env::current_exe().unwrap().to_string_lossy().into(),
                "--exact".into(),
                "tests::process_tree_boundary_reaps_nested_new_groups".into(),
                "--nocapture".into(),
            ],
            &environment,
            &t.0,
        );
        job.capture = true;
        job.timeout = Some(Duration::from_secs(60));
        let result = Real.execute(&job).unwrap();
        assert_eq!(result.code, 0, "{}", result.stdout);
    }
}

#[cfg(target_os = "linux")]
#[test]
fn process_phase_output_is_bounded_and_survives_timeout() {
    let t = fixture();
    fs::create_dir(t.0.join("bin")).unwrap();
    let sources = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../vendor/dynamorio/seedbox-tests/dynamorio");
    let environment = std::env::vars().collect();
    let mut compile = Job::new(
        "phase supervisor",
        vec![
            "cc".into(),
            "-Wall".into(),
            "-Wextra".into(),
            "-Werror".into(),
            sources.join("unix/supervisor.c").to_string_lossy().into(),
            "-o".into(),
            t.0.join("bin/unix-supervisor").to_string_lossy().into(),
        ],
        &environment,
        &t.0,
    );
    compile.timeout = Some(Duration::from_secs(30));
    assert_eq!(Real.execute(&compile).unwrap().code, 0);
    let mut job = Job::new(
        "phase output",
        vec![
            "python3".into(),
            "-B".into(),
            sources
                .join("translator/phase_test.py")
                .to_string_lossy()
                .into(),
            t.0.to_string_lossy().into(),
        ],
        &environment,
        &t.0,
    );
    job.timeout = Some(Duration::from_secs(60));
    assert_eq!(Real.execute(&job).unwrap().code, 0);
}

#[test]
fn dr_failures_stream_before_a_later_target_timeout() {
    let t = fixture();
    let mut c = checks(&t.0);
    c.commands.replies.push_back(Outcome {
        code: 0,
        stdout: [
            "dynamorio",
            "dynamorio_isolated",
            "ordinary",
            "applications",
        ]
        .map(|target| artifact(&std::path::Path::new("/fixture").join(target), target, true))
        .join("\n"),
    });
    cargo_tests(
        &mut c,
        "seedbox-machine",
        words(&["cargo", "test"]),
        &[],
        None,
        false,
    )
    .unwrap();
    for job in &c.commands.jobs[1..] {
        assert!(job.args.contains(&"--test-threads=1".into()));
        assert_eq!(
            job.args.contains(&"--nocapture".into()),
            !job.name.ends_with("/ordinary")
        );
        let expected = match job.name.as_str() {
            "seedbox-machine/dynamorio" => Some(Duration::from_secs(5400)),
            "seedbox-machine/applications" => None,
            _ => Some(Duration::from_secs(1800)),
        };
        assert_eq!(job.timeout, expected);
    }
    assert_eq!(c.commands.jobs.len(), 5);
}

#[test]
fn skip_portable_selects_native_suites_explicitly() {
    assert_eq!(
        options(strings(&["dynamorio", "dynamorio-isolated", "dynamorio"]))
            .unwrap()
            .suites,
        [Suite::Portable, Suite::Dynamorio, Suite::DynamorioIsolated]
    );
    assert_eq!(
        options(strings(&[
            "--skip-portable",
            "dynamorio",
            "dynamorio-isolated"
        ]))
        .unwrap()
        .suites,
        [Suite::Dynamorio, Suite::DynamorioIsolated]
    );
    for args in [
        vec!["--skip-portable"],
        vec!["--skip-portable", "portable", "dynamorio"],
        vec!["--skip-portable", "--test-time-policy"],
    ] {
        assert!(options(strings(&args)).is_err());
    }
}

#[cfg(unix)]
#[test]
fn skip_portable_runs_only_selected_dr_target_without_portable_jobs() {
    for (suite, feature, target) in [
        ("dynamorio", "dynamorio-tests", "dynamorio"),
        (
            "dynamorio-isolated",
            "dynamorio-isolated-tests",
            "dynamorio_isolated",
        ),
    ] {
        let t = fixture();
        for file in [
            "runtime/bin64/drrun",
            "bin/application",
            "lib/libpreserve.so",
            "runtime/lib64/debug/libdynamorio.so",
            "bin/unix-supervisor",
            "bin/unix-signal-models-itimer",
            "bin/unix-pid1",
            "bin/unix-eagain",
            "bin/seedbox-dr-isolate",
        ] {
            let path = t.0.join(file);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            install_executable(&path, "fixture");
        }
        fs::create_dir(t.0.join("cgroup")).unwrap();
        let mut c = checks(&t.0);
        c.environment = env(&[
            ("SEEDBOX_DYNAMORIO_FIXTURES", t.0.to_str().unwrap()),
            ("SEEDBOX_DYNAMORIO_DEBUG_FIXTURES", t.0.to_str().unwrap()),
            (
                "SEEDBOX_DYNAMORIO_CGROUP_ROOT",
                t.0.join("cgroup").to_str().unwrap(),
            ),
        ]);
        let mut h = host();
        h.tools.extend(strings(&[
            "dynamorio-isolate-pid1",
            "dynamorio-isolate-pids",
        ]));
        c.commands.replies.extend([
            Outcome {
                code: 0,
                stdout: json!({"packages": [{
                    "name": "seedbox-machine",
                    "features": {feature: []},
                    "metadata": {"seedbox-check": {"suites": {suite: [feature]}}},
                    "targets": [{"name": target, "kind": ["test"], "required-features": [feature]}]
                }]})
                .to_string(),
            },
            Outcome {
                code: 0,
                stdout: artifact(std::path::Path::new("/fixture/test"), target, true),
            },
            Outcome::default(),
        ]);
        let o = options(strings(&["--skip-portable", suite])).unwrap();
        assert_eq!(coordinate(&mut c, &h, &o).unwrap(), 0);
        assert_eq!(
            c.commands
                .jobs
                .iter()
                .map(|j| j.name.as_str())
                .collect::<Vec<_>>(),
            [
                "test-targets",
                "seedbox-machine-build",
                &format!("seedbox-machine/{target}")
            ]
        );
        assert!(c.commands.jobs[1].args.contains(&feature.into()));
    }
}
