//! Argument errors must fail before the first guest build, even off ARM64.
mod support;

use std::process::Command;

#[test]
fn invalid_arm64_runs_stop_before_asset_preparation() {
    let target = tempfile::tempdir().unwrap();
    let assets = target.path().join("arm64-bench/assets");
    std::fs::create_dir_all(&assets).unwrap();
    for name in ["kernel", "init", "command-line", "progress.tar"] {
        std::fs::write(assets.join(name), []).unwrap();
    }
    for (jobs, args, error) in [
        ("0", &["all"][..], "SEEDBOX_ARM64_JOBS"),
        ("7", &["all"], "SEEDBOX_ARM64_JOBS"),
        ("2", &["all", "extra"], "all takes no test filters"),
        ("1", &["native", "extra"], "native takes no test filters"),
        ("1", &["bench"], "bench requires at least one case name"),
        ("1", &["verify"], "requires a reference"),
        (
            "1",
            &["verify", assets.to_str().unwrap()],
            "must be separate",
        ),
    ] {
        let result = support::run(
            Command::new(env!("CARGO_BIN_EXE_xtask"))
                .arg("arm64")
                .args(args)
                .env("CARGO_TARGET_DIR", target.path())
                .env("SEEDBOX_ARM64_JOBS", jobs)
                .env("SEEDBOX_ASSET_BUILDER", "false"),
            30,
        );
        let message = String::from_utf8_lossy(&result.stderr);
        assert!(!result.status.success());
        assert!(message.contains(error), "{message}");
        assert!(!message.contains("Preparing the ARM64"), "{message}");
    }
}
