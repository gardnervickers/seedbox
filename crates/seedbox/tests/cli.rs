use seedbox_test::process::Guarded;
use std::{
    fs,
    path::Path,
    process::{Command, Output},
};

/// Run the CLI with a scrubbed environment: no `SEEDBOX_*`, `CARGO*` or
/// `SUDO_USER` variables, `HOME` and scratch storage at `cwd`, and `PATH` set to
/// `path` (empty if `None`), so no default can come from the developer's machine.
fn seedbox_with(args: &[&str], cwd: &Path, path: Option<&Path>) -> Output {
    let _server_cleanup = ServerCleanup(cwd.join(".local/state/seedbox/server.sock"));
    Command::new(env!("CARGO_BIN_EXE_seedbox"))
        .args(args)
        .current_dir(cwd)
        .env_clear()
        .env("HOME", cwd)
        .env("TMPDIR", cwd)
        .env("SEEDBOX_ASSET_DIR", cwd.join("assets"))
        .env("PATH", path.map(Path::as_os_str).unwrap_or_default())
        .guarded_output()
        .unwrap()
}

/// A command may automatically start a daemon in this test's private HOME.
struct ServerCleanup(std::path::PathBuf);
impl Drop for ServerCleanup {
    fn drop(&mut self) {
        if !self.0.exists() {
            return;
        }
        let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        else {
            return;
        };
        let Ok(client) = seedbox_client::Client::connect_to(&self.0) else {
            return;
        };
        let Ok(info) = runtime.block_on(client.info()) else {
            return;
        };
        // SAFETY: this server answered on the socket inside this test's private HOME.
        unsafe {
            libc::kill(info.process_id as i32, libc::SIGTERM);
        }
        seedbox_test_time::HangGuard::new(
            "private CLI server closes its listener after SIGTERM",
            std::time::Duration::from_secs(30),
        )
        .wait_for(|| {
            std::os::unix::net::UnixStream::connect(&self.0)
                .is_err()
                .then_some(())
        })
        .unwrap();
    }
}

fn seedbox(args: &[&str], cwd: &Path) -> Output {
    seedbox_with(args, cwd, None)
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

/// A valid project reaches Driver platform admission before archive lookup.
/// Linux ARM64 has no native Driver.
fn unavailable_driver_stderr(asset_directory: &Path) -> String {
    if cfg!(any(
        all(target_os = "linux", target_arch = "x86_64"),
        all(target_os = "macos", target_arch = "aarch64")
    )) {
        let archive = asset_directory
            .join(std::env::consts::ARCH)
            .join("driver-runtime.tar.gz");
        format!("error: driver runtime {}: {}; run cargo xtask build-assets or supply a complete runtime archive\n", archive.display(), std::io::Error::from_raw_os_error(2))
    } else {
        "error: Driver readiness requires Linux x86-64 or macOS aarch64\n".into()
    }
}

mod backend_authority;

#[cfg(unix)]
#[test]
fn long_server_state_path_fails_before_creating_state() {
    let directory = tempfile::tempdir().unwrap();
    let state = directory.path().join("s".repeat(200));
    let output = seedbox(
        &[
            "server",
            "start",
            "--foreground",
            "--state",
            state.to_str().unwrap(),
        ],
        directory.path(),
    );
    assert_eq!(output.status.code(), Some(2));
    assert!(output.stdout.is_empty());
    assert_eq!(stderr(&output), format!(
        "error: server socket {}: invalid local socket path; set SEEDBOX_STATE to a shorter directory\n",
        state.join("server.sock").display()
    ));
    assert!(!state.exists());
}

#[test]
fn explicit_asset_directory_overrides_bundled_driver_without_build_tools() {
    // Hard-link instead of copying: a copy holds a writable descriptor that a
    // concurrently forked test child can inherit, making exec fail with ETXTBSY.
    // CARGO_TARGET_TMPDIR shares the binary's filesystem, so linking works.
    let directory = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let root = directory.path().canonicalize().unwrap();
    fs::write(
        root.join("seedbox.yaml"),
        "name: test\noracle: {image: busybox}\n",
    )
    .unwrap();
    let binary = root.join("seedbox");
    fs::hard_link(env!("CARGO_BIN_EXE_seedbox"), &binary).unwrap();
    let output = Command::new(&binary)
        .arg("check")
        .current_dir(&root)
        .env_clear()
        .env("HOME", &root)
        .env("SEEDBOX_ASSET_DIR", &root)
        .env("PATH", "")
        .guarded_output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
    assert_eq!(stderr(&output), unavailable_driver_stderr(&root));
    assert!(output.stdout.is_empty());
    assert!(!root.join(".seedbox").exists());
    assert!(!root.join(".local/state/seedbox").exists());
}

#[test]
fn version_and_help_describe_the_builtin_engine_without_exposing_worker_dispatch() {
    let directory = tempfile::tempdir().unwrap();

    let version = seedbox(&["--version"], directory.path());
    assert!(version.status.success());
    assert_eq!(
        String::from_utf8_lossy(&version.stdout),
        format!(
            "seedbox {}\n",
            seedbox_application::engine::SIMULATOR_VERSION
        )
    );
    assert!(version.stderr.is_empty());

    let root_help = seedbox(&["--help"], directory.path());
    assert!(root_help.status.success());
    let help = String::from_utf8_lossy(&root_help.stdout);
    assert!(
        help.contains("seedbox [RUN OPTIONS] [PROJECT | CHECKPOINT]"),
        "{help}"
    );
    assert!(!help.contains("__engine"), "{help}");

    let run_help = seedbox(&["help", "run"], directory.path());
    assert!(run_help.status.success());
    let help = String::from_utf8_lossy(&run_help.stdout);
    assert!(help.contains("--detach"), "{help}");
    assert!(help.contains("--paused"), "{help}");
    assert!(help.contains("--seed"), "{help}");
    // Project files carry no seed; only the server or a document supplies one.
    assert!(!help.contains("project seed"), "{help}");

    let replay_help = seedbox(&["help", "replay"], directory.path());
    assert!(replay_help.status.success());
    let help = String::from_utf8_lossy(&replay_help.stdout);
    assert!(help.contains("--detach"), "{help}");
    assert!(help.contains("--paused"), "{help}");
    assert!(!help.contains("--seed"), "{help}");

    let from = seedbox(&["run", "--from", "k7m2p9qx"], directory.path());
    assert_eq!(from.status.code(), Some(2));
    assert!(stderr(&from).contains("unexpected argument '--from'"));
}

#[test]
fn internal_dispatch_rejects_missing_and_unknown_contracts_before_cli_state_setup() {
    let directory = tempfile::tempdir().unwrap();
    for args in [&["__engine"][..], &["__engine", "unknown-contract"]] {
        let output = seedbox(args, directory.path());
        assert_eq!(
            output.status.code(),
            Some(2),
            "{args:?}: {}",
            stderr(&output)
        );
        assert!(output.stdout.is_empty(), "{args:?}");
        assert!(
            stderr(&output).contains("internal engine contract"),
            "{args:?}: {}",
            stderr(&output)
        );
        assert!(!directory.path().join(".seedbox").exists(), "{args:?}");
    }
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[test]
fn driver_worker_requires_a_request_without_state_or_external_tools() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let tools = root.join("tools");
    fs::create_dir(&tools).unwrap();
    let marker = root.join("tool-called");
    let cargo = tools.join("cargo");
    seedbox_test::process::install_executable(
        &cargo,
        format!(
            "#!/bin/sh\necho invoked >> '{}'\nexit 0\n",
            marker.display()
        )
        .as_bytes(),
        0o755,
    )
    .unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_seedbox"))
        .args(["__engine", "driver-world-v1"])
        .current_dir(root)
        .env_clear()
        .env("HOME", root)
        .env("SEEDBOX_ASSET_DIR", root)
        .env("PATH", &tools)
        .env("CARGO", &cargo)
        .env("CARGO_MANIFEST_DIR", env!("CARGO_MANIFEST_DIR"))
        .guarded_output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2), "{}", stderr(&output));
    assert!(output.stdout.is_empty());
    assert!(
        stderr(&output).contains("driver-world-v1 needs exactly --request PATH"),
        "{}",
        stderr(&output)
    );
    assert!(!marker.exists(), "worker invoked external cargo");
    assert!(!root.join(".seedbox").exists());
}

