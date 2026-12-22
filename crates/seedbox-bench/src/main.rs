//! seedbox-bench: an internal runner that puts a PV A/B with a stated
//! interval, on checked inputs, in front of the full-workload screen
//! (DESIGN stage 1). Timing is reported, never asserted: this is a normal
//! binary, and its tests check statistics and identity only.
mod bench;
mod measure;
mod plan;
mod project;
#[cfg(seedbox_bench_pv)]
mod pv;
mod report;
mod rusage;
mod stats;
mod variant;

use clap::{Parser, Subcommand, ValueEnum};
use std::{
    path::{Path, PathBuf},
    process::ExitCode,
};
use variant::{Tier, Variant};

#[derive(Parser)]
#[command(
    name = "seedbox-bench",
    about = "Internal performance A/B runner (not a user interface)"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Clone, Copy, ValueEnum)]
enum TierArg {
    P,
    J,
}
impl From<TierArg> for Tier {
    fn from(t: TierArg) -> Tier {
        match t {
            TierArg::P => Tier::P,
            TierArg::J => Tier::J,
        }
    }
}

#[derive(clap::Args)]
struct Inputs {
    /// Directory of built fixtures (bench/fixtures.nix output), for P.
    #[arg(long, default_value = "bench-fixtures")]
    fixtures: PathBuf,
    /// Directory of pinned projects (bench/projects), for J.
    #[arg(long, default_value = "bench/projects")]
    projects: PathBuf,
    /// HVF lock directory, held per block of four launches at P and J.
    #[arg(long, default_value_t = default_lock())]
    lock: String,
}
fn default_lock() -> String {
    std::env::var("HOME")
        .map(|h| format!("{h}/seedbox-campaigns/locks/macsuite"))
        .unwrap_or_default()
}

#[derive(Subcommand)]
enum Command {
    /// List the benches and their tiers.
    List,
    /// Run just the selected PV fixtures. Raw measurements for local iteration.
    Micro {
        #[arg(long)]
        a: PathBuf,
        #[arg(long, default_value_t = std::num::NonZeroU32::MIN)]
        repeat: std::num::NonZeroU32,
        #[arg(required = true, value_delimiter = ',')]
        bench: Vec<String>,
        #[command(flatten)]
        inputs: Inputs,
    },
    /// Print a variant's input digests for a tier.
    Id {
        #[arg(long)]
        a: PathBuf,
        #[arg(long, value_enum)]
        tier: TierArg,
    },
    /// A fixed-N A/B session: ABBA blocks, interleaved A/A, four verdicts.
    Ab {
        #[arg(long)]
        a: PathBuf,
        #[arg(long)]
        b: PathBuf,
        #[arg(long, value_enum)]
        tier: TierArg,
        /// Comma-separated bench names.
        #[arg(long, value_delimiter = ',', required = true)]
        bench: Vec<String>,
        /// Inputs allowed to differ (`progress.tar`, `kernel`, `seedbox`, ...).
        #[arg(long, value_delimiter = ',')]
        subject: Vec<String>,
        /// Equivalence margin m, percent.
        #[arg(long, default_value_t = 2.0)]
        margin: f64,
        /// A/B blocks B.
        #[arg(long, default_value_t = 8)]
        blocks: usize,
        /// Interleaved A/A blocks (0 only on a quiet host).
        #[arg(long, default_value_t = 4)]
        aa_blocks: usize,
        /// Planning SD of the block datum, percent (rule 5).
        #[arg(long)]
        plan_sd: Option<f64>,
        #[arg(long)]
        seed: Option<u64>,
        /// Session output directory (report.json, report.md).
        #[arg(long)]
        out: PathBuf,
        #[command(flatten)]
        inputs: Inputs,
    },
    /// Each bench with and without the translator, alternating launches:
    /// medians per operation and the ratio to native, at P.
    Native {
        #[arg(long)]
        a: PathBuf,
        #[arg(long, value_delimiter = ',', required = true)]
        bench: Vec<String>,
        /// Launch pairs per bench, after one discarded warm-up pair.
        #[arg(long, default_value_t = 5)]
        pairs: usize,
        /// Output directory: `launches.jsonl` (appended, one line per launch).
        #[arg(long)]
        out: PathBuf,
        #[command(flatten)]
        inputs: Inputs,
    },
    /// Correctness guards. g1: an exclusive update succeeds at budget 1 with threads.
    Guard {
        name: String,
        #[arg(long)]
        a: PathBuf,
        #[command(flatten)]
        inputs: Inputs,
    },
}

