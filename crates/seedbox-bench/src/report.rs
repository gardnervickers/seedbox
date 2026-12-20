//! A session: gate, schedule, launches, analysis, and the JSON and Markdown
//! reports. Every launch stays in the output, including failed ones.
use crate::{
    bench::{self, Bench},
    identity,
    measure::Measure,
    plan::{self, Kind, Role},
    stats::{self, Interval, Verdict},
    variant::{self, Tier, Variant},
    Adapter, Inputs, Lock,
};
use serde::Serialize;
use std::{collections::BTreeMap, fmt::Write as _, path::PathBuf, process::ExitCode};

pub struct Session {
    pub a: Variant,
    pub b: Variant,
    pub tier: Tier,
    pub benches: Vec<String>,
    pub subject: Vec<String>,
    pub margin: f64,
    pub blocks: usize,
    pub aa_blocks: usize,
    pub plan_sd: Option<f64>,
    pub seed: Option<u64>,
    pub out: PathBuf,
}

#[derive(Serialize)]
struct LaunchRecord {
    bench: String,
    /// None for the discarded warm-up launches.
    block: Option<usize>,
    kind: Option<Kind>,
    role: Option<Role>,
    variant: String,
    measure: Option<Measure>,
    error: Option<String>,
}

#[derive(Serialize)]
struct BenchResult {
    bench: String,
    verdict: Verdict,
    reason: String,
    ab: Option<Interval>,
    aa: Option<Interval>,
    /// Rule 7: the verdict without blocks that had a launch under 99 % P-core share.
    sensitivity: Option<String>,
    /// Absolute start cost (P: host time to the start marker), its own interval.
    start: Option<Interval>,
    whole: Option<Interval>,
    median_a_ns: Option<f64>,
    median_b_ns: Option<f64>,
    sim_a: Vec<u64>,
    sim_b: Vec<u64>,
    sim_equal: bool,
    instructions_ratio: Option<f64>,
    void_blocks: usize,
}

#[derive(Serialize)]
struct Report<'a> {
    tier: Tier,
    seed: u64,
    margin: f64,
    blocks: usize,
    aa_blocks: usize,
    a: &'a Variant,
    b: &'a Variant,
    identity_a: BTreeMap<String, String>,
    identity_b: BTreeMap<String, String>,
    declared_differences: Vec<String>,
    planned_half_width: Option<f64>,
    ended: String,
    wall_s: f64,
    results: Vec<BenchResult>,
    launches: Vec<LaunchRecord>,
}

fn median(mut v: Vec<f64>) -> Option<f64> {
    if v.is_empty() {
        return None;
    }
    v.sort_by(f64::total_cmp);
    let n = v.len();
    Some(if n % 2 == 1 {
        v[n / 2]
    } else {
        0.5 * (v[n / 2 - 1] + v[n / 2])
    })
}