#[test]
fn check_validates_project_before_host_readiness() {
    let directory = tempfile::tempdir().unwrap();
    let source = directory.path().join("seedbox.yaml");
    let yaml = "name: cli-test\noracle: {image: example/workload:v1}\n";
    fs::write(&source, yaml).unwrap();
    let success = seedbox(&["check", "seedbox.yaml", "--json"], directory.path());
    assert_eq!(success.status.code(), Some(2));
    assert_eq!(
        stderr(&success),
        unavailable_driver_stderr(&directory.path().join("assets"))
    );
    assert!(success.stdout.is_empty());
    fs::write(
        &source,
        yaml.replace(
            "image: example/workload:v1",
            "image: example/workload:v1, volumes: [./host:/data]",
        ),
    )
    .unwrap();
    let failure = seedbox(&["check", "seedbox.yaml"], directory.path());
    assert_eq!(failure.status.code(), Some(2));
    assert!(stderr(&failure).contains("invalid type: sequence"));
    assert!(!directory.path().join("runs").exists());
}

#[test]
fn project_argument_defaults_to_the_project_directory() {
    let directory = tempfile::tempdir().unwrap();
    let project = directory.path().join("demo");
    let created = seedbox(&["init", "demo"], directory.path());
    assert!(created.status.success());
    assert_eq!(String::from_utf8_lossy(&created.stdout), "CREATED: demo\n");
    let redis = seedbox(&["init", "redis", "--template", "redis"], directory.path());
    assert!(redis.status.success());
    for name in ["demo", "redis"] {
        let document: serde_yaml_ng::Value = serde_yaml_ng::from_str(
            &fs::read_to_string(directory.path().join(name).join("seedbox.yaml")).unwrap(),
        )
        .unwrap();
        assert!(document.get("simulator").is_none(), "{name}");
    }
    for args in [&["check"][..], &["check", "."], &["check", "seedbox.yaml"]] {
        let output = seedbox(args, &project);
        assert_eq!(output.status.code(), Some(2), "{args:?}");
        assert_eq!(
            stderr(&output),
            unavailable_driver_stderr(&project.join("assets")),
            "{args:?}"
        );
        assert!(output.stdout.is_empty());
    }
    let output = seedbox(&["check", "demo"], directory.path());
    assert_eq!(output.status.code(), Some(2));
    assert_eq!(
        stderr(&output),
        unavailable_driver_stderr(&directory.path().join("assets"))
    );
    assert!(output.stdout.is_empty());
}

#[test]
fn setup_errors_name_the_missing_input_and_the_fix() {
    let directory = tempfile::tempdir().unwrap();
    let cwd = directory.path();
    let cases: [(&[&str], &str); 3] = [
        (
            &["init", "."],
            "error: .: already exists; choose a new directory\n",
        ),
        (
            &["check", "nope.yaml"],
            "error: project file nope.yaml: not found\n",
        ),
        (
            &["check"],
            "error: no project file found; searched:\n  ./seedbox.yaml\n  ./seedbox.yml\npass the file path directly\n",
        ),
    ];
    for (args, expected) in cases {
        let output = seedbox(args, cwd);
        assert_eq!(output.status.code(), Some(2), "{args:?}");
        assert_eq!(stderr(&output), expected, "{args:?}");
    }
}

#[test]
fn bad_values_are_usage_errors() {
    let directory = tempfile::tempdir().unwrap();
    let output = seedbox(&["init", "x", "--template", "bogus"], directory.path());
    assert_eq!(output.status.code(), Some(2));
    assert!(stderr(&output).contains("possible values: etcd, redis"));
}

#[test]
fn seed_range_bounds_and_help_are_public_before_runtime_inputs_or_state() {
    let directory = tempfile::tempdir().unwrap();
    assert!(seedbox(&["init", "demo"], directory.path())
        .status
        .success());
    let project = directory.path().join("demo");
    for count in ["0", "4097", "nope"] {
        let output = seedbox(&["run", "--count", count], &project);
        assert_eq!(output.status.code(), Some(2));
        assert!(stderr(&output).contains("--count"));
    }
    let overflow = seedbox(
        &["run", "--seed", "18446744073709551615", "--count", "2"],
        &project,
    );
    assert_eq!(stderr(&overflow), "error: seed range overflows u64\n");
    for flag in [
        "--workers",
        "--machine-workers",
        "--cpu",
        "--runtime-assets",
        "--watchdog-ms",
    ] {
        let output = seedbox(&["run", flag, "1"], &project);
        assert_eq!(output.status.code(), Some(2));
        assert!(stderr(&output).contains("unexpected argument"));
    }
    let help = seedbox(&["help", "run"], &project);
    assert!(help.status.success());
    let text = String::from_utf8_lossy(&help.stdout);
    assert!(text.contains("--count") && text.contains("--detach") && text.contains("--json"));
    assert!(text.contains("--paused"));
    assert!(!text.contains("--workers"));
    assert!(!text.contains("--machine-workers"));
    assert!(!project.join(".seedbox").exists());
}

#[test]
fn check_help_ranges_and_missing_inputs_follow_cli_contract() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let help = seedbox(&["help", "check"], root);
    assert!(help.status.success());
    let text = String::from_utf8(help.stdout).unwrap();
    assert!(text.contains("host"));
    assert!(text.contains("--json"), "{text}");
    for flag in [
        "--kernel",
        "--vmm",
        "--runtime-assets",
        "--mke2fs",
        "--cpu",
        "--builder",
        "--undo",
        "--memory-mb",
        "--guest-init",
    ] {
        assert!(!text.contains(flag), "{text}");
    }
    assert!(text.contains("--json"));
    let invalid_timebase = seedbox(&["check", "--timebase", "invalid"], root);
    assert_eq!(invalid_timebase.status.code(), Some(2));
    assert!(stderr(&invalid_timebase).contains("--timebase"));
    assert!(!root.join(".seedbox").exists());
}

#[test]
fn check_reports_missing_driver_inputs_without_downloads() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    fs::write(
        root.join("seedbox.yaml"),
        "name: test\noracle: {image: busybox}\n",
    )
    .unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_seedbox"))
        .args(["check", "--json"])
        .current_dir(root)
        .env_clear()
        .env("HOME", root)
        .env("SEEDBOX_ASSET_DIR", root)
        .env("PATH", "")
        .env("GH_TOKEN", "invalid\ncredential")
        .guarded_output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
    assert_eq!(stderr(&output), unavailable_driver_stderr(root));
    assert!(output.stdout.is_empty());
    assert!(!root.join(".seedbox").exists());
    assert!(!root.join(".local/state/seedbox").exists());
}

#[test]
fn check_executes_no_tools_and_creates_no_state() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::write(
        root.join("seedbox.yaml"),
        "name: test\noracle: {image: busybox}\n",
    )
    .unwrap();
    let tools = root.join("tools");
    fs::create_dir(&tools).unwrap();
    let marker = root.join("tool-called");
    for name in ["cargo", "podman", "skopeo", "umoci"] {
        let tool = tools.join(name);
        seedbox_test::process::install_executable(
            &tool,
            format!(
                "#!/bin/sh\necho invoked >> '{}'\nexit 0\n",
                marker.display()
            )
            .as_bytes(),
            0o755,
        )
        .unwrap();
    }
    for json in [false, true] {
        let mut command = Command::new(env!("CARGO_BIN_EXE_seedbox"));
        command.arg("check");
        if json {
            command.arg("--json");
        }
        let output = command
            .current_dir(root)
            .env_clear()
            .env("HOME", root)
            .env("PATH", &tools)
            .env("CARGO_MANIFEST_DIR", env!("CARGO_MANIFEST_DIR"))
            .env("CARGO", tools.join("cargo"))
            .env("SEEDBOX_STATE", root.join("unwanted-state"))
            .env("SEEDBOX_ASSET_DIR", root)
            .guarded_output()
            .unwrap();
        assert_eq!(output.status.code(), Some(2), "{}", stderr(&output));
        assert_eq!(stderr(&output), unavailable_driver_stderr(root));
        assert!(output.stdout.is_empty());
        assert!(
            !marker.exists(),
            "doctor invoked a runtime/build/preparation program"
        );
        assert!(!root.join("unwanted-state").exists());
        assert!(!root.join(".seedbox").exists());
        assert!(!root.join("output").exists());
    }
}

