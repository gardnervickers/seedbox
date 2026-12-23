//! The history checkers against brute-force references that try every order,
//! over small seeded random histories.

use seedbox_oracle::RandomExt;
use seedbox_oracle::{
    elle::{check_list_append, IsolationLevel, ListOp, Txn},
    linearizability::{check_history, HistoryOp, RegOp, Verdict},
};
use std::collections::BTreeMap;

const CASES: usize = 10_000;

/// Small draws for the generators below.
struct Rng(seedbox_oracle::Rng);

impl Rng {
    fn new(seed: u64) -> Self {
        Self(seedbox_oracle::Rng::new(seed))
    }
    fn range_usize(&mut self, below: usize) -> usize {
        self.0.below(below as u64) as usize
    }
    fn range_u64(&mut self, low: u64, high: u64) -> u64 {
        self.0.range(low, high)
    }
    fn chance(&mut self, n: u64, of: u64) -> bool {
        self.0.below(of) < n
    }
}

/// The register after `op` runs on `state`, or `None` if it cannot run there.
fn step(op: &RegOp, state: &Option<String>) -> Option<Option<String>> {
    match op {
        RegOp::Read { observed } => (observed == state).then(|| state.clone()),
        RegOp::Write { value, .. } => Some(Some(value.clone())),
        RegOp::Cas {
            expected,
            new_value,
            succeeded,
            indeterminate,
        } => match (expected == state, *succeeded || *indeterminate) {
            (true, true) => Some(Some(new_value.clone())),
            (false, false) => Some(state.clone()),
            _ => None,
        },
    }
}

fn unknown(op: &RegOp) -> bool {
    matches!(
        op,
        RegOp::Write {
            indeterminate: true,
            ..
        } | RegOp::Cas {
            indeterminate: true,
            ..
        }
    )
}

/// Whether some order of `left` that respects real time explains one key.
/// Operations of unknown outcome never returned, and may be left out.
fn linearizes(left: &[&HistoryOp], state: &Option<String>) -> bool {
    left.iter().all(|op| unknown(&op.op))
        || (0..left.len()).any(|i| {
            let op = left[i];
            let mut rest = left.to_vec();
            rest.remove(i);
            !rest
                .iter()
                .any(|other| !unknown(&other.op) && other.ret_ns < op.call_ns)
                && step(&op.op, state).is_some_and(|next| linearizes(&rest, &next))
        })
}

/// A history of real registers, with some results then replaced.
fn random_register_history(rng: &mut Rng) -> Vec<HistoryOp> {
    let keys = 1 + rng.range_usize(2);
    let mut registers = vec![None::<String>; keys];
    let mut now = 0;
    let corrupt = rng.chance(1, 2);
    let mut history = Vec::new();
    for id in 0..2 + rng.range_usize(6) {
        // Operations take effect in this order, at `now`, inside intervals that
        // overlap and often share their endpoints.
        now += rng.range_u64(0, 2);
        let key = rng.range_usize(keys);
        // Few values, so different writes often write the same one.
        let value = |rng: &mut Rng| rng.range_usize(3).to_string();
        let maybe = |rng: &mut Rng| (!rng.chance(1, 3)).then(|| rng.range_usize(3).to_string());
        let indeterminate = rng.chance(1, 4);
        let applied = !indeterminate || rng.chance(1, 2);
        let mut op = match rng.range_usize(4) {
            0 | 1 => RegOp::Read {
                observed: registers[key].clone(),
            },
            2 => RegOp::Write {
                value: value(rng),
                indeterminate,
            },
            _ => {
                let expected = maybe(rng);
                RegOp::Cas {
                    succeeded: !indeterminate && expected == registers[key],
                    expected,
                    new_value: value(rng),
                    indeterminate,
                }
            }
        };
        if applied {
            if let Some(next) = step(&op, &registers[key]) {
                registers[key] = next;
            }
        }
        if corrupt && rng.chance(1, 4) {
            match &mut op {
                RegOp::Read { observed } => *observed = maybe(rng),
                RegOp::Cas { succeeded, .. } => *succeeded = !*succeeded,
                RegOp::Write { .. } => {}
            }
        }
        history.push(HistoryOp {
            id,
            client: id,
            key: format!("k{key}"),
            call_ns: now.saturating_sub(rng.range_u64(0, 3)),
            ret_ns: now + rng.range_u64(0, 3),
            op,
        });
    }
    history
}

#[test]
fn linearizability_agrees_with_trying_every_order() {
    let mut rng = Rng::new(1);
    let (mut passed, mut failed) = (0, 0);
    for case in 0..CASES {
        let history = random_register_history(&mut rng);
        let expected = ["k0", "k1"].iter().all(|key| {
            let ops: Vec<_> = history.iter().filter(|op| op.key == *key).collect();
            linearizes(&ops, &None)
        });
        match check_history(&history) {
            Verdict::Linearizable { .. } if expected => passed += 1,
            Verdict::Violation(_) if !expected => failed += 1,
            Verdict::Indeterminate { .. } if history.iter().all(|op| unknown(&op.op)) => {}
            other => panic!("case {case}: expected {expected}, got {other:?}: {history:#?}"),
        }
    }
    assert!(
        passed > CASES / 10 && failed > CASES / 10,
        "{passed} {failed}"
    );
}

type Lists = BTreeMap<String, Vec<i64>>;

/// Whether `txn` reads exactly what it would starting from `snapshot`.
fn reads_match(txn: &Txn, mut snapshot: Lists) -> bool {
    txn.ops.iter().all(|op| match op {
        ListOp::Append { key, value } => {
            snapshot.entry(key.clone()).or_default().push(*value);
            true
        }
        ListOp::Read { key, values } => snapshot.get(key).map_or(&[][..], |v| v) == *values,
    })
}

