//! Shell entry's flake reference: the direnv file and tools/dev-flake.sh against
//! real Git checkouts whose paths need URL encoding.
#![cfg(unix)]
mod support;

use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
};
use support::{root, run, success};

fn command(program: &str, directory: &Path) -> Command {
    let mut command = Command::new(program);
    command
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .current_dir(directory);
    command
}

fn git(directory: &Path, args: &[&str]) {
    success(command("git", directory).args(args), 30);
}

/// A repository with one commit, holding the shipped shell-entry files.
fn checkout(path: PathBuf) -> PathBuf {
    fs::create_dir_all(path.join("tools")).unwrap();
    for name in [".envrc", "tools/dev-flake.sh"] {
        fs::copy(root().join(name), path.join(name)).unwrap();
    }
    git(&path, &["init", "--quiet"]);
    git(&path, &["add", "."]);
    // Local fixture repositories only; no remote or developer identity.
    git(
        &path,
        &[
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.invalid",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "--quiet",
            "-m",
            "fixture",
        ],
    );
    path
}

/// What the direnv file passes to `use`.
fn entered(directory: &Path) -> String {
    let output = run(
        command("bash", directory).args([
            "-c",
            "watch_file() { :; }\nuse() { printf '%s\\n' \"$@\"; }\nsource .envrc",
        ]),
        30,
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

#[test]
fn shell_entry_encodes_the_path_of_a_checkout_and_of_a_linked_worktree() {
    let directory = tempfile::tempdir().unwrap();
    let main = checkout(directory.path().join("checkout #?% space"));
    let linked = directory.path().join("linked #?% worktree");
    git(
        &main,
        &[
            "worktree",
            "add",
            "--quiet",
            "--detach",
            linked.to_str().unwrap(),
        ],
    );
    for (path, encoded) in [
        (&main, "checkout%20%23%3F%25%20space"),
        (&linked, "linked%20%23%3F%25%20worktree"),
    ] {
        let args = entered(path);
        assert!(args.starts_with("flake\ngit+file:///"), "{args}");
        assert!(args.ends_with(&format!("/{encoded}\n")), "{args}");
    }
}