#[test]
fn logs_help_is_portable_and_has_shared_server_options() {
    let tmp = tempfile::tempdir().unwrap();
    let out = seedbox(&["help", "logs"], tmp.path());
    assert!(out.status.success());
    let help = String::from_utf8_lossy(&out.stdout);
    assert!(help.contains("--since") && help.contains("--stream") && help.contains("--follow"));
    assert!(help.contains("--state"));
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[test]
fn invalid_relocated_driver_package_is_rejected_without_downloads_or_tools() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    assert!(seedbox(&["init", "demo"], root).status.success());
    let project = root.join("demo");
    let assets = project.join("assets").join(std::env::consts::ARCH);
    fs::create_dir_all(&assets).unwrap();
    let archive = assets.join("driver-runtime.tar.gz");
    fs::write(&archive, b"not an archive").unwrap();
    let output = seedbox(&["check"], &project);
    assert_eq!(output.status.code(), Some(2));
    assert!(output.stdout.is_empty());
    assert_eq!(stderr(&output), format!("error: driver runtime {}: invalid gzip header; run cargo xtask build-assets or supply a complete runtime archive\n", archive.display()));
    assert!(!stderr(&output).contains("downloading"));
    assert!(!project.join("prepared.json").exists());
    assert!(!project.join(".seedbox/runs").exists());
}

#[test]
fn omitted_run_subcommand_accepts_the_same_project_argument() {
    let directory = tempfile::tempdir().unwrap();
    let explicit = seedbox(&["run", "missing.yaml"], directory.path());
    let shorthand = seedbox(&["missing.yaml"], directory.path());
    assert_eq!(explicit.status.code(), Some(2));
    assert_eq!(explicit.status.code(), shorthand.status.code());
    assert_eq!(stderr(&explicit), stderr(&shorthand));
    assert_eq!(
        stderr(&shorthand),
        "error: project file missing.yaml: not found\n"
    );
}

#[test]
fn playback_validates_its_positional_id_before_starting_a_server() {
    let directory = tempfile::tempdir().unwrap();
    let output = seedbox(
        &["show", "--view", "playback", "invalid", "--json"],
        directory.path(),
    );
    assert_eq!(output.status.code(), Some(2));
    assert!(output.stdout.is_empty());
    assert!(stderr(&output).contains("simulation ID must contain eight characters"));
}

#[test]
fn playback_mutations_reject_invalid_rates_and_request_ids_before_connecting() {
    let directory = tempfile::tempdir().unwrap();
    for (args, phrase) in [
        (vec!["control", "rate", "k7m2p9qx", "1/0"], "rate must be"),
        (
            vec!["control", "rate", "k7m2p9qx", "4294967296"],
            "rate must be",
        ),
        (
            vec!["control", "pause", "k7m2p9qx", "--request-id", "bad/id"],
            "request ID must be",
        ),
        (
            vec!["control", "receipt", "k7m2p9qx", "bad/id"],
            "request ID must be",
        ),
    ] {
        let output = seedbox(&args, directory.path());
        assert_eq!(output.status.code(), Some(2));
        assert!(output.stdout.is_empty());
        assert!(stderr(&output).contains(phrase), "{}", stderr(&output));
    }
}

#[test]
fn observation_flags_are_validated_before_connecting() {
    let directory = tempfile::tempdir().unwrap();
    for (args, phrase) in [
        (
            vec!["wait", "k7m2p9qx", "--for", "bogus"],
            "unknown condition",
        ),
        (
            vec!["wait", "k7m2p9qx", "--for", "machine/n3=up"],
            "unknown machine condition",
        ),
        (
            vec!["wait", "k7m2p9qx", "--for", "fault/p1=done"],
            "unknown fault status",
        ),
        (vec!["wait", "k7m2p9qx"], "--for <CONDITION>"),
        (
            vec!["wait", "k7m2p9qx", "--for", "paused", "--timeout", "soon"],
            "--timeout",
        ),
        (vec!["logs", "k7m2p9qx", "--since", "soon"], "--since"),
        (vec!["logs", "k7m2p9qx", "--until", "later"], "--until"),
        (vec!["logs", "k7m2p9qx", "--tail", "many"], "--tail"),
        (
            vec!["logs", "k7m2p9qx", "--incarnation", "first"],
            "--incarnation",
        ),
        (
            vec!["show", "--view", "world", "invalid"],
            "simulation ID must contain",
        ),
        (
            vec!["show", "--view", "timeline", "invalid"],
            "simulation ID must contain",
        ),
        (
            vec!["events", "invalid", "--follow"],
            "simulation ID must contain",
        ),
    ] {
        let output = seedbox(&args, directory.path());
        assert_eq!(output.status.code(), Some(2), "{args:?}");
        assert!(output.stdout.is_empty(), "{args:?}");
        assert!(
            stderr(&output).contains(phrase),
            "{args:?}: {}",
            stderr(&output)
        );
    }
    if std::time::Instant::now()
        .checked_add(std::time::Duration::from_nanos(u64::MAX))
        .is_none()
    {
        let output = seedbox(
            &[
                "wait",
                "k7m2p9qx",
                "--for",
                "paused",
                "--timeout",
                "18446744073709551615ns",
            ],
            directory.path(),
        );
        assert_eq!(output.status.code(), Some(2));
        assert!(output.stdout.is_empty());
        assert!(
            stderr(&output).contains("wait timeout exceeds host clock range"),
            "{}",
            stderr(&output)
        );
        assert!(!directory
            .path()
            .join(".local/state/seedbox/server.sock")
            .exists());
    }
}

#[test]
fn observation_commands_document_following_and_conditions() {
    let directory = tempfile::tempdir().unwrap();
    let logs = seedbox(&["help", "logs"], directory.path());
    let text = String::from_utf8_lossy(&logs.stdout);
    for flag in ["--follow", "--tail", "--since", "--until", "--incarnation"] {
        assert!(text.contains(flag), "logs help lacks {flag}:\n{text}");
    }
    let wait = seedbox(&["help", "wait"], directory.path());
    let text = String::from_utf8_lossy(&wait.stdout);
    for phrase in ["machine/NAME=CONDITION", "fault/ID-OR-HANDLE=STATUS", "124"] {
        assert!(text.contains(phrase), "wait help lacks {phrase}:\n{text}");
    }
}

#[test]
fn fault_input_errors_are_reported_before_connecting() {
    let directory = tempfile::tempdir().unwrap();
    let cwd = directory.path();
    let missing = seedbox(&["control", "inject", "k7m2p9qx", "missing.yaml"], cwd);
    assert_eq!(missing.status.code(), Some(2));
    assert!(missing.stdout.is_empty());
    assert_eq!(
        stderr(&missing),
        "error: fault missing.yaml: No such file or directory (os error 2)\n"
    );
    fs::write(cwd.join("invalid.yaml"), "action: nonexistent\n").unwrap();
    let invalid = seedbox(&["control", "inject", "k7m2p9qx", "invalid.yaml"], cwd);
    assert_eq!(invalid.status.code(), Some(2));
    assert!(invalid.stdout.is_empty());
    assert!(stderr(&invalid)
        .contains("error: fault invalid.yaml: action: unknown variant `nonexistent`"));
    fs::write(cwd.join("empty.yaml"), "").unwrap();
    let empty = seedbox(&["control", "inject", "k7m2p9qx", "empty.yaml"], cwd);
    assert_eq!(empty.status.code(), Some(2));
    assert!(empty.stdout.is_empty());
    assert!(
        stderr(&empty).starts_with("error: fault empty.yaml: "),
        "{}",
        stderr(&empty)
    );
    fs::write(cwd.join("large.yaml"), vec![b' '; 65537]).unwrap();
    let large = seedbox(&["control", "inject", "k7m2p9qx", "large.yaml"], cwd);
    assert_eq!(large.status.code(), Some(2));
    assert_eq!(
        stderr(&large),
        "error: fault large.yaml: exceeds 65536 bytes\n"
    );
}