pub fn run_session(s: Session, inputs: &Inputs) -> Result<ExitCode, String> {
    let begin = std::time::Instant::now();
    let benches: Vec<&'static Bench> = s
        .benches
        .iter()
        .map(|n| bench::find(n))
        .collect::<Result<_, _>>()?;
    for b in &benches {
        if !b.tiers.contains(&s.tier) {
            return Err(format!(
                "bench {} does not run at tier {:?}",
                b.name, s.tier
            ));
        }
    }
    let identity_a = identity(&s.a, s.tier)?;
    let identity_b = identity(&s.b, s.tier)?;
    let declared = match variant::gate(&identity_a, &identity_b, &s.subject) {
        Ok(d) => d,
        Err(refusal) => {
            eprintln!("seedbox-bench: {refusal}");
            return Ok(ExitCode::from(3));
        }
    };
    let seed = match s.seed {
        Some(seed) => seed,
        None => {
            let mut bytes = [0; 8];
            getrandom::fill(&mut bytes).map_err(|e| e.to_string())?;
            u64::from_le_bytes(bytes)
        }
    };
    let planned = s.plan_sd.map(|sd| stats::planned_half_width(sd, s.blocks));
    if let Some(h) = planned {
        let reach = if h < s.margin { "within" } else { "OUT OF" };
        eprintln!(
            "planned half-width ±{h:.2}% at {} blocks: margin {}% is {reach} reach",
            s.blocks, s.margin
        );
    }
    std::fs::create_dir_all(&s.out).map_err(|e| format!("{}: {e}", s.out.display()))?;
    let out = std::fs::canonicalize(&s.out).map_err(|e| e.to_string())?;
    // Each side has its own scratch: a J server per side even for an A/A pair.
    let side = |name: &str| {
        let dir = out.join(name);
        std::fs::create_dir_all(&dir)
            .map(|_| dir)
            .map_err(|e| e.to_string())
    };
    let mut a = Adapter::new(s.tier, &s.a, &[], inputs, &side("a")?)?;
    let mut b = Adapter::new(s.tier, &s.b, &[], inputs, &side("b")?)?;
    let mut rng = plan::Rng::new(seed);
    let schedule = plan::schedule(benches.len(), s.blocks, s.aa_blocks, &mut rng);
    let mut launches = vec![];
    let mut expected: BTreeMap<&str, String> = BTreeMap::new();
    let mut correctness = None;
    // One warm-up launch per variant and bench, discarded (rule 1).
    // P and J hold the HVF lock for one scheduled block (each bench's four
    // launches) and yield it between blocks (see Lock).
    let lock = Lock::take(&inputs.lock, s.tier)?;
    'session: for bench in &benches {
        for (adapter, v) in [(&mut a, &s.a), (&mut b, &s.b)] {
            let r = adapter.launch(bench);
            if let Some(e) = check(&r, bench.name, &mut expected) {
                correctness = Some(e);
            }
            launches.push(record(bench.name, None, None, None, &v.name, r));
            if correctness.is_some() {
                break 'session;
            }
        }
    }
    drop(lock);
    if correctness.is_none() {
        'blocks: for block in &schedule {
            let _lock = Lock::take(&inputs.lock, s.tier)?;
            for &i in &block.benches {
                let bench = benches[i];
                for role in block.pattern {
                    let (adapter, v) = match (block.kind, role) {
                        (Kind::Ab, Role::Second) => (&mut b, &s.b),
                        _ => (&mut a, &s.a),
                    };
                    let r = adapter.launch(bench);
                    let failed = check(&r, bench.name, &mut expected);
                    launches.push(record(
                        bench.name,
                        Some(block.index),
                        Some(block.kind),
                        Some(role),
                        &v.name,
                        r,
                    ));
                    if let Some(e) = failed {
                        correctness = Some(e);
                        break 'blocks;
                    }
                }
            }
            eprintln!("block {}/{} done", block.index + 1, schedule.len());
        }
    }
    drop((a, b));
    // Inputs read once must still be the inputs hashed before the session.
    let changed = identity(&s.a, s.tier)? != identity_a || identity(&s.b, s.tier)? != identity_b;
    // What each run resolved (J: clock epoch and image digests) must agree
    // across both sides, outside a declared subject.
    let resolved = resolved_mismatch(&launches, &s.subject);
    let mut results: Vec<BenchResult> = benches
        .iter()
        .map(|bench| analyse(bench.name, &schedule, &launches, s.margin))
        .collect();
    for r in &mut results {
        let void = match (&correctness, changed, &resolved) {
            (Some(e), _, _) => Some(format!("correctness failure ended the session: {e}")),
            (None, true, _) => Some("an input changed during the session".into()),
            (None, false, Some(m)) => Some(m.clone()),
            _ => None,
        };
        if let Some(reason) = void {
            r.verdict = Verdict::Inconclusive;
            r.reason = reason;
        }
    }
    let report = Report {
        tier: s.tier,
        seed,
        margin: s.margin,
        blocks: s.blocks,
        aa_blocks: s.aa_blocks,
        a: &s.a,
        b: &s.b,
        identity_a,
        identity_b,
        declared_differences: declared,
        planned_half_width: planned,
        ended: correctness.clone().unwrap_or_else(|| "complete".into()),
        wall_s: begin.elapsed().as_secs_f64(),
        results,
        launches,
    };
    let json = serde_json::to_string_pretty(&report).map_err(|e| e.to_string())?;
    std::fs::write(out.join("report.json"), json).map_err(|e| e.to_string())?;
    let md = markdown(&report);
    std::fs::write(out.join("report.md"), &md).map_err(|e| e.to_string())?;
    print!("{md}");
    Ok(if correctness.is_some() {
        ExitCode::from(4)
    } else {
        ExitCode::SUCCESS
    })
}

/// The first resolved input (per bench, J) whose value differs between
/// launches, unless the subject covers it.
fn resolved_mismatch(launches: &[LaunchRecord], subject: &[String]) -> Option<String> {
    let mut seen: BTreeMap<(&str, &str), &str> = BTreeMap::new();
    for l in launches {
        let Some(m) = &l.measure else { continue };
        for (key, value) in &m.resolved {
            if subject.iter().any(|s| s == key) {
                continue;
            }
            let first = seen
                .entry((l.bench.as_str(), key.as_str()))
                .or_insert(value);
            if *first != value.as_str() {
                return Some(format!(
                    "{}: resolved {key} differs between launches ({first} vs {value})",
                    l.bench
                ));
            }
        }
    }
    None
}

