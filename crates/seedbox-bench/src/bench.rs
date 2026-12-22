//! The stage-1 bench list (DESIGN §5 rows 1, 2, 7, 9, 12). Fixtures are the
//! measurement-only programs in `bench/fixtures/`, built by `bench/fixtures.nix`;
//! J benches are the pinned projects in `bench/projects/`.
use crate::variant::Tier;

pub struct Bench {
    pub name: &'static str,
    pub tiers: &'static [Tier],
    /// P: the fixture executable (in the fixtures directory, placed at /bench
    /// in the guest). J: the project directory.
    pub program: &'static str,
    pub args: &'static [&'static str],
    pub env: &'static [(&'static str, &'static str)],
    /// Operations in the work window (start-up benches), so a report can
    /// give time per operation; 0 when the bench has no unit.
    pub ops: u64,
}

use Tier::{J, P};

macro_rules! bench {
    ($name:literal, $tiers:expr, $program:literal, [$($arg:literal),*] $(, $k:literal = $v:literal)*) => {
        Bench { name: $name, tiers: $tiers, program: $program, args: &[$($arg),*], env: &[$(($k, $v)),*], ops: 0 }
    };
}
/// A start-up bench: `gpb MODE N` runs 10 N operations.
macro_rules! startup {
    ($name:literal, $mode:literal, $n:literal $(, $k:literal = $v:literal)*) => {
        Bench {
            name: $name,
            tiers: &[P],
            program: "gpb",
            args: &[$mode, stringify!($n)],
            env: &[$(($k, $v)),*],
            ops: $n * 10,
        }
    };
}

const BENCHES: &[Bench] = &[
    // Small fixed-work windows for local iteration. Keep the argument
    // vectors identical when these are selected for a paired comparison.
    bench!("int-10", &[P], "gpb", ["int", "10"]),
    bench!("indirect-4", &[P], "gpb", ["indirect", "4"]),
    bench!("fib-50", &[P], "gpb", ["fib", "50"]),
    bench!("ret-a-1", &[P], "ret", ["A", "1000000"]),
    bench!("ret-c-1", &[P], "ret", ["C", "1000000"]),
    bench!("ret-g-2", &[P], "ret", ["G", "2000000"]),
    bench!("getppid-1", &[P], "gpb", ["getppid", "1"]),
    bench!("clock-1", &[P], "gpb", ["clock", "1"]),
    bench!("go-work-1", &[P], "go-work", ["1"]),
    // Returns (row 1): recursive fib, fib(25) x 2000, and the shadow-stack chains.
    bench!("fib", &[P], "gpb", ["fib", "2000"]),
    bench!("ret-a", &[P], "ret", ["A", "20000000"]),
    bench!("ret-c", &[P], "ret", ["C", "20000000"]),
    bench!("ret-e", &[P], "ret", ["E", "80000000"]),
    bench!("ret-g", &[P], "ret", ["G", "80000000"]),
    bench!("ret-walk", &[P], "ret", ["walk", "300000"]),
    // Indirect calls through one dispatch site (row 2).
    bench!("indirect", &[P], "gpb", ["indirect", "400"]),
    // Start-up (row 9): spawns of a static C no-op, a static Go hello, a
    // glibc-linked no-op (the translated loader) and `sh -c true` (dash, the
    // usual entrypoint shape); fork + exit + wait from a small parent and from
    // one with 256 MiB touched (page-table copy). `native` gives each one's
    // time without the translator.
    startup!("exec", "exec", 30, "GPB_TRUE" = "/bench/nop"),
    startup!(
        "exec-go",
        "exec",
        30,
        "GPB_TRUE" = "/bench/go-work",
        "GPB_ARG" = "0"
    ),
    startup!("exec-dyn", "exec", 30, "GPB_TRUE" = "/bench/nop-dyn"),
    startup!(
        "exec-sh",
        "exec",
        10,
        "GPB_TRUE" = "/bench/sh",
        "GPB_ARG" = "-c",
        "GPB_ARG2" = "true"
    ),
    startup!("fork", "fork", 100),
    startup!("fork-rss", "fork", 10, "GPB_RSS_MB" = "256"),
    // Flush (row 7): one IC IVAU flush, empty or live, with peers parked in futex waits.
    bench!(
        "flush-empty-0",
        &[P],
        "flushbench",
        ["0", "20000", "empty", "futex"]
    ),
    bench!(
        "flush-empty-1",
        &[P],
        "flushbench",
        ["1", "20000", "empty", "futex"]
    ),
    bench!(
        "flush-empty-12",
        &[P],
        "flushbench",
        ["12", "20000", "empty", "futex"]
    ),
    bench!(
        "flush-live-0",
        &[P],
        "flushbench",
        ["0", "2000", "live", "futex"]
    ),
    bench!(
        "flush-live-1",
        &[P],
        "flushbench",
        ["1", "2000", "live", "futex"]
    ),
    bench!(
        "flush-live-12",
        &[P],
        "flushbench",
        ["12", "2000", "live", "futex"]
    ),
    // Runtime micro (row 12): Go JSON + regex + file I/O, 60 iterations.
    bench!("go-work", &[P], "go-work", ["60"]),
    bench!("go-work-0", &[P], "go-work", ["0"]),
    // Stage-0 probes: guest work and guest kernel entries at two sizes each.
    bench!("int-1", &[P], "gpb", ["int", "1"]),
    bench!("int-100", &[P], "gpb", ["int", "100"]),
    bench!("int-200", &[P], "gpb", ["int", "200"]),
    bench!("getppid-10", &[P], "gpb", ["getppid", "10"]),
    bench!("getppid-20", &[P], "gpb", ["getppid", "20"]),
    bench!("clock-10", &[P], "gpb", ["clock", "10"]),
    bench!("clock-20", &[P], "gpb", ["clock", "20"]),
    // Projects (rows 9 and 12 at J): whole-run W, and W0 as its own bench.
    bench!("go-start-300", &[J], "go-start-300", []),
    bench!("go-start-0", &[J], "go-start-0", []),
    bench!("jvm-work-200", &[J], "jvm-work-200", []),
    bench!("jvm-work-0", &[J], "jvm-work-0", []),
];