#[test]
fn completion_is_silent_without_a_server_and_never_starts_one() {
    let root = tempfile::tempdir().unwrap();
    let result = seedbox(&["__complete", "--", "logs", ""], root.path());
    assert!(result.status.success());
    assert!(result.stdout.is_empty());
    assert!(result.stderr.is_empty());
    assert!(!root
        .path()
        .join(".local/state/seedbox/server.sock")
        .exists());
    let result = seedbox(&["__complete", "--", "lo"], root.path());
    assert!(result.status.success());
    assert!(String::from_utf8_lossy(&result.stdout)
        .lines()
        .any(|line| line == "logs"));
    for shell in ["bash", "zsh", "fish"] {
        let result = seedbox(&["completions", shell], root.path());
        assert!(result.status.success());
        assert!(String::from_utf8_lossy(&result.stdout).contains("__complete"));
    }
}

#[cfg(unix)]
#[test]
fn tui_requires_an_interactive_terminal_before_starting_a_server() {
    let directory = tempfile::tempdir().unwrap();
    let output = seedbox(&["tui"], directory.path());
    assert_eq!(output.status.code(), Some(2));
    assert!(output.stdout.is_empty());
    assert_eq!(
        stderr(&output),
        "error: seedbox tui needs an interactive terminal; use seedbox events or seedbox show from scripts\n"
    );
    assert!(!directory.path().join(".local/state/seedbox").exists());
}

#[test]
fn unknown_project_fields_are_rejected_without_creating_state() {
    let directory = tempfile::tempdir().unwrap();
    for (project, field) in [
        (
            "name: typo\noracle: {image: busybox}\nservices: {}\n",
            "services",
        ),
        (
            "name: typo\noracle: {image: busybox}\nsimulator: {quantum: 1ms, bogus: 1}\n",
            "bogus",
        ),
    ] {
        fs::write(directory.path().join("seedbox.yaml"), project).unwrap();
        let output = seedbox(&["check", "."], directory.path());
        assert_eq!(output.status.code(), Some(2));
        assert!(
            stderr(&output).contains(&format!("unknown field `{field}`")),
            "{}",
            stderr(&output)
        );
        assert!(output.stdout.is_empty());
        assert!(!directory.path().join(".seedbox").exists());
    }
}

#[test]
fn native_project_discovery_validates_oracle_before_host_admission() {
    let directory = tempfile::tempdir().unwrap();
    fs::write(directory.path().join("seedbox.yaml"), "name: native\nmachines:\n  app: {image: app}\noracle: {image: checker}\nnetwork: {latency: 2ms}\n").unwrap();
    let output = seedbox(&["check", ".", "--json"], directory.path());
    assert_eq!(output.status.code(), Some(2));
    assert_eq!(
        stderr(&output),
        unavailable_driver_stderr(&directory.path().join("assets"))
    );
    assert!(output.stdout.is_empty());
    // Parsing must still precede host admission, including on unsupported hosts.
    fs::write(directory.path().join("seedbox.yaml"), "name: native\n").unwrap();
    let invalid = seedbox(&["check", "."], directory.path());
    assert_eq!(invalid.status.code(), Some(2));
    assert_eq!(stderr(&invalid), "error: missing field `oracle`\n");
    assert!(invalid.stdout.is_empty());
    let output = seedbox(&["run", ".", "--wall-time", "0s"], directory.path());
    assert_eq!(output.status.code(), Some(2));
    assert!(stderr(&output).contains("--wall-time"));
    assert!(stderr(&output).contains("duration must be positive"));
}

#[test]
fn volume_sizes_validate_before_host_admission() {
    let directory = tempfile::tempdir().unwrap();
    let project = |volumes: &str| {
        fs::write(
            directory.path().join("seedbox.yaml"),
            format!("name: sized\nmachines:\n  db:\n    image: app\n    volumes:\n{volumes}oracle: {{image: checker}}\n"),
        )
        .unwrap();
        seedbox(&["check", "."], directory.path())
    };
    let output = project("      data: {target: /data, size: 4GiB}\n      wal: {target: /wal}\n");
    assert_eq!(output.status.code(), Some(2));
    assert_eq!(
        stderr(&output),
        unavailable_driver_stderr(&directory.path().join("assets"))
    );
    for size in ["4GB", "4096", "1.5GiB", "128GiB"] {
        let output = project(&format!("      data: {{target: /data, size: {size}}}\n"));
        assert_eq!(output.status.code(), Some(2), "{size}");
        assert!(
            stderr(&output).contains(&format!("size \"{size}\": expected a whole number of MiB or GiB such as 4GiB or 512MiB, from 16MiB to 64GiB")),
            "{size}: {}",
            stderr(&output)
        );
    }
    let output = project(
        "      data: {target: /data, size: 40GiB}\n      wal: {target: /wal, size: 30GiB}\n",
    );
    assert_eq!(output.status.code(), Some(2));
    assert!(
        stderr(&output).contains("volume sizes total 70GiB, above the 64GiB limit for one machine"),
        "{}",
        stderr(&output)
    );
}

#[test]
fn capacity_help_explains_resident_slots_and_accepts_json() {
    let directory = tempfile::tempdir().unwrap();
    let output = seedbox(&["server", "status", "--help"], directory.path());
    assert!(output.status.success());
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(stdout.contains("capacity"));
    assert!(stdout.contains("--json"));
    let output = seedbox(&["server", "status", "--unexpected"], directory.path());
    assert_eq!(output.status.code(), Some(2));
    assert!(stderr(&output).contains("--unexpected"));
}

#[test]
fn machine_workers_is_neither_an_option_nor_a_project_field() {
    let root = tempfile::tempdir().unwrap();
    for command in ["run", "replay"] {
        let help = seedbox(&[command, "--help"], root.path());
        assert!(help.status.success(), "{command}: {}", stderr(&help));
        let text = String::from_utf8_lossy(&help.stdout);
        assert!(!text.contains("--machine-workers"), "{command}: {text}");
        let output = seedbox(
            &[command, "k7m2p9qx", "--machine-workers", "4"],
            root.path(),
        );
        assert_eq!(output.status.code(), Some(2), "{command}");
        assert!(output.stdout.is_empty());
        assert!(
            stderr(&output).contains("unexpected argument '--machine-workers'"),
            "{command}: {}",
            stderr(&output)
        );
    }
    let project = root.path().join("seedbox.yaml");
    fs::write(
        &project,
        "name: demo\noracle: {image: test}\nsimulator: {machineWorkers: 4}\n",
    )
    .unwrap();
    let output = seedbox(&["check", "seedbox.yaml"], root.path());
    assert_eq!(output.status.code(), Some(2));
    assert!(
        stderr(&output).contains("machineWorkers"),
        "{}",
        stderr(&output)
    );
}

#[test]
fn backend_flag_is_typed_and_only_on_execution_commands() {
    let root = tempfile::tempdir().unwrap();
    for command in ["run", "replay"] {
        let help = seedbox(&[command, "--help"], root.path());
        assert!(help.status.success(), "{command}: {}", stderr(&help));
        let text = String::from_utf8_lossy(&help.stdout);
        if command == "run" {
            assert!(
                text.split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" ")
                    .contains("without KVM"),
                "{text}"
            );
        }
        assert!(
            text.contains("--backend") && text.contains("pv") && text.contains("tcg"),
            "{command}: {text}"
        );
        let invalid = seedbox(&[command, "--backend", "not-a-backend"], root.path());
        assert_eq!(invalid.status.code(), Some(2));
        assert!(
            stderr(&invalid).contains("not-a-backend"),
            "{}",
            stderr(&invalid)
        );
    }
    for command in ["init", "show", "checkpoint"] {
        let help = seedbox(&[command, "--help"], root.path());
        assert!(help.status.success());
        assert!(!String::from_utf8_lossy(&help.stdout).contains("--backend"));
    }
}

