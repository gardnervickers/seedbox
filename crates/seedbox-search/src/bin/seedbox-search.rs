use clap::{Parser, Subcommand};
use seedbox_search::oracles::{elle, linearizability};
use std::{io::Write, path::PathBuf, process::ExitCode};

/// Write one result line to stdout, reporting a write error rather than
/// panicking on it.
///
/// `println!` panics when stdout is gone, which a long anomaly or sweep listing
/// piped to a consumer that exits early will do. This CLI returns contextual
/// errors instead.
macro_rules! out {
    ($($arg:tt)*) => {
        writeln!(std::io::stdout().lock(), $($arg)*).map_err(|e| format!("write stdout: {e}"))?
    };
}

#[derive(Parser)]
#[command(name = "seedbox-search")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Verify a recorded JSON history with the formal Porcupine linearizability or Elle list-append isolation checker.
    #[command(
        long_about = "Verify a recorded JSON history with the formal Porcupine \
         linearizability or Elle list-append isolation checker.\n\n\
         Exit codes:\n  \
         0  the history satisfies the model\n  \
         1  the history violates it: a linearizability violation, or Elle anomalies\n  \
         2  bad invocation, or an unreadable or unparseable history\n  \
         3  inconclusive: nothing to check, no determinate operation, or the \
         search budget ran out before deciding"
    )]
    CheckHistory {
        /// Checker mode: `linearizability` or `elle`.
        #[arg(long)]
        mode: String,
        /// For `elle`: target isolation level (`read-committed`, `snapshot`, `serializable`).
        #[arg(long, default_value = "serializable")]
        isolation: String,
        /// Path to JSON file containing either `[HistoryOp, ...]` or `[Txn, ...]`.
        history: PathBuf,
    },
}

/// Exit codes. These tools are scripted against, so a model violation, an
/// inconclusive check and a bad invocation have to be told apart. Documented
/// in `check-history --help`.
const EXIT_OK: u8 = 0;
const EXIT_VIOLATION: u8 = 1;
const EXIT_USAGE: u8 = 2;
const EXIT_INDETERMINATE: u8 = 3;

/// Print a linearizability verdict, with the counts behind it, and return its
/// exit code. The counts matter: `ops=0 verdict=OK` used to be how a crashed
/// oracle looked.
fn report_linearizability(ops: usize, verdict: &linearizability::Verdict) -> Result<u8, String> {
    match verdict {
        linearizability::Verdict::Linearizable { keys, definite_ops } => {
            out!(
                "check-history mode=linearizability ops={ops} definite_ops={definite_ops} \
                 keys={keys} verdict=LINEARIZABLE"
            );
            Ok(EXIT_OK)
        }
        linearizability::Verdict::Violation(v) => {
            out!(
                "check-history mode=linearizability ops={ops} key={} verdict=VIOLATION",
                v.key
            );
            out!("  {}", v.detail);
            Ok(EXIT_VIOLATION)
        }
        linearizability::Verdict::Indeterminate { detail } => {
            out!("check-history mode=linearizability ops={ops} verdict=INDETERMINATE");
            out!("  {detail}");
            Ok(EXIT_INDETERMINATE)
        }
    }
}

/// Print an Elle verdict and return its exit code. The anomaly list is the
/// result, so it goes to stdout with the verdict.
fn report_elle(txns: &[elle::Txn], level: elle::IsolationLevel) -> Result<u8, String> {
    let committed = txns
        .iter()
        .filter(|t| t.committed && !t.indeterminate)
        .count();
    if let Some(detail) = elle::nothing_checked(txns) {
        out!(
            "check-history mode=elle isolation={level:?} txns={} committed={committed} \
             verdict=INDETERMINATE",
            txns.len()
        );
        out!("  {detail}");
        return Ok(EXIT_INDETERMINATE);
    }
    let anomalies = elle::check_list_append(txns, level);
    if anomalies.is_empty() {
        out!(
            "check-history mode=elle isolation={level:?} txns={} committed={committed} \
             verdict=CLEAN",
            txns.len()
        );
        return Ok(EXIT_OK);
    }
    out!(
        "check-history mode=elle isolation={level:?} txns={} committed={committed} \
         anomalies={} verdict=VIOLATION",
        txns.len(),
        anomalies.len()
    );
    for a in &anomalies {
        out!("  ANOMALY {}: {} cycle={:?}", a.kind, a.detail, a.cycle);
    }
    Ok(EXIT_VIOLATION)
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let mut exit = EXIT_OK;
    match run(cli.command, &mut exit) {
        Ok(()) => ExitCode::from(exit),
        Err(err) => {
            eprintln!("error: {err}");
            ExitCode::from(EXIT_USAGE)
        }
    }
}