/// Rule 7's correctness half: a launch whose check differs from the bench's
/// first check is a wrong result, which ends the session.
fn check(
    r: &Result<(Measure, Vec<u8>), String>,
    bench: &'static str,
    expected: &mut BTreeMap<&str, String>,
) -> Option<String> {
    let Ok((m, _)) = r else { return None };
    let first = expected.entry(bench).or_insert_with(|| m.check.clone());
    (*first != m.check).then(|| format!("{bench}: check {} after {}", m.check, first))
}

fn record(
    bench: &str,
    block: Option<usize>,
    kind: Option<Kind>,
    role: Option<Role>,
    variant: &str,
    r: Result<(Measure, Vec<u8>), String>,
) -> LaunchRecord {
    let (measure, error) = match r {
        Ok((m, _)) => (Some(m), None),
        Err(e) => (None, Some(e)),
    };
    if let Some(e) = &error {
        eprintln!("launch failed: {bench} {variant}: {e}");
    }
    LaunchRecord {
        bench: bench.into(),
        block,
        kind,
        role,
        variant: variant.into(),
        measure,
        error,
    }
}

fn analyse(
    name: &str,
    schedule: &[plan::Block],
    launches: &[LaunchRecord],
    margin: f64,
) -> BenchResult {
    struct Quad<'a> {
        kind: Kind,
        pattern: [Role; 4],
        m: Vec<&'a Measure>,
    }
    let mut quads = vec![];
    let mut void = 0;
    for block in schedule {
        let these: Vec<&LaunchRecord> = launches
            .iter()
            .filter(|l| l.bench == name && l.block == Some(block.index))
            .collect();
        if these.is_empty() {
            continue;
        }
        let m: Vec<&Measure> = these.iter().filter_map(|l| l.measure.as_ref()).collect();
        if m.len() == 4 {
            quads.push(Quad {
                kind: block.kind,
                pattern: block.pattern,
                m,
            });
        } else {
            void += 1;
        }
    }
    let interval =
        |kind: Kind, get: &dyn Fn(&Measure) -> Option<u64>, keep: &dyn Fn(&Quad) -> bool| {
            let data: Vec<f64> = quads
                .iter()
                .filter(|q| q.kind == kind && keep(q))
                .filter_map(|q| {
                    let v: Vec<f64> =
                        q.m.iter()
                            .filter_map(|m| get(m))
                            .map(|v| v as f64)
                            .collect();
                    (v.len() == 4 && v.iter().all(|x| *x > 0.0))
                        .then(|| plan::datum(&q.pattern, &[v[0], v[1], v[2], v[3]]))
                })
                .collect();
            Interval::of(&data)
        };
    let all = |_: &Quad| true;
    let value = |m: &Measure| Some(m.value_ns);
    let ab = interval(Kind::Ab, &value, &all);
    let aa = interval(Kind::Aa, &value, &all);
    let (verdict, reason) = stats::verdict(ab.as_ref(), aa.as_ref(), margin);
    let measured = quads
        .iter()
        .any(|q| q.m.iter().any(|m| m.p_share().is_some()));
    let sensitivity = measured.then(|| {
        let p_core = |q: &Quad| q.m.iter().all(|m| m.p_share().is_some_and(|s| s >= 0.99));
        let kept = quads
            .iter()
            .filter(|q| q.kind == Kind::Ab && p_core(q))
            .count();
        let ab2 = interval(Kind::Ab, &value, &p_core);
        let aa2 = interval(Kind::Aa, &value, &p_core);
        let (v2, _) = stats::verdict(ab2.as_ref(), aa2.as_ref(), margin);
        if kept < 2 {
            "fewer than two all-P-core blocks: inconclusive".to_owned()
        } else if v2 != verdict {
            format!("differs without sub-99 % blocks ({v2:?}, {kept} blocks): inconclusive")
        } else {
            format!("same without sub-99 % blocks ({kept} blocks)")
        }
    });
    let (verdict, reason) = match &sensitivity {
        Some(s) if s.ends_with("inconclusive") => {
            (Verdict::Inconclusive, format!("{reason}; rule 7: {s}"))
        }
        _ => (verdict, reason),
    };
    let side = |second: bool| -> Vec<&Measure> {
        quads
            .iter()
            .filter(|q| q.kind == Kind::Ab)
            .flat_map(|q| {
                q.pattern
                    .iter()
                    .zip(&q.m)
                    .filter(|(r, _)| (**r == Role::Second) == second)
                    .map(|(_, m)| *m)
            })
            .collect()
    };
    let sims = |ms: &[&Measure]| {
        let mut v: Vec<u64> = ms
            .iter()
            .filter_map(|m| m.sim_ns.or(m.sim_total_ns))
            .collect();
        v.sort();
        v.dedup();
        v
    };
    let (ma, mb) = (side(false), side(true));
    let instr = |ms: &[&Measure]| {
        median(
            ms.iter()
                .filter_map(|m| m.window_counters.map(|c| c.instructions as f64))
                .collect(),
        )
    };
    let (sim_a, sim_b) = (sims(&ma), sims(&mb));
    BenchResult {
        bench: name.into(),
        verdict,
        reason,
        start: interval(Kind::Ab, &|m: &Measure| m.start_ns, &all),
        whole: interval(Kind::Ab, &|m: &Measure| Some(m.whole_ns), &all),
        median_a_ns: median(ma.iter().map(|m| m.value_ns as f64).collect()),
        median_b_ns: median(mb.iter().map(|m| m.value_ns as f64).collect()),
        sim_equal: !sim_a.is_empty() && sim_a == sim_b,
        sim_a,
        sim_b,
        instructions_ratio: instr(&mb).zip(instr(&ma)).map(|(b, a)| b / a),
        ab,
        aa,
        sensitivity,
        void_blocks: void,
    }
}