#[cfg(unix)]
mod checkpoint_history;
#[cfg(unix)]
#[test]
fn show_world_prints_machine_and_link_tables() {
    use seedbox_api::{
        LinkCounters, LinkPolicy, LinkState, MachineCondition, MachineState, WorldState,
    };
    let directory = tempfile::tempdir().unwrap();
    let machine = |name: &str, oracle| MachineState {
        name: name.into(),
        incarnation: 0,
        condition: MachineCondition::Ready,
        exit_code: None,
        out_of_memory_kills: Vec::new(),
        application_oom_killed: false,
        throttle_permille: None,
        oracle,
        last_transition: None,
        last_transition_at_ns: None,
        condition_since_ns: None,
        application: Default::default(),
    };
    let link = |from: &str, to: &str, cut: Option<&str>| LinkState {
        from: from.into(),
        to: to.into(),
        policy: LinkPolicy {
            latency_ns: 2_500_000,
            jitter_ns: 500_000,
            loss_ppm: 100,
            bandwidth_bps: None,
        },
        partitioned_by: cut.map(Into::into),
        shaped_by: None,
        counters: LinkCounters {
            scheduled: 12,
            partition_dropped: 3,
            loss_dropped: 1,
            bytes: 960,
            ..Default::default()
        },
    };
    let world = WorldState {
        override_rejections: Default::default(),
        simulation: "k7m2p9qx".parse().unwrap(),
        revision: 3,
        simulated_time_ns: 1_000_000_000,
        machines: vec![machine("n1", false), machine("oracle", true)],
        links: vec![link("n1", "oracle", None), link("oracle", "n1", Some("p1"))],
        faults: Vec::new(),
    };
    let body = serde_json::to_string(&world).unwrap();
    let server = stand_in_server(
        directory.path(),
        "GET /v1/simulations/k7m2p9qx/world ",
        body,
    );
    let output = seedbox(&["show", "--view", "world", "k7m2p9qx"], directory.path());
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        "\
MACHINE  CONDITION  INCARNATION  EXIT  ORACLE
n1       ready      0            -     -
oracle   ready      0            -     yes

FROM    TO      LATENCY  JITTER  LOSS    FRAMES  BYTES  DROPPED  FAULT
n1      oracle  2.5ms    500µs   100ppm  12      960    4        -
oracle  n1      2.5ms    500µs   100ppm  12      960    4        cut p1

simulated time: 1s
"
    );
    server.join().unwrap();
}

/// A stand-in server on the default socket of `home` that answers the one
/// request starting with `request` with the JSON `body`. Connections that send
/// anything else (the CLI's liveness probe) are dropped unanswered.
fn stand_in_server(
    home: &Path,
    request: &'static str,
    body: String,
) -> std::thread::JoinHandle<()> {
    use std::io::{Read, Write};
    use std::os::unix::fs::DirBuilderExt;
    let state = home.join(".local/state/seedbox");
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&state)
        .unwrap();
    let listener = std::os::unix::net::UnixListener::bind(state.join("server.sock")).unwrap();
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            let mut received = Vec::new();
            let mut buffer = [0; 1024];
            while !received.windows(4).any(|w| w == b"\r\n\r\n") {
                match stream.read(&mut buffer) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => received.extend_from_slice(&buffer[..n]),
                }
            }
            if !received.starts_with(request.as_bytes()) {
                continue;
            }
            write!(
                stream,
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
            return;
        }
    })
}

fn seed_range_document(stop_requested: bool) -> String {
    serde_json::to_string(&seedbox_api::SeedRangeStatus {
        source: "k7m2p9qx".parse().unwrap(),
        first_seed: 40,
        count: 3,
        members: Vec::new(),
        deleted_members: 0,
        stop_requested,
        error: None,
    })
    .unwrap()
}

#[test]
fn all_seeds_choices_are_validated_before_connecting() {
    let root = tempfile::tempdir().unwrap();
    for (args, phrase) in [
        (vec!["show", "--all-seeds"], "<ID>"),
        (
            vec!["show", "k7m2p9qx", "--all-seeds", "--view", "world"],
            "cannot be used with",
        ),
        (
            vec!["show", "k7m2p9qx", "--all-seeds", "--watch"],
            "cannot be used with",
        ),
        (
            vec!["show", "k7m2p9qx", "--all-seeds", "--file", "vmm.stderr"],
            "cannot be used with",
        ),
        (
            vec!["show", "invalid", "--all-seeds"],
            "simulation ID must contain",
        ),
        (vec!["stop", "--all-seeds"], "<ID>"),
        (
            vec!["stop", "invalid", "--all-seeds"],
            "simulation ID must contain",
        ),
    ] {
        let output = seedbox(&args, root.path());
        assert_eq!(output.status.code(), Some(2), "{args:?}");
        assert!(output.stdout.is_empty(), "{args:?}");
        assert!(
            stderr(&output).contains(phrase),
            "{args:?}: {}",
            stderr(&output)
        );
    }
    assert!(!root.path().join(".local/state/seedbox").exists());
}

#[test]
fn show_all_seeds_prints_the_seed_range_table_and_document() {
    let directory = tempfile::tempdir().unwrap();
    let server = stand_in_server(
        directory.path(),
        "GET /v1/simulations/k7m2p9qx/seeds ",
        seed_range_document(false),
    );
    let output = seedbox(&["show", "k7m2p9qx", "--all-seeds"], directory.path());
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let text = String::from_utf8(output.stdout).unwrap();
    let mut lines = text.lines();
    assert_eq!(
        lines.next().unwrap().split_whitespace().collect::<Vec<_>>(),
        [
            "SOURCE",
            "FIRST-SEED",
            "COUNT",
            "COMPLETED",
            "DELETED",
            "STATE"
        ]
    );
    assert_eq!(
        lines.next().unwrap().split_whitespace().collect::<Vec<_>>(),
        ["k7m2p9qx", "40", "3", "0", "0", "running"]
    );
    server.join().unwrap();

    let directory = tempfile::tempdir().unwrap();
    let server = stand_in_server(
        directory.path(),
        "GET /v1/simulations/k7m2p9qx/seeds ",
        seed_range_document(false),
    );
    let output = seedbox(
        &["show", "k7m2p9qx", "--all-seeds", "--json"],
        directory.path(),
    );
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let document: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(document["source"], "k7m2p9qx");
    assert_eq!(document["firstSeed"], 40);
    assert_eq!(document["count"], 3);
    server.join().unwrap();
}

#[test]
fn stop_all_seeds_requests_the_range_stop() {
    let directory = tempfile::tempdir().unwrap();
    let server = stand_in_server(
        directory.path(),
        "POST /v1/simulations/k7m2p9qx/seeds/stop ",
        seed_range_document(true),
    );
    let output = seedbox(&["stop", "k7m2p9qx", "--all-seeds"], directory.path());
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        "STOP_REQUESTED: k7m2p9qx\n"
    );
    server.join().unwrap();
}

#[test]
fn root_commands_are_the_supported_workflow() {
    let root = tempfile::tempdir().unwrap();
    let output = seedbox(&["__complete", "--", ""], root.path());
    assert!(output.status.success());
    let mut commands: Vec<_> = String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect();
    commands.sort();
    assert_eq!(
        commands,
        [
            "check",
            "checkpoint",
            "compare",
            "completions",
            "control",
            "delete",
            "events",
            "help",
            "init",
            "logs",
            "replay",
            "run",
            "server",
            "show",
            "stop",
            "tui",
            "wait"
        ]
    );
    let help = seedbox(&["--help"], root.path());
    assert!(help.status.success());
    let help = String::from_utf8(help.stdout).unwrap();
    let command_section = help
        .split("Commands:\n")
        .nth(1)
        .unwrap()
        .split("\n\n")
        .next()
        .unwrap();
    let mut visible: Vec<_> = command_section
        .lines()
        .filter_map(|line| line.split_whitespace().next())
        .collect();
    visible.sort();
    assert_eq!(visible, commands);
    let help = seedbox(&["help", "compare"], root.path());
    assert!(String::from_utf8_lossy(&help.stdout).contains("NOT_COMPARABLE"));
}