fn apply(txn: &Txn, lists: &mut Lists) {
    for op in &txn.ops {
        if let ListOp::Append { key, value } = op {
            lists.entry(key.clone()).or_default().push(*value);
        }
    }
}

fn writes<'a>(txn: &'a Txn, key: &'a str) -> bool {
    txn.ops
        .iter()
        .any(|op| matches!(op, ListOp::Append { key: k, .. } if k == key))
}

/// Whether some commit order explains every read. A serializable transaction
/// reads the state it commits on; under snapshot isolation it reads any earlier
/// one, if nobody has since committed a write to a key it writes.
fn explained(left: &[&Txn], done: &[&Txn], states: &[Lists], snapshots: bool) -> bool {
    left.is_empty()
        || (0..left.len()).any(|i| {
            let txn = left[i];
            let oldest = if snapshots { 0 } else { done.len() };
            let ok = (oldest..=done.len()).any(|at| {
                let conflict = done[at..].iter().any(|other| {
                    ["x", "y"]
                        .iter()
                        .any(|key| writes(txn, key) && writes(other, key))
                });
                !conflict && reads_match(txn, states[at].clone())
            });
            ok && {
                let mut rest = left.to_vec();
                rest.remove(i);
                let mut done = done.to_vec();
                done.push(txn);
                let mut states = states.to_vec();
                let mut next = states[states.len() - 1].clone();
                apply(txn, &mut next);
                states.push(next);
                explained(&rest, &done, &states, snapshots)
            }
        })
}

/// Transactions run against real lists: serially, or on old snapshots with no
/// check for conflicting writes, and sometimes with a read then damaged.
fn random_transactions(rng: &mut Rng) -> Vec<Txn> {
    let serial = rng.chance(1, 3);
    let damaged = rng.chance(1, 3);
    let mut states = vec![Lists::new()];
    let mut txns = Vec::new();
    let mut value = 0;
    for id in 0..2 + rng.range_usize(4) {
        let committed = !rng.chance(1, 8);
        let last = states.len() - 1;
        let oldest = if serial { last } else { 0 };
        let mut view = states[oldest + rng.range_usize(last - oldest + 1)].clone();
        let mut ops = Vec::new();
        for _ in 0..1 + rng.range_usize(4) {
            let key = ["x", "y"][rng.range_usize(2)].to_owned();
            if rng.chance(1, 2) {
                value += 1;
                view.entry(key.clone()).or_default().push(value);
                ops.push(ListOp::Append { key, value });
            } else {
                let mut values = view.get(&key).cloned().unwrap_or_default();
                if damaged && rng.chance(1, 6) {
                    values.pop();
                }
                ops.push(ListOp::Read { key, values });
            }
        }
        let txn = Txn {
            id,
            committed,
            indeterminate: rng.chance(1, 8),
            ops,
        };
        if committed || (damaged && rng.chance(1, 6)) {
            let mut next = states[last].clone();
            apply(&txn, &mut next);
            states.push(next);
        }
        txns.push(txn);
    }
    // The order a history lists its transactions in means nothing.
    for i in (1..txns.len()).rev() {
        txns.swap(i, rng.range_usize(i + 1));
    }
    txns
}

/// Whether some outcome of the unknown commits, in some order, explains `txns`.
fn some_outcome_explained(txns: &[Txn], snapshots: bool) -> bool {
    let unknown: Vec<_> = txns.iter().filter(|t| t.indeterminate).collect();
    (0..1 << unknown.len()).any(|outcome: usize| {
        let mut committed: Vec<_> = txns
            .iter()
            .filter(|t| t.committed && !t.indeterminate)
            .collect();
        committed.extend(
            (0..unknown.len()).filter_map(|i| (outcome >> i & 1 == 1).then_some(unknown[i])),
        );
        explained(&committed, &[], &[Lists::new()], snapshots)
    })
}

/// Whether a committed read showed every committed append. The order of those
/// it did not show is unknown, so a violation may then go unproven.
fn all_observed(txns: &[Txn]) -> bool {
    let committed = || {
        txns.iter()
            .filter(|t| t.committed && !t.indeterminate)
            .flat_map(|t| &t.ops)
    };
    committed().all(|op| match op {
        ListOp::Read { .. } => true,
        ListOp::Append { value, .. } => committed()
            .any(|op| matches!(op, ListOp::Read { values, .. } if values.contains(value))),
    })
}

#[test]
fn elle_agrees_with_trying_every_commit_order() {
    let mut rng = Rng::new(1);
    for (level, snapshots) in [
        (IsolationLevel::Serializable, false),
        (IsolationLevel::SnapshotIsolation, true),
    ] {
        let (mut passed, mut failed, mut unproven) = (0, 0, 0);
        for case in 0..CASES {
            let txns = random_transactions(&mut rng);
            let anomalies = check_list_append(&txns, level);
            match (
                some_outcome_explained(&txns, snapshots),
                anomalies.is_empty(),
            ) {
                (true, true) => passed += 1,
                (false, false) => failed += 1,
                (false, true) if !all_observed(&txns) => unproven += 1,
                (expected, _) => {
                    panic!(
                        "{level:?} case {case}: expected {expected}, got {anomalies:?}: {txns:#?}"
                    )
                }
            }
        }
        assert!(
            passed > CASES / 10 && failed > CASES / 10 && unproven < CASES / 50,
            "{level:?}: {passed} {failed} {unproven}"
        );
    }
}