/// One adapter per variant, for the session's tier.
enum Adapter {
    #[cfg(seedbox_bench_pv)]
    P(Box<pv::Pv>),
    J(project::Project),
}
impl Adapter {
    fn new(
        tier: Tier,
        v: &Variant,
        inputs: &Inputs,
        scratch: &std::path::Path,
    ) -> Result<Self, String> {
        Ok(match tier {
            #[cfg(seedbox_bench_pv)]
            Tier::P => Adapter::P(Box::new(pv::Pv::new(v, &abs(&inputs.fixtures)?)?)),
            #[cfg(not(seedbox_bench_pv))]
            Tier::P => return Err("the P tier needs a native PV host".into()),
            Tier::J => Adapter::J(project::Project::new(
                v,
                &abs(&inputs.projects)?,
                &scratch.join(format!("state-{}", sanitize(&v.name))),
            )?),
        })
    }
    /// The P tier with the application run without the translator.
    fn native(v: &Variant, inputs: &Inputs) -> Result<Self, String> {
        #[cfg(seedbox_bench_pv)]
        {
            Ok(Adapter::P(Box::new(pv::Pv::native(
                v,
                &abs(&inputs.fixtures)?,
            )?)))
        }
        #[cfg(not(seedbox_bench_pv))]
        {
            let _ = (v, inputs);
            Err("the P tier needs a native PV host".into())
        }
    }
    fn launch(&mut self, b: &bench::Bench) -> Result<measure::Measure, String> {
        match self {
            #[cfg(seedbox_bench_pv)]
            Adapter::P(p) => p.launch(b),
            Adapter::J(j) => j.launch(b),
        }
    }
}