/// Run one subcommand, printing its results to stdout. `exit` carries a verdict
/// code back to `main`; everything else returns a contextual error.
fn run(command: Command, exit: &mut u8) -> Result<(), String> {
    match command {
        Command::CheckHistory {
            mode,
            isolation,
            history,
        } => {
            let raw = std::fs::read_to_string(&history)
                .map_err(|e| format!("read {}: {e}", history.display()));
            raw.and_then(|text| match mode.to_ascii_lowercase().as_str() {
                "linearizability" | "lin" | "porcupine" => {
                    let ops: Vec<linearizability::HistoryOp> = serde_json::from_str(&text)
                        .map_err(|e| format!("parse HistoryOp JSON: {e}"))?;
                    *exit =
                        report_linearizability(ops.len(), &linearizability::check_history(&ops))?;
                    Ok(())
                }
                "elle" | "isolation" => {
                    let level = match isolation.to_ascii_lowercase().as_str() {
                        "rc" | "read-committed" | "read_committed" => {
                            elle::IsolationLevel::ReadCommitted
                        }
                        "si" | "snapshot" | "snapshot-isolation" | "repeatable-read" => {
                            elle::IsolationLevel::SnapshotIsolation
                        }
                        "ser" | "serializable" | "ssi" => elle::IsolationLevel::Serializable,
                        other => return Err(format!("unknown isolation level `{other}`")),
                    };
                    let txns: Vec<elle::Txn> = serde_json::from_str(&text)
                        .map_err(|e| format!("parse Elle Txn JSON: {e}"))?;
                    *exit = report_elle(&txns, level)?;
                    Ok(())
                }
                other => Err(format!(
                    "unknown check-history mode `{other}` (use linearizability or elle)"
                )),
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn check_history_verdicts_get_distinct_exit_codes() {
        let op = |id: usize, call_ns: u64, ret_ns: u64, op: linearizability::RegOp| {
            linearizability::HistoryOp {
                id,
                client: 1,
                key: "k".into(),
                call_ns,
                ret_ns,
                op,
            }
        };
        let clean = vec![
            op(
                1,
                0,
                10,
                linearizability::RegOp::Write {
                    value: "1".into(),
                    indeterminate: false,
                },
            ),
            op(
                2,
                11,
                20,
                linearizability::RegOp::Read {
                    observed: Some("1".into()),
                },
            ),
        ];
        assert_eq!(
            report_linearizability(clean.len(), &linearizability::check_history(&clean)).unwrap(),
            EXIT_OK
        );

        let stale = vec![
            op(
                1,
                0,
                10,
                linearizability::RegOp::Write {
                    value: "1".into(),
                    indeterminate: false,
                },
            ),
            op(2, 11, 20, linearizability::RegOp::Read { observed: None }),
        ];
        assert_eq!(
            report_linearizability(stale.len(), &linearizability::check_history(&stale)).unwrap(),
            EXIT_VIOLATION
        );

        // An empty history is "nothing checked", never a pass.
        assert_eq!(
            report_linearizability(0, &linearizability::check_history(&[])).unwrap(),
            EXIT_INDETERMINATE
        );
        // Neither is a search that ran out of budget.
        assert_eq!(
            report_linearizability(
                12,
                &linearizability::Verdict::Indeterminate {
                    detail: "search budget exhausted".into()
                }
            )
            .unwrap(),
            EXIT_INDETERMINATE
        );
    }

    #[test]
    fn elle_verdicts_get_distinct_exit_codes() {
        let level = elle::IsolationLevel::Serializable;
        assert_eq!(report_elle(&[], level).unwrap(), EXIT_INDETERMINATE);

        let clean = vec![
            elle::Txn {
                id: 1,
                committed: true,
                indeterminate: false,
                ops: vec![elle::ListOp::Append {
                    key: "x".into(),
                    value: 1,
                }],
            },
            elle::Txn {
                id: 2,
                committed: true,
                indeterminate: false,
                ops: vec![elle::ListOp::Read {
                    key: "x".into(),
                    values: vec![1],
                }],
            },
        ];
        assert_eq!(report_elle(&clean, level).unwrap(), EXIT_OK);

        let aborted_read = vec![
            elle::Txn {
                id: 1,
                committed: false,
                indeterminate: false,
                ops: vec![elle::ListOp::Append {
                    key: "x".into(),
                    value: 1,
                }],
            },
            elle::Txn {
                id: 2,
                committed: true,
                indeterminate: false,
                ops: vec![elle::ListOp::Read {
                    key: "x".into(),
                    values: vec![1],
                }],
            },
        ];
        assert_eq!(report_elle(&aborted_read, level).unwrap(), EXIT_VIOLATION);
    }
}
