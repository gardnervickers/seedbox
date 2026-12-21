//! Size the opt-in ARM64 test run. The harness shares one guest build
//! across all the suites and keeps timed measurements separate.
use super::{capture, command, run, Result};
use std::{env, ffi::OsString, path::Path, thread};

// Each test owns a server, can boot several VMs and exports its own images.
// Budget two CPUs and 8 GiB per test. Leave two CPUs for image preparation.
fn slots(cpus: usize, gib: usize) -> usize {
    (cpus.saturating_sub(2) / 2).min(gib / 8).clamp(1, 6)
}

pub(super) fn check(root: &Path, args: &[OsString]) -> Result<()> {
    let mut harness = command("bash", root);
    harness.arg("harness/check-arm64-boundary.sh");
    if args.is_empty() {
        harness.arg("all");
    } else if args.first().is_some_and(|a| a == "verify") && args.len() >= 2 {
        let reference = Path::new(&args[1]);
        let resolved = if reference.is_absolute() {
            args[1].clone()
        } else {
            env::current_dir()?.join(reference).into_os_string()
        };
        harness.arg(&args[0]);
        harness.arg(resolved);
        harness.args(&args[2..]);
    } else {
        harness.args(args);
    }
    if cfg!(all(target_os = "macos", target_arch = "aarch64"))
        && args.first().is_none_or(|a| a == "all" || a == "verify")
        && env::var_os("SEEDBOX_ARM64_JOBS").is_none()
    {
        let cpus = thread::available_parallelism()?.get();
        let bytes: usize =
            capture(command("/usr/sbin/sysctl", root).args(["-n", "hw.memsize"]))?.parse()?;
        harness.env("SEEDBOX_ARM64_JOBS", slots(cpus, bytes >> 30).to_string());
    }
    run(&mut harness)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn respect_cpu_and_memory_limits_and_always_run_at_least_one_test() {
        for (cpus, gib, expected) in [
            (1, 4, 1),
            (4, 8, 1),
            (6, 64, 2),
            (8, 32, 3),
            (14, 16, 2),
            (14, 32, 4),
            (14, 48, 6),
            (64, 256, 6),
        ] {
            assert_eq!(slots(cpus, gib), expected);
        }
    }
}