#[test]
fn checkpoint_output_is_checked_before_connecting_and_never_overwrites() {
    let root = tempfile::tempdir().unwrap();
    fs::write(root.path().join("saved.seedbox"), b"existing checkpoint").unwrap();
    let existing = seedbox(
        &["checkpoint", "k7m2p9qx", "-o", "saved.seedbox"],
        root.path(),
    );
    assert_eq!(existing.status.code(), Some(2));
    assert_eq!(
        stderr(&existing),
        "error: --output saved.seedbox: already exists; choose a new file under real directories\n"
    );
    assert_eq!(
        fs::read(root.path().join("saved.seedbox")).unwrap(),
        b"existing checkpoint"
    );
    let parent = seedbox(
        &["checkpoint", "k7m2p9qx", "-o", "missing/out.seedbox"],
        root.path(),
    );
    assert_eq!(parent.status.code(), Some(2));
    assert_eq!(stderr(&parent), "error: --output missing/out.seedbox: No such file or directory (os error 2); choose a new file under real directories\n");
    std::os::unix::fs::symlink(".", root.path().join("parent")).unwrap();
    let linked = seedbox(
        &["checkpoint", "k7m2p9qx", "-o", "parent/out.seedbox"],
        root.path(),
    );
    assert_eq!(linked.status.code(), Some(2));
    assert!(stderr(&linked).starts_with("error: --output parent/out.seedbox:"));
    assert!(!root.path().join("out.seedbox").exists());
    assert!(!root.path().join(".local/state/seedbox").exists());
}

#[test]
fn run_source_and_inspection_choices_are_validated_before_connecting() {
    let root = tempfile::tempdir().unwrap();
    for args in [
        vec!["show", "--view", "world"],
        vec!["show", "k7m2p9qx", "--view", "unknown"],
        vec!["show", "k7m2p9qx", "--file", "vmm.stderr"],
    ] {
        let output = seedbox(&args, root.path());
        assert_eq!(output.status.code(), Some(2), "{args:?}");
        assert!(output.stdout.is_empty(), "{args:?}");
        assert!(
            !stderr(&output).contains("no local server"),
            "{args:?}: {}",
            stderr(&output)
        );
    }
    assert!(!root.path().join(".local/state/seedbox").exists());
}

#[test]
fn server_location_is_global_and_full_state_is_a_server_start_flag() {
    let root = tempfile::tempdir().unwrap();
    for command in [
        vec!["run"],
        vec!["replay"],
        vec!["compare"],
        vec!["show"],
        vec!["logs"],
        vec!["events"],
        vec!["wait"],
        vec!["tui"],
        vec!["stop"],
        vec!["delete"],
        vec!["checkpoint"],
        vec!["control", "pause"],
        vec!["control", "resume"],
        vec!["control", "step"],
        vec!["control", "rate"],
        vec!["control", "inject"],
        vec!["control", "heal"],
        vec!["control", "receipt"],
        vec!["server", "start"],
    ] {
        let mut args = command.clone();
        args.push("--help");
        let output = seedbox(&args, root.path());
        assert!(output.status.success(), "{command:?}: {}", stderr(&output));
        let help = String::from_utf8(output.stdout).unwrap();
        assert!(
            help.contains("--state"),
            "{command:?} omits --state: {help}"
        );
        assert_eq!(
            help.contains("--full-state"),
            command == ["server", "start"],
            "--full-state belongs only to server start: {command:?}: {help}"
        );
    }
    let output = seedbox(&["show", "--full-state"], root.path());
    assert_eq!(output.status.code(), Some(2), "{}", stderr(&output));
    assert!(
        stderr(&output).contains("--full-state"),
        "{}",
        stderr(&output)
    );
}

#[test]
fn fixture_show_world_distinguishes_kernel_oom_from_user_sigkill() {
    let directory = tempfile::tempdir().unwrap();
    let body = serde_json::json!({
        "simulation":"k7m2p9qx", "revision":1,"simulatedTimeNs":1000000000,
        "machines":[
            {"name":"allocator","incarnation":0,"condition":"exited","exitCode":137,"oracle":false,"lastTransition":null,"applicationOomKilled":true},
            {"name":"sigkill","incarnation":0,"condition":"exited","exitCode":137,"oracle":true,"lastTransition":null,"applicationOomKilled":false}
        ], "links":[],"faults":[]
    });
    let server = stand_in_server(
        directory.path(),
        "GET /v1/simulations/k7m2p9qx/world ",
        body.to_string(),
    );
    let output = seedbox(&["show", "--view", "world", "k7m2p9qx"], directory.path());
    assert!(output.status.success(), "{}", stderr(&output));
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(text.contains("137 (out of memory)"), "{text}");
    let control = text
        .lines()
        .find(|line| line.starts_with("sigkill "))
        .unwrap();
    assert!(control.contains("137") && !control.contains("out of memory"));
    println!("BEGIN FIXTURE show-world-oom-vs-sigkill (HTTP FIXTURE, NOT LIVE)\n{text}END FIXTURE show-world-oom-vs-sigkill");
    server.join().unwrap();
}

#[test]
fn fixture_diagnostics_explains_kernel_victim_and_memory_setting() {
    let directory = tempfile::tempdir().unwrap();
    let body = serde_json::json!({"files":[],"omissions":{},"outOfMemoryKills":[{
        "machine":"allocator","memoryMiB":384,"report":{
            "incarnation":2,"simulatedTimeNs":1000000000,
            "kill":{"pid":31,"command":"python3.13","anonRssKib":300948,"application":true}
        }
    }]});
    let server = stand_in_server(
        directory.path(),
        "GET /v1/simulations/k7m2p9qx/diagnostics ",
        body.to_string(),
    );
    let output = seedbox(
        &["show", "--view", "diagnostics", "k7m2p9qx"],
        directory.path(),
    );
    assert!(output.status.success(), "{}", stderr(&output));
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(
        text.contains("pid 31, anon-rss 300948 KiB, boot 2"),
        "{text}"
    );
    assert!(text.contains("raise memoryMiB (now 384)"), "{text}");
    println!(
        "BEGIN FIXTURE diagnostics-oom (HTTP FIXTURE, NOT LIVE)\n{text}END FIXTURE diagnostics-oom"
    );
    server.join().unwrap();
}

#[test]
fn control_receipt_internals_stay_out_of_help_but_remain_usable() {
    let root = tempfile::tempdir().unwrap();
    for (args, hidden) in [
        (vec!["control", "--help"], "receipt"),
        (vec!["control", "pause", "--help"], "--request-id"),
        (vec!["show", "--help"], "--max-bytes"),
    ] {
        let output = seedbox(&args, root.path());
        assert!(output.status.success(), "{args:?}: {}", stderr(&output));
        let help = String::from_utf8(output.stdout).unwrap();
        assert!(!help.contains(hidden), "{args:?} shows {hidden}: {help}");
    }
    let output = seedbox(&["control", "receipt", "k7m2p9qx", "bad/id"], root.path());
    assert!(stderr(&output).contains("request ID must be"));
}