fn show(i: &Option<Interval>) -> String {
    match i {
        Some(i) => format!(
            "{:+.2} … {:+.2} % (median {:+.2})",
            i.lo_pct, i.hi_pct, i.median_pct
        ),
        None => "–".into(),
    }
}

fn markdown(r: &Report) -> String {
    let mut s = String::new();
    let _ = writeln!(
        s,
        "# seedbox-bench {:?}: {} vs {}\n",
        r.tier, r.a.name, r.b.name
    );
    let _ = writeln!(
        s,
        "Seed {}, margin ±{} %, {} A/B blocks + {} A/A blocks, {:.0} s. Ended: {}.",
        r.seed, r.margin, r.blocks, r.aa_blocks, r.wall_s, r.ended
    );
    let _ = writeln!(
        s,
        "Declared differences: {}.\n",
        if r.declared_differences.is_empty() {
            "none (A/A)".into()
        } else {
            r.declared_differences.join(", ")
        }
    );
    let _ = writeln!(s, "| Bench | Verdict | B vs A | A/A | start (P) | median A ms | median B ms | sim A = B | void |");
    let _ = writeln!(s, "|---|---|---|---|---|---|---|---|---|");
    for b in &r.results {
        let ms = |v: Option<f64>| v.map_or("–".into(), |v| format!("{:.2}", v / 1e6));
        let _ = writeln!(
            s,
            "| {} | **{:?}** | {} | {} | {} | {} | {} | {} | {} |",
            b.bench,
            b.verdict,
            show(&b.ab),
            show(&b.aa),
            show(&b.start),
            ms(b.median_a_ns),
            ms(b.median_b_ns),
            if b.sim_a.is_empty() {
                "–".into()
            } else {
                b.sim_equal.to_string()
            },
            b.void_blocks
        );
    }
    let _ = writeln!(s);
    for b in &r.results {
        let _ = writeln!(
            s,
            "- {}: {}{}",
            b.bench,
            b.reason,
            b.sensitivity
                .as_ref()
                .map_or(String::new(), |x| format!("; rule 7: {x}"))
        );
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    fn launch(bench: &str, epoch: &str) -> LaunchRecord {
        let mut m = Measure::default();
        m.resolved.insert("epoch".into(), epoch.into());
        LaunchRecord {
            bench: bench.into(),
            block: None,
            kind: None,
            role: None,
            variant: "v".into(),
            measure: Some(m),
            error: None,
        }
    }

    #[test]
    fn a_run_that_resolved_another_epoch_voids_the_session() {
        let same = [launch("j", "1"), launch("j", "1"), launch("k", "2")];
        assert_eq!(resolved_mismatch(&same, &[]), None);
        let moved = [launch("j", "1"), launch("j", "2")];
        assert!(resolved_mismatch(&moved, &[]).unwrap().contains("epoch"));
        assert_eq!(resolved_mismatch(&moved, &["epoch".into()]), None);
    }
}