fn abs(path: &std::path::Path) -> Result<PathBuf, String> {
    std::fs::canonicalize(path).map_err(|e| format!("{}: {e}", path.display()))
}
fn sanitize(name: &str) -> String {
    name.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// The shared HVF lock (`mkdir` / `rmdir`), held only while launches run.
/// Other agents poll it, so a release yields for a few seconds before this
/// process may take it again; otherwise back-to-back blocks starve them.
struct Lock(Option<PathBuf>);

/// The directory to create before the lock itself. A single-component path
/// has an empty parent, which `create_dir_all` would reject.
fn lock_parent(path: &Path) -> Option<&Path> {
    path.parent().filter(|p| !p.as_os_str().is_empty())
}

impl Lock {
    fn take(path: &str) -> Result<Lock, String> {
        if path.is_empty() {
            return Ok(Lock(None));
        }
        let path = PathBuf::from(path);
        if let Some(parent) = lock_parent(&path) {
            std::fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
        }
        let mut waited = false;
        while let Err(e) = std::fs::create_dir(&path) {
            if e.kind() != std::io::ErrorKind::AlreadyExists
                || path.symlink_metadata().is_ok_and(|m| !m.is_dir())
            {
                return Err(format!("{}: {e}", path.display()));
            }
            if !waited {
                eprintln!("waiting for {}", path.display());
                waited = true;
            }
            // Polling a directory another agent owns: there is no event to wait on.
            std::thread::sleep(std::time::Duration::from_secs(1));
        }
        Ok(Lock(Some(path)))
    }
    fn release(&mut self) {
        if let Some(path) = self.0.take() {
            let _ = std::fs::remove_dir(path);
        }
    }
}
impl Drop for Lock {
    fn drop(&mut self) {
        if self.0.is_some() {
            self.release();
            std::thread::sleep(std::time::Duration::from_secs(3));
        }
    }
}

fn main() -> ExitCode {
    match run(Cli::parse()) {
        Ok(code) => code,
        Err(error) => {
            eprintln!("seedbox-bench: {error}");
            ExitCode::from(2)
        }
    }
}

fn run(cli: Cli) -> Result<ExitCode, String> {
    match cli.command {
        Command::List => {
            for b in bench::available() {
                println!(
                    "{:16} {:?} {} {}",
                    b.name,
                    b.tiers,
                    b.program,
                    b.args.join(" ")
                );
            }
            Ok(ExitCode::SUCCESS)
        }
        Command::Micro {
            a,
            repeat,
            bench,
            inputs,
        } => {
            let cases = bench::pv_cases(&bench)?;
            let variant = Variant::load(&a)?;
            let mut pv = Adapter::new(Tier::P, &variant, &inputs, &inputs.fixtures)?;
            let mut lock = Lock::take(&inputs.lock)?;
            for case in cases {
                let mut check = None;
                for _ in 0..repeat.get() {
                    let m = pv.launch(case)?;
                    if m.check.is_empty() || check.as_ref().is_some_and(|old| old != &m.check) {
                        return Err(format!("{} missing or inconsistent work check", case.name));
                    }
                    let (scope, sim, counters) = match m.sim_ns {
                        Some(ns) => ("window", ns, m.window_counters),
                        None => (
                            "launch",
                            m.sim_total_ns.ok_or("missing PV time")?,
                            m.whole_counters,
                        ),
                    };
                    let counters = counters
                        .map(|c| format!("  {} instructions  {} cycles", c.instructions, c.cycles))
                        .unwrap_or_default();
                    println!(
                        "{:14} {scope}  {:8.3} ms host  {sim} ns guest{counters}  check={}",
                        case.name,
                        m.value_ns as f64 / 1e6,
                        m.check
                    );
                    check = Some(m.check);
                }
            }
            // This session never retakes the lock. The inter-block yield is unnecessary.
            lock.release();
            Ok(ExitCode::SUCCESS)
        }
        Command::Id { a, tier } => {
            let id = Variant::load(&a)?.identity(&[tier.into()])?;
            println!(
                "{}",
                serde_json::to_string_pretty(&id).map_err(|e| e.to_string())?
            );
            Ok(ExitCode::SUCCESS)
        }
        Command::Ab {
            a,
            b,
            tier,
            bench,
            subject,
            margin,
            blocks,
            aa_blocks,
            plan_sd,
            seed,
            out,
            inputs,
        } => {
            let session = report::Session {
                a: Variant::load(&a)?,
                b: Variant::load(&b)?,
                tier: tier.into(),
                benches: bench,
                subject,
                margin,
                blocks,
                aa_blocks,
                plan_sd,
                seed,
                out,
            };
            report::run_session(session, &inputs)
        }
        Command::Guard { name, a, inputs } => guard(&name, &Variant::load(&a)?, &inputs),
        Command::Native {
            a,
            bench,
            pairs,
            out,
            inputs,
        } => native(&Variant::load(&a)?, &bench, pairs, out, &inputs),
    }
}

/// `native`: per bench, a warm-up pair and then `pairs` pairs of one native
/// and one translated launch (order alternating), with the lock held per pair.
/// Prints one Markdown row per bench: medians per operation and the ratio.
fn native(
    v: &Variant,
    benches: &[String],
    pairs: usize,
    out: PathBuf,
    inputs: &Inputs,
) -> Result<ExitCode, String> {
    use std::io::Write;
    std::fs::create_dir_all(&out).map_err(|e| format!("{}: {e}", out.display()))?;
    let scratch = abs(&out)?;
    let path = scratch.join("launches.jsonl");
    let mut log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    let mut native = Adapter::native(v, inputs)?;
    let mut translated = Adapter::new(Tier::P, v, inputs, &scratch)?;
    println!(
        "| {} | ops | native µs/op | translated µs/op | × native | translated sim µs/op | pairs |",
        v.name
    );
    println!("|---|---|---|---|---|---|---|");
    for name in benches {
        let b = bench::find(name)?;
        let ops = b.ops.max(1) as f64;
        let (mut n, mut d, mut sim) = (Vec::new(), Vec::new(), Vec::new());
        for i in 0..=pairs {
            let lock = Lock::take(&inputs.lock)?;
            let mut run = |native_first: bool| -> Result<_, String> {
                let first = if native_first {
                    &mut native
                } else {
                    &mut translated
                };
                let a = first.launch(b)?;
                let second = if native_first {
                    &mut translated
                } else {
                    &mut native
                };
                let c = second.launch(b)?;
                Ok(if native_first { (a, c) } else { (c, a) })
            };
            let (mn, md) = run(i % 2 == 0)?;
            drop(lock);
            if mn.check != md.check {
                return Err(format!(
                    "{name}: native check {} differs from translated {}",
                    mn.check, md.check
                ));
            }
            for (mode, m) in [("native", &mn), ("translated", &md)] {
                let line = serde_json::json!({
                    "variant": v.name, "bench": name,
                    "mode": mode, "warmup": i == 0, "ops": b.ops, "measure": m,
                });
                writeln!(log, "{line}").map_err(|e| e.to_string())?;
            }
            if i > 0 {
                n.push(mn.value_ns as f64 / ops / 1e3);
                d.push(md.value_ns as f64 / ops / 1e3);
                if let Some(s) = md.sim_ns.or(md.fixture_ns) {
                    sim.push(s as f64 / ops / 1e3);
                }
            }
        }
        let median = |v: &mut Vec<f64>| -> f64 {
            if v.is_empty() {
                return f64::NAN;
            }
            v.sort_by(|a, b| a.total_cmp(b));
            let k = v.len();
            if k % 2 == 1 {
                v[k / 2]
            } else {
                (v[k / 2 - 1] + v[k / 2]) / 2.0
            }
        };
        let (mn, md, ms) = (median(&mut n), median(&mut d), median(&mut sim));
        println!(
            "| {name} | {} | {mn:.1} | {md:.1} | {:.1} | {} | {pairs} |",
            b.ops,
            md / mn,
            if ms.is_nan() {
                "–".into()
            } else {
                format!("{ms:.1}")
            }
        );
    }
    Ok(ExitCode::SUCCESS)
}

/// G1 (DESIGN §9): two threads' compare-and-swap increments with a block
/// boundary between each load- and store-exclusive, at budgets 1, 97 and
/// 10,000. Completion is the positive signal; a lost reservation retries
/// until the simulated limit and fails.
fn guard(name: &str, v: &Variant, inputs: &Inputs) -> Result<ExitCode, String> {
    if name != "g1" {
        return Err(format!("unknown guard {name}; stage 1 has g1"));
    }
    #[cfg(seedbox_bench_pv)]
    {
        let g1 = bench::Bench {
            name: "g1",
            tiers: &[Tier::P],
            program: "g1-exclusive",
            args: &[],
            env: &[],
            ops: 0,
        };
        let mut failed = false;
        for budget in [1, 97, 10_000] {
            let mut variant = v.clone();
            variant.budget = budget;
            let mut p = pv::Pv::new(&variant, &abs(&inputs.fixtures)?)?;
            // As pv_progress: five simulated seconds for boot, plus one PV
            // call per bounded block (2,000,000) and a million more for the
            // loader, stdio and exit, at the variant's factor.
            p.sim_limit_ns = 5_000_000_000 + 3_000_000 * u64::from(variant.factor);
            let lock = Lock::take(&inputs.lock)?;
            let result = p.launch(&g1);
            drop(lock);
            let ok = matches!(&result, Ok(m) if m.check == "EXCLUSIVE=OK COUNT=2000");
            failed |= !ok;
            match result {
                Ok(m) => println!(
                    "g1 {} budget={budget}: {} ({})",
                    v.name,
                    if ok { "PASS" } else { "FAIL" },
                    m.check
                ),
                Err(e) => println!("g1 {} budget={budget}: FAIL ({e})", v.name),
            }
        }
        Ok(if failed {
            ExitCode::from(1)
        } else {
            ExitCode::SUCCESS
        })
    }
    #[cfg(not(seedbox_bench_pv))]
    {
        let _ = (v, inputs);
        Err("g1 needs a native PV host".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lock_handles_single_component_and_non_directory_collisions() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("file");
        std::fs::write(&file, b"x").unwrap();
        assert!(Lock::take(file.to_str().unwrap()).is_err());

        #[cfg(unix)]
        {
            let broken = dir.path().join("dangling");
            std::os::unix::fs::symlink(dir.path().join("missing"), &broken).unwrap();
            assert!(Lock::take(broken.to_str().unwrap()).is_err());
        }

        let rel = dir.path().join("ok.lock");
        let lock = Lock::take(rel.to_str().unwrap()).unwrap();
        assert!(rel.is_dir());
        assert_eq!(lock_parent(&rel), Some(dir.path()));
        drop(lock);
        assert!(!rel.exists());

        // A single component names the working directory, which exists.
        assert_eq!(lock_parent(Path::new("ok.lock")), None);
        assert_eq!(lock_parent(Path::new("")), None);
    }
}