#[test]
fn fixture_show_explains_a_failed_run_by_its_property_findings() {
    use seedbox_api::{
        LostPropertyEvidence, Phase, PropertyAssessment, PropertyExample, PropertyKind,
        PropertyOrigin, PropertyViolation,
    };
    let origin = |machine: &str, session, seq, time_ns| PropertyOrigin {
        machine: machine.into(),
        incarnation: 0,
        session,
        seq,
        time_ns,
    };
    let mut resource = seedbox_api::Simulation::queued(
        seedbox_api::Metadata {
            name: "properties".into(),
            labels: Default::default(),
            annotations: Default::default(),
            id: "k7m2p9qx".parse().unwrap(),
            revision: 3,
            created_at_unix_ms: 0,
            deletion_requested_at_unix_ms: None,
            parent: None,
            checkpoint: None,
        },
        seedbox_server::test_support::request().spec,
    );
    resource.status.phase = Phase::Completed;
    resource.status.oracle_exit_code = Some(0);
    resource.status.properties = Some(PropertyAssessment {
        violations: vec![
            PropertyViolation {
                id: "acknowledged writes survive".into(),
                kind: PropertyKind::Always,
                example: PropertyExample {
                    origin: origin("client", 1, 7, 4_200_000_000),
                    details: Some(serde_json::json!({"key": 7})),
                    details_truncated: false,
                },
            },
            PropertyViolation {
                id: "seedbox.no_crashing_processes".into(),
                kind: PropertyKind::Never,
                example: PropertyExample {
                    origin: origin("n1", 0, 0, 1_500_000_000),
                    details: None,
                    details_truncated: true,
                },
            },
        ],
        unmet_requirements: vec!["failover exercised".into()],
        lost_count: 2,
        lost_evidence: vec![LostPropertyEvidence {
            reason: "property sequence 5 where 3 was next".into(),
            origin: Some(origin("n1", 2, 5, 9)),
        }],
    });
    resource.status.verdict = seedbox_server::verdict::of(&resource.status);
    let body = serde_json::to_string(&resource).unwrap();
    let directory = tempfile::tempdir().unwrap();
    let server = stand_in_server(directory.path(), "GET /v1/simulations/k7m2p9qx ", body);
    let output = seedbox(&["show", "k7m2p9qx"], directory.path());
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let text = String::from_utf8(output.stdout).unwrap();
    let (table, reasons) = text.split_at(text.find("violated: ").unwrap());
    assert!(table.starts_with("ID "), "{text}");
    assert!(table.lines().nth(1).unwrap().contains("failed"), "{text}");
    assert_eq!(
        reasons,
        "\
violated: acknowledged writes survive (always) on client at 4.2s: {\"key\":7}
violated: seedbox.no_crashing_processes (never) on n1 at 1.5s: details truncated
unmet requirement: failover exercised
lost evidence: 2
lost: property sequence 5 where 3 was next (n1 session 2 seq 5)
"
    );
    println!(
        "BEGIN FIXTURE show-failed-properties (HTTP FIXTURE, NOT LIVE; AGE column varies)\n{text}END FIXTURE show-failed-properties"
    );
    server.join().unwrap();
}

#[test]
fn a_definition_whose_checkpoint_state_was_reclaimed_fails_at_submission() {
    use seedbox_api::Simulation;
    // A short state path keeps the server socket within the platform limit.
    let root = tempfile::Builder::new().tempdir_in("/tmp").unwrap();
    let root = root.path();
    let state = root.join("state");
    let cli = isolated_cli(root, &state);
    let file = checkpoint_file(root);

    let started = cli(&["server", "start"]);
    assert!(started.status.success(), "{}", stderr(&started));
    let _server = ServerCleanup(state.join("server.sock"));
    // Two runs name the uploaded state; neither can execute here.
    let runs: Vec<Simulation> = (0..2)
        .map(|_| {
            let run = cli(&["run", file.to_str().unwrap(), "--json"]);
            serde_json::from_slice(&run.stdout).unwrap_or_else(|e| panic!("{e}: {}", stderr(&run)))
        })
        .collect();
    let shown = cli(&[
        "show",
        runs[1].metadata.id.as_str(),
        "--view",
        "definition",
        "--json",
    ]);
    assert!(shown.status.success(), "{}", stderr(&shown));
    let branch = root.join("branch.yaml");
    fs::write(&branch, &shown.stdout).unwrap();
    for run in &runs {
        let deleted = cli(&["delete", run.metadata.id.as_str()]);
        assert!(deleted.status.success(), "{}", stderr(&deleted));
    }

    let output = cli(&["run", branch.to_str().unwrap()]);
    assert_eq!(output.status.code(), Some(2), "{}", stderr(&output));
    assert!(output.stdout.is_empty());
    let text = stderr(&output);
    assert_eq!(
        text,
        format!(
            "error: server rejected request (InvalidRequest): checkpoint state for this definition was reclaimed when simulation {} was deleted; export a checkpoint file to keep it\n",
            runs[1].metadata.id
        )
    );
    println!("BEGIN TEST CAPTURE reclaimed-checkpoint\n$ seedbox run branch.yaml\n{text}END TEST CAPTURE reclaimed-checkpoint");
    // Nothing was admitted.
    let listed = cli(&["show", "--json"]);
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&listed.stdout).unwrap(),
        serde_json::json!([])
    );
}

/// Starting a server removes the unfinished cache writes a dead server left,
/// and nothing else in its state directory.
#[test]
fn server_start_removes_a_dead_servers_unfinished_cache_writes() {
    // A short state path keeps the server socket within the platform limit.
    let root = tempfile::Builder::new().tempdir_in("/tmp").unwrap();
    let root = root.path();
    let state = root.join("state");
    let cache = state.join("cache");
    use seedbox_application::store::ContentDigest;
    use std::os::unix::fs::DirBuilderExt;
    let object = ContentDigest::of(b"an object");
    for directory in ["sha256", "records"] {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(cache.join(directory))
            .unwrap();
    }
    fs::write(cache.join("sha256").join(object.hex()), b"an object").unwrap();
    let dead = [
        cache.join("sha256/.tmpA1b2C3"),
        cache.join("records/.tmpD4e5F6"),
    ];
    for path in &dead {
        fs::write(path, b"half written").unwrap();
    }
    let kept = [
        cache.join("sha256").join(object.hex()),
        cache.join("sha256/notes"),
        state.join("findings.seedbox"),
    ];
    for path in &kept[1..] {
        fs::write(path, b"not the cache's").unwrap();
    }
    let started = isolated_cli(root, &state)(&["server", "start"]);
    assert!(started.status.success(), "{}", stderr(&started));
    let _server = ServerCleanup(state.join("server.sock"));
    for path in &dead {
        assert!(!path.exists(), "{}", path.display());
    }
    for path in &kept {
        assert!(path.exists(), "{}", path.display());
    }
}

/// A cache cleanup that fails does not stop the server, and a background
/// `server start` prints the server's diagnostic, which its discarded stderr
/// would otherwise lose.
#[test]
fn server_start_reports_a_failed_cache_cleanup() {
    // A short state path keeps the server socket within the platform limit.
    let root = tempfile::Builder::new().tempdir_in("/tmp").unwrap();
    let root = root.path();
    let state = root.join("state");
    let cache = state.join("cache");
    use std::os::unix::fs::DirBuilderExt;
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(cache.join("sha256"))
        .unwrap();
    let dead = cache.join("sha256/.tmpA1b2C3");
    fs::write(&dead, b"half written").unwrap();
    // Not a directory, so listing it fails.
    let records = cache.join("records");
    fs::write(&records, b"not a directory").unwrap();
    let cli = isolated_cli(root, &state);
    let started = cli(&["server", "start"]);
    let _server = ServerCleanup(state.join("server.sock"));
    assert!(started.status.success(), "{}", stderr(&started));
    let text = stderr(&started);
    assert_eq!(
        text,
        format!(
            "cache cleanup {}: {}: Not a directory (os error 20); unfinished writes kept\n",
            cache.display(),
            records.display()
        )
    );
    println!("BEGIN TEST CAPTURE failed-cache-cleanup\n$ seedbox server start\n{}{text}END TEST CAPTURE failed-cache-cleanup", String::from_utf8_lossy(&started.stdout));
    // The other directory was still cleaned.
    assert!(!dead.exists());
    let status = cli(&["server", "status"]);
    assert!(status.status.success(), "{}", stderr(&status));
    assert!(
        String::from_utf8_lossy(&status.stdout).contains("RUNNING"),
        "{}",
        String::from_utf8_lossy(&status.stdout)
    );
}

/// Runs the CLI in `root` alone, with its server state in `state`.
fn isolated_cli<'a>(root: &'a Path, state: &'a Path) -> impl Fn(&[&str]) -> Output + 'a {
    move |args| {
        Command::new(env!("CARGO_BIN_EXE_seedbox"))
            .args(args)
            .current_dir(root)
            .env_clear()
            .env("HOME", root)
            .env("TMPDIR", root)
            .env("SEEDBOX_STATE", state)
            .env("SEEDBOX_ASSET_DIR", root.join("assets"))
            .env("PATH", "")
            .guarded_output()
            .unwrap()
    }
}