/// Programs written in AArch64 instructions.
const AARCH64_PROGRAMS: [&str; 2] = ["ret", "flushbench"];

/// The benches this host's guests can run.
pub fn available() -> impl Iterator<Item = &'static Bench> {
    BENCHES
        .iter()
        .filter(|b| cfg!(target_arch = "aarch64") || !AARCH64_PROGRAMS.contains(&b.program))
}

pub fn find(name: &str) -> Result<&'static Bench, String> {
    available()
        .find(|b| b.name == name)
        .ok_or_else(|| format!("unknown bench {name}; `seedbox-bench list` shows them"))
}

pub fn pv_cases(names: &[String]) -> Result<Vec<&'static Bench>, String> {
    names
        .iter()
        .map(|name| {
            let bench = find(name)?;
            if !bench.tiers.contains(&P) {
                return Err(format!("{name} has no PV fixture"));
            }
            Ok(bench)
        })
        .collect()
}

/// The work line every fixture prints: `... wall_ns=<window> check=<value>`.
/// Returns the fixture's own window (its clock: simulated time) and the check.
pub fn parse_work_line(stdout: &str) -> Option<(u64, String)> {
    let line = stdout.lines().rev().find(|l| l.contains(" wall_ns="))?;
    let field = |key: &str| {
        line.split_whitespace()
            .find_map(|w| w.strip_prefix(key))
            .map(str::to_owned)
    };
    Some((field("wall_ns=")?.parse().ok()?, field("check=")?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn micro_selects_only_requested_pv_cases_before_launch() {
        let cases = pv_cases(&["fib-50".into(), "indirect-4".into()]).unwrap();
        assert_eq!(cases.len(), 2);
        assert_eq!(cases[0].args, ["fib", "50"]);
        assert_eq!(cases[1].args, ["indirect", "4"]);
        assert!(pv_cases(&["int-10".into(), "missing".into()]).is_err());
        assert!(pv_cases(&["jvm-work-0".into()]).is_err());
    }

    #[test]
    fn names_are_unique_and_every_bench_has_a_tier() {
        let mut names: Vec<&str> = BENCHES.iter().map(|b| b.name).collect();
        names.sort();
        names.dedup();
        assert_eq!(names.len(), BENCHES.len());
        assert!(BENCHES.iter().all(|b| !b.tiers.is_empty()));
        assert!(find("fib").is_ok() && find("nope").is_err());
        for name in ["ret-a-1", "flush-empty-1"] {
            assert_eq!(find(name).is_ok(), cfg!(target_arch = "aarch64"), "{name}");
        }
    }

    #[test]
    fn startup_benches_count_ten_operations_per_unit() {
        let exec = find("exec-sh").unwrap();
        assert_eq!((exec.args, exec.ops), (&["exec", "10"][..], 100));
        assert_eq!(find("fork").unwrap().ops, 1000);
        assert_eq!(find("fib").unwrap().ops, 0);
    }

    #[test]
    fn the_work_line_gives_window_and_check() {
        let out = "noise\ngpb fib 2000 wall_ns=428000000 check=150050\n";
        assert_eq!(parse_work_line(out), Some((428000000, "150050".into())));
        assert_eq!(parse_work_line("check=1 only\n"), None);
    }
}