/// A checkpoint file of a resolved definition, written without hardware.
fn checkpoint_file(root: &Path) -> std::path::PathBuf {
    use seedbox_api::InputSource;
    let source = seedbox_application::store::ContentStore::new(root.join("source-cache"));
    source.put(b"catalogue-only-binary").unwrap();
    let InputSource::Resolved { definition } =
        seedbox_server::test_support::resolved_request("file")
            .spec
            .inputs
    else {
        unreachable!()
    };
    let mut definition = *definition;
    let ram = source.put(b"captured checkpoint RAM").unwrap();
    definition.start = seedbox_spec::definition::Start::Checkpoint {
        manifest: serde_json::json!({"state":{"world":{"input_program":{"inputs":[],"next":0,"admissions":[],"rejections":[]}}}, "ram":{"path":"asset:ram", "sha256":ram.hex()}}),
        assets: std::collections::BTreeMap::from([(
            "ram".into(),
            seedbox_spec::definition::Asset(format!("sha256:{}", ram.hex())),
        )]),
    };
    let file = root.join("capture.seedbox");
    seedbox_artifacts::archive::export_checkpoint(
        &definition,
        &source,
        &mut fs::File::create(&file).unwrap(),
        &Default::default(),
    )
    .unwrap();
    file
}

/// Checkpoint state a run imported is owned by the server's session: a
/// killed server leaves it there, and the next start removes it with the
/// session, so nothing it owned reaches the cache.
#[test]
fn a_killed_servers_imported_state_goes_with_its_session() {
    use seedbox_api::Simulation;
    use seedbox_application::store::ContentDigest;
    use std::os::fd::AsRawFd;
    // A short state path keeps the server socket within the platform limit.
    let root = tempfile::Builder::new().tempdir_in("/tmp").unwrap();
    let root = root.path();
    let state = root.join("state");
    let cli = isolated_cli(root, &state);
    let owned = |ram: &ContentDigest| -> Vec<std::path::PathBuf> {
        fs::read_dir(state.join("sessions"))
            .unwrap()
            .map(|entry| entry.unwrap().path().join("owned/sha256").join(ram.hex()))
            .filter(|path| path.exists())
            .collect()
    };
    let file = checkpoint_file(root);
    let ram = ContentDigest::of(b"captured checkpoint RAM");
    let cached = state.join("cache/sha256").join(ram.hex());
    let started = cli(&["server", "start"]);
    assert!(started.status.success(), "{}", stderr(&started));
    let socket = state.join("server.sock");
    let _server = ServerCleanup(socket.clone());
    let run = cli(&["run", file.to_str().unwrap(), "--json"]);
    let _: Simulation =
        serde_json::from_slice(&run.stdout).unwrap_or_else(|e| panic!("{e}: {}", stderr(&run)));
    assert_eq!(owned(&ram).len(), 1);
    assert!(!cached.exists());

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let client = seedbox_client::Client::connect_to(&socket).unwrap();
    let pid = runtime.block_on(client.info()).unwrap().process_id as i32;
    // SAFETY: this server answered on the socket inside this test's private HOME.
    assert_eq!(unsafe { libc::kill(pid, libc::SIGKILL) }, 0);
    // The next start removes the session only once its lease is free too.
    let mut leases = vec![fs::File::open(state.join("server.lock")).unwrap()];
    for session in owned(&ram) {
        let session = session.ancestors().nth(3).unwrap();
        leases.push(fs::File::open(session.join("session.lease")).unwrap());
    }
    seedbox_test_time::HangGuard::new(
        "a killed server releases its state lock and session lease",
        std::time::Duration::from_secs(30),
    )
    .wait_for(|| {
        leases
            .iter()
            // SAFETY: the descriptor is open for the call.
            .all(|lease| unsafe { libc::flock(lease.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0)
            .then_some(())
    })
    .unwrap();
    drop(leases);
    assert_eq!(owned(&ram).len(), 1, "killed, the server removed nothing");

    let started = cli(&["server", "start"]);
    assert!(started.status.success(), "{}", stderr(&started));
    assert!(owned(&ram).is_empty());
    assert!(!cached.exists());
}

/// A promotion that fails at a graceful stop keeps the session, so a
/// background server's `server stop` reports its cleanup as incomplete
/// rather than a clean stop; the next start removes the session, as after a
/// crash.
#[test]
fn a_failed_promotion_at_stop_is_reported_by_server_stop() {
    use seedbox_api::Simulation;
    // A short state path keeps the server socket within the platform limit.
    let root = tempfile::Builder::new().tempdir_in("/tmp").unwrap();
    let root = root.path();
    let state = root.join("state");
    let cli = isolated_cli(root, &state);
    let sessions = || -> Vec<std::path::PathBuf> {
        fs::read_dir(state.join("sessions"))
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect()
    };
    let file = checkpoint_file(root);
    let started = cli(&["server", "start"]);
    assert!(started.status.success(), "{}", stderr(&started));
    let _server = ServerCleanup(state.join("server.sock"));
    // The simulation still names its imported state at the stop.
    let run = cli(&["run", file.to_str().unwrap(), "--json"]);
    let _: Simulation =
        serde_json::from_slice(&run.stdout).unwrap_or_else(|e| panic!("{e}: {}", stderr(&run)));
    let [session] = sessions().try_into().unwrap();
    // A directory in the cache where an owned object would go fails its
    // promotion, whoever runs this.
    let owned = session.join("owned/sha256");
    let blocked = state.join("cache/sha256").join(
        owned
            .read_dir()
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .find(|name| name.len() == 64)
            .expect("an owned object"),
    );
    fs::create_dir_all(&blocked).unwrap();
    let stopped = cli(&["server", "stop"]);
    fs::remove_dir(&blocked).unwrap();
    assert_eq!(stopped.status.code(), Some(2), "{}", stderr(&stopped));
    assert_eq!(
        stderr(&stopped),
        format!(
            "error: server stopped but session cleanup is incomplete: {}; the next startup removes it, with any checkpoint state and imported binaries it still holds, if it can confirm no process uses it\n",
            session.display()
        )
    );
    println!(
        "BEGIN TEST CAPTURE failed-promotion-stop\n$ seedbox server stop\n{}[exit 2]\nEND TEST CAPTURE failed-promotion-stop",
        stderr(&stopped)
    );
    assert!(owned.read_dir().unwrap().next().is_some());

    let started = cli(&["server", "start"]);
    assert!(started.status.success(), "{}", stderr(&started));
    assert!(!sessions().contains(&session));
}

#[test]
fn server_start_keeps_only_engine_copies_of_cached_objects() {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt};
    // A short state path keeps the server socket within the platform limit.
    let root = tempfile::Builder::new().tempdir_in("/tmp").unwrap();
    let root = root.path();
    let state = root.join("state");
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(state.join("cache"))
        .unwrap();
    // An earlier server's copies: of an object the cache holds, of one it
    // reclaimed, and an unfinished copy.
    let cache = seedbox_application::store::ContentStore::new(state.join("cache"));
    let held = cache.put(b"held engine").unwrap();
    let executables = state.join("cache/executables");
    let kept = cache.materialize_executable(&held, &executables).unwrap();
    let inode = fs::metadata(&kept).unwrap().ino();
    let reclaimed = executables.join(seedbox_application::store::ContentDigest::of(b"gone").hex());
    let unfinished = executables.join(".tmpAbCdEf");
    fs::write(&reclaimed, b"gone").unwrap();
    fs::write(&unfinished, b"held").unwrap();

    let started = Command::new(env!("CARGO_BIN_EXE_seedbox"))
        .args(["server", "start"])
        .current_dir(root)
        .env_clear()
        .env("HOME", root)
        .env("TMPDIR", root)
        .env("SEEDBOX_STATE", &state)
        .env("SEEDBOX_ASSET_DIR", root.join("assets"))
        .env("PATH", "")
        .guarded_output()
        .unwrap();
    assert!(started.status.success(), "{}", stderr(&started));
    let _server = ServerCleanup(state.join("server.sock"));
    assert_eq!(fs::metadata(&kept).unwrap().ino(), inode);
    assert!(!reclaimed.exists() && !unfinished.exists());
}
