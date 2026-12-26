//! Jepsen Elle list-append transactional isolation checker.
//!
//! Each transaction executes a sequence of `Append(key, val)` and
//! `Read(key, observed_list)` operations where every appended `val` is
//! globally unique. From observed lists alone, this checker infers:
//!
//! - `ww` (write-write) edges from adjacent list order across transactions
//! - `wr` (write-read) edges from the last element of an observed list
//! - `rw` (anti-dependency) edges from the element immediately following an
//!   observed list prefix in the final/maximal list for that key
//!
//! and detects Adya anomalies: `G0` (dirty write / divergent lists),
//! `G1a` (aborted read), `G1b` (intermediate read), `G1c` (circular
//! information flow), `G-single` / `P4` (snapshot-isolation / lost update),
//! and `G2` (write skew / serializability cycle).
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, VecDeque};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IsolationLevel {
    /// Forbids G0, G1a, G1b, G1c.
    ReadCommitted,
    /// Forbids ReadCommitted anomalies + P4 (lost update) + every cycle without two adjacent
    /// rw edges: G-single (one rw edge) and long fork.
    SnapshotIsolation,
    /// Forbids all cycles in `ww U wr U rw` (G2 / write skew).
    Serializable,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum ListOp {
    Append { key: String, value: i64 },
    Read { key: String, values: Vec<i64> },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Txn {
    pub id: usize,
    pub committed: bool,
    /// True if the commit's outcome is unknown, such as after a timeout or
    /// a lost connection. `committed` is then ignored: the transaction
    /// counts as committed if something that committed read one of its
    /// appends, and is left out otherwise.
    #[serde(default)]
    pub indeterminate: bool,
    pub ops: Vec<ListOp>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum DepKind {
    Ww,
    Wr,
    Rw,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ElleAnomaly {
    pub kind: String,
    pub detail: String,
    pub cycle: Vec<(usize, DepKind, usize)>,
}

/// Why `txns` cannot be checked at all, if so.
///
/// An empty history, one where nothing committed, or one whose committed
/// transactions never read, yields no dependency edges, so
/// [`check_list_append`] returns no anomalies for it. That is not a pass.
pub fn nothing_checked(txns: &[Txn]) -> Option<String> {
    if txns.is_empty() {
        return Some("history contains no transactions".to_owned());
    }
    let certain = |t: &&Txn| t.committed && !t.indeterminate;
    let committed = txns.iter().filter(certain).count();
    if committed == 0 {
        return Some(format!("none of the {} transactions committed", txns.len()));
    }
    let reads = txns
        .iter()
        .filter(certain)
        .flat_map(|t| &t.ops)
        .filter(|op| matches!(op, ListOp::Read { .. }))
        .count();
    if reads == 0 {
        return Some(format!(
            "{committed} committed transactions contain no reads, so no dependency can be inferred"
        ));
    }
    None
}

/// `txns` with every unknown outcome decided by what was observed: a read
/// of a transaction's append by one that committed proves it committed too.
fn decide_outcomes(txns: &[Txn]) -> Vec<Txn> {
    let mut decided: Vec<Txn> = txns
        .iter()
        .map(|t| Txn {
            committed: t.committed && !t.indeterminate,
            ..t.clone()
        })
        .collect();
    loop {
        let observed: BTreeSet<(&str, i64)> = decided
            .iter()
            .filter(|t| t.committed)
            .flat_map(|t| &t.ops)
            .filter_map(|op| match op {
                ListOp::Read { key, values } => Some((key, values)),
                ListOp::Append { .. } => None,
            })
            .flat_map(|(key, values)| values.iter().map(move |v| (key.as_str(), *v)))
            .collect();
        let proven: Vec<usize> = (0..decided.len())
            .filter(|&i| decided[i].indeterminate && !decided[i].committed)
            .filter(|&i| {
                decided[i].ops.iter().any(|op| {
                    matches!(op, ListOp::Append { key, value }
                        if observed.contains(&(key.as_str(), *value)))
                })
            })
            .collect();
        if proven.is_empty() {
            return decided;
        }
        for i in proven {
            decided[i].committed = true;
        }
    }
}

/// Verify that `txns` satisfy `level`, returning all detected anomalies
/// (empty vector = clean, provided [`nothing_checked`] is `None`).
pub fn check_list_append(txns: &[Txn], level: IsolationLevel) -> Vec<ElleAnomaly> {
    let mut anomalies = Vec::new();
    let txns = &decide_outcomes(txns)[..];

    // 1. Index every appended value -> (txn_id, key, committed, is_final_write_in_txn_for_key).
    let mut writer_of: BTreeMap<(String, i64), (usize, bool)> = BTreeMap::new();
    // Track per-(txn, key) the sequence of values appended by that txn (to detect G1b).
    let mut txn_key_writes: BTreeMap<(usize, String), Vec<i64>> = BTreeMap::new();
    for t in txns {
        for op in &t.ops {
            if let ListOp::Append { key, value } = op {
                writer_of.insert((key.clone(), *value), (t.id, t.committed));
                txn_key_writes
                    .entry((t.id, key.clone()))
                    .or_default()
                    .push(*value);
            }
        }
    }

    // 2. Collect all observed lists per key from committed transactions.
    // Check G1a (aborted/unknown write observed) and G1b (non-final write of another txn observed).
    let mut lists_by_key: BTreeMap<String, Vec<(usize, Vec<i64>)>> = BTreeMap::new();
    for t in txns {
        if !t.committed {
            continue;
        }
        // What this transaction has appended so far, which its reads show.
        let mut own: BTreeMap<&str, Vec<i64>> = BTreeMap::new();
        for op in &t.ops {
            if let ListOp::Append { key, value } = op {
                own.entry(key).or_default().push(*value);
            }
            if let ListOp::Read { key, values } = op {
                // The dependency graph has no edge from a transaction to
                // itself, so it cannot see one that misses its own writes.
                let expected = own.get(key.as_str()).map_or(&[][..], |v| v);
                let seen: Vec<i64> = values
                    .iter()
                    .copied()
                    .filter(|v| {
                        writer_of
                            .get(&(key.clone(), *v))
                            .is_some_and(|w| w.0 == t.id)
                    })
                    .collect();
                if seen != expected {
                    anomalies.push(ElleAnomaly {
                        kind: "INTERNAL_OWN_WRITES".into(),
                        detail: format!(
                            "txn {} had appended {expected:?} to key `{key}` but read {values:?}",
                            t.id
                        ),
                        cycle: Vec::new(),
                    });
                }
                // Check duplicate elements inside a single observed list and track each
                // other committed writer's observed subsequence to catch partial or
                // reordered writes.
                let mut uniq = BTreeSet::new();
                let mut seen_by_writer: BTreeMap<usize, Vec<i64>> = BTreeMap::new();
                for &v in values {
                    let first = uniq.insert(v);
                    if !first {
                        anomalies.push(ElleAnomaly {
                            kind: "DUPLICATE_ELEMENT".into(),
                            detail: format!(
                                "txn {} read duplicate value {} in key `{}`: {:?}",
                                t.id, v, key, values
                            ),
                            cycle: Vec::new(),
                        });
                    }
                    match writer_of.get(&(key.clone(), v)) {
                        None => anomalies.push(ElleAnomaly {
                            kind: "G1a_UNKNOWN_READ".into(),
                            detail: format!(
                                "txn {} read unwritten value {} on key `{}`",
                                t.id, v, key
                            ),
                            cycle: Vec::new(),
                        }),
                        Some(&(w_txn, false)) => anomalies.push(ElleAnomaly {
                            kind: "G1a_ABORTED_READ".into(),
                            detail: format!(
                                "txn {} read value {} from aborted txn {} on key `{}`",
                                t.id, v, w_txn, key
                            ),
                            cycle: Vec::new(),
                        }),
                        Some(&(w_txn, true)) => {
                            if w_txn != t.id && first {
                                seen_by_writer.entry(w_txn).or_default().push(v);
                            }
                        }
                    }
                }
                for (w_txn, seen) in seen_by_writer {
                    if let Some(ws) = txn_key_writes.get(&(w_txn, key.clone())) {
                        if seen != *ws {
                            let all_present =
                                seen.len() == ws.len() && ws.iter().all(|w| seen.contains(w));
                            let (kind, detail) = if all_present {
                                (
                                    "INTERNAL_WRITE_ORDER",
                                    format!(
                                        "txn {} observed writes from txn {} on key `{}` out of order: saw {:?}, expected {:?}",
                                        t.id, w_txn, key, seen, ws
                                    ),
                                )
                            } else {
                                (
                                    "G1b_INTERMEDIATE_READ",
                                    format!(
                                        "txn {} observed partial writes {:?} from txn {} (expected {:?}) on key `{}`",
                                        t.id, seen, w_txn, ws, key
                                    ),
                                )
                            };
                            anomalies.push(ElleAnomaly {
                                kind: kind.into(),
                                detail,
                                cycle: Vec::new(),
                            });
                        }
                    }
                }
                lists_by_key
                    .entry(key.clone())
                    .or_default()
                    .push((t.id, values.clone()));
            }
        }
    }

    // 3. Reconstruct total order per key (verify all observed lists are prefixes of one maximal list).
    // Incompatible branches (e.g. [1, 2] and [1, 3]) indicate G0 / dirty write / lost update!
    let mut edges: BTreeMap<usize, Vec<(usize, DepKind)>> = BTreeMap::new();
    let mut add_edge = |from: usize, to: usize, kind: DepKind| {
        if from == to {
            return;
        }
        let entry = edges.entry(from).or_default();
        if !entry.contains(&(to, kind)) {
            entry.push((to, kind));
        }
    };

    for (key, obs) in &lists_by_key {
        // Sort by length ascending; check prefix compatibility.
        let mut sorted: Vec<&(usize, Vec<i64>)> = obs.iter().collect();
        sorted.sort_by_key(|(_, list)| list.len());

        // Check pairwise prefix consistency against the longest list(s).
        let mut maximal: Vec<i64> = Vec::new();
        let mut divergent = false;
        for (reader_id, list) in &sorted {
            let common = maximal.len().min(list.len());
            if maximal[..common] != list[..common] {
                anomalies.push(ElleAnomaly {
                    kind: "G0_OR_LOST_UPDATE_DIVERGENT_LIST".into(),
                    detail: format!(
                        "key `{key}` has incompatible list prefixes: {:?} vs {:?} (observed by txn {reader_id})",
                        maximal, list
                    ),
                    cycle: Vec::new(),
                });
                divergent = true;
            } else if list.len() > maximal.len() {
                maximal = list.clone();
            }
        }
        if divergent {
            continue;
        }

        // Infer ww edges along `maximal`.
        for pair in maximal.windows(2) {
            let Some(&(t1, true)) = writer_of.get(&(key.clone(), pair[0])) else {
                continue;
            };
            let Some(&(t2, true)) = writer_of.get(&(key.clone(), pair[1])) else {
                continue;
            };
            add_edge(t1, t2, DepKind::Ww);
        }

        // Every observed list is a prefix of the order, so a committed
        // append that nobody observed comes after all of `maximal`. The
        // order among several of those is unknown.
        let unobserved: Vec<usize> = txns
            .iter()
            .filter(|t| t.committed)
            .flat_map(|t| t.ops.iter().map(move |op| (t.id, op)))
            .filter_map(|(id, op)| match op {
                ListOp::Append { key: k, value } if k == key && !maximal.contains(value) => {
                    Some(id)
                }
                _ => None,
            })
            .collect();
        if let Some(&(last_writer, true)) = maximal
            .last()
            .and_then(|last| writer_of.get(&(key.clone(), *last)))
        {
            for &writer in &unobserved {
                add_edge(last_writer, writer, DepKind::Ww);
            }
        }

        // Lost update: two transactions read the same version and both
        // replaced it. The edges show this only where one of the appends
        // was observed afterwards.
        let mut updated: BTreeSet<usize> = BTreeSet::new();
        for (reader_id, list) in &sorted {
            if list.len() == maximal.len() {
                for &writer in &unobserved {
                    add_edge(*reader_id, writer, DepKind::Rw);
                }
                if unobserved.contains(reader_id) {
                    updated.insert(*reader_id);
                }
            }
        }
        if level >= IsolationLevel::SnapshotIsolation && updated.len() > 1 {
            anomalies.push(ElleAnomaly {
                kind: "P4_LOST_UPDATE".into(),
                detail: format!(
                    "txns {:?} read the same version {maximal:?} of key `{key}` and all appended to it",
                    updated
                ),
                cycle: Vec::new(),
            });
        }

        // Infer wr and rw edges for every read of `key`.
        for (reader_id, list) in &sorted {
            if let Some(&last_val) = list.last() {
                if let Some(&(writer_id, true)) = writer_of.get(&(key.clone(), last_val)) {
                    add_edge(writer_id, *reader_id, DepKind::Wr);
                }
            }
            // Next element in `maximal` after `list` was NOT observed by `reader_id` -> rw edge!
            if let Some(&next_val) = maximal.get(list.len()) {
                if let Some(&(next_writer, true)) = writer_of.get(&(key.clone(), next_val)) {
                    add_edge(*reader_id, next_writer, DepKind::Rw);
                }
            }
        }
    }

    // 4. Check cycles according to Adya's hierarchy.
    // G0: cycle in ww only.
    if let Some(cyc) = find_cycle(&edges, |k| k == DepKind::Ww) {
        anomalies.push(ElleAnomaly {
            kind: "G0_DIRTY_WRITE".into(),
            detail: format!("ww cycle of length {}", cyc.len()),
            cycle: cyc,
        });
    }
    // G1c: cycle in ww U wr.
    if let Some(cyc) = find_cycle(&edges, |k| matches!(k, DepKind::Ww | DepKind::Wr)) {
        anomalies.push(ElleAnomaly {
            kind: "G1c_CIRCULAR_INFO_FLOW".into(),
            detail: format!("ww/wr cycle of length {}", cyc.len()),
            cycle: cyc,
        });
    }
    if level >= IsolationLevel::SnapshotIsolation {
        // G-single has one rw edge. A cycle with several, none adjacent, is
        // just as impossible under snapshot isolation: the long fork, where
        // two readers see two writes in opposite orders.
        if let Some(cyc) = find_si_cycle(&edges) {
            let rw = cyc.iter().filter(|(_, k, _)| *k == DepKind::Rw).count();
            let kind = if rw == 1 {
                "G_SINGLE_SI_VIOLATION"
            } else {
                "G_NONADJACENT_SI_VIOLATION"
            };
            anomalies.push(ElleAnomaly {
                kind: kind.into(),
                detail: format!(
                    "snapshot-isolation cycle ({rw} rw edges, none adjacent) of length {}",
                    cyc.len()
                ),
                cycle: cyc,
            });
        }
    }
    if level >= IsolationLevel::Serializable {
        // G2: any cycle in ww U wr U rw.
        if let Some(cyc) = find_cycle(&edges, |_| true) {
            anomalies.push(ElleAnomaly {
                kind: "G2_WRITE_SKEW".into(),
                detail: format!("serializability cycle (ww/wr/rw) of length {}", cyc.len()),
                cycle: cyc,
            });
        }
    }

    anomalies
}

fn find_cycle(
    edges: &BTreeMap<usize, Vec<(usize, DepKind)>>,
    allow: impl Fn(DepKind) -> bool,
) -> Option<Vec<(usize, DepKind, usize)>> {
    // BFS from each node to find a shortest directed cycle (clean minimal witness).
    let mut nodes: BTreeSet<usize> = BTreeSet::new();
    for (&u, outs) in edges {
        nodes.insert(u);
        for &(v, k) in outs {
            if allow(k) {
                nodes.insert(v);
            }
        }
    }
    for start in nodes {
        let mut parent: BTreeMap<usize, (usize, DepKind)> = BTreeMap::new();
        let mut q = VecDeque::new();
        if let Some(outs) = edges.get(&start) {
            for &(v, k) in outs {
                if !allow(k) {
                    continue;
                }
                if v == start {
                    return Some(vec![(start, k, start)]);
                }
                if let std::collections::btree_map::Entry::Vacant(e) = parent.entry(v) {
                    e.insert((start, k));
                    q.push_back(v);
                }
            }
        }
        while let Some(u) = q.pop_front() {
            let Some(outs) = edges.get(&u) else {
                continue;
            };
            for &(v, k) in outs {
                if !allow(k) {
                    continue;
                }
                if v == start {
                    let mut cyc = vec![(u, k, start)];
                    let mut cur = u;
                    while cur != start {
                        let (p, pk) = parent[&cur];
                        cyc.push((p, pk, cur));
                        cur = p;
                    }
                    cyc.reverse();
                    return Some(cyc);
                }
                if let std::collections::btree_map::Entry::Vacant(e) = parent.entry(v) {
                    e.insert((u, k));
                    q.push_back(v);
                }
            }
        }
    }
    None
}

/// Find a cycle snapshot isolation forbids: one where no two `Rw` edges are
/// adjacent. The search starts from each `Rw` edge and never follows one
/// `Rw` edge with another, including where the cycle closes.
fn find_si_cycle(
    edges: &BTreeMap<usize, Vec<(usize, DepKind)>>,
) -> Option<Vec<(usize, DepKind, usize)>> {
    for (&u, outs) in edges {
        for &(v, k) in outs {
            if k != DepKind::Rw {
                continue;
            }
            // Nodes are visited once per whether they were entered by `Rw`.
            let start = (v, true);
            let mut parent: BTreeMap<(usize, bool), ((usize, bool), DepKind)> = BTreeMap::new();
            let mut q = VecDeque::from([start]);
            while let Some(cur) = q.pop_front() {
                for &(nxt, nk) in edges.get(&cur.0).into_iter().flatten() {
                    let rw = nk == DepKind::Rw;
                    if rw && cur.1 {
                        continue;
                    }
                    if nxt == u && !rw {
                        let mut cyc = vec![(cur.0, nk, u)];
                        let mut back = cur;
                        while back != start {
                            let (p, pk) = parent[&back];
                            cyc.push((p.0, pk, back.0));
                            back = p;
                        }
                        cyc.push((u, DepKind::Rw, v));
                        cyc.reverse();
                        return Some(cyc);
                    }
                    let next = (nxt, rw);
                    if next != start && !parent.contains_key(&next) {
                        parent.insert(next, (cur, nk));
                        q.push_back(next);
                    }
                }
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn elle_decides_an_unknown_commit_by_what_was_observed() {
        let txns: Vec<Txn> = serde_json::from_str(
            r#"[
                {"id": 1, "committed": true, "indeterminate": true, "ops": [{"op": "append", "key": "x", "value": 1}]},
                {"id": 2, "committed": true, "ops": [{"op": "read", "key": "x", "values": [1]}]},
                {"id": 3, "committed": true, "indeterminate": true, "ops": [{"op": "read", "key": "x", "values": []}, {"op": "append", "key": "y", "value": 2}]}
            ]"#,
        )
        .unwrap();
        assert!(check_list_append(&txns, IsolationLevel::Serializable).is_empty());

        // Observed, so it committed, and its own stale read counts.
        let txns: Vec<Txn> = serde_json::from_str(
            r#"[
                {"id": 1, "committed": true, "ops": [{"op": "append", "key": "x", "value": 1}, {"op": "append", "key": "y", "value": 2}]},
                {"id": 2, "committed": true, "indeterminate": true, "ops": [{"op": "read", "key": "x", "values": [1]}, {"op": "read", "key": "y", "values": []}, {"op": "append", "key": "z", "value": 3}]},
                {"id": 3, "committed": true, "ops": [{"op": "read", "key": "z", "values": [3]}, {"op": "read", "key": "y", "values": [2]}]}
            ]"#,
        )
        .unwrap();
        let found = check_list_append(&txns, IsolationLevel::Serializable);
        assert!(
            found.iter().any(|a| a.kind == "G_SINGLE_SI_VIOLATION"),
            "{found:?}"
        );
        assert!(check_list_append(&txns[..2], IsolationLevel::Serializable).is_empty());
        assert!(nothing_checked(&txns[1..2]).is_some());
    }

    #[test]
    fn elle_reports_a_transaction_that_misses_its_own_append() {
        let txns: Vec<Txn> = serde_json::from_str(
            r#"[
                {"id": 1, "committed": true, "ops": [{"op": "append", "key": "x", "value": 1}, {"op": "read", "key": "x", "values": []}]},
                {"id": 2, "committed": true, "ops": [{"op": "read", "key": "x", "values": [1]}]}
            ]"#,
        )
        .unwrap();
        let found = check_list_append(&txns, IsolationLevel::ReadCommitted);
        assert!(
            found.iter().any(|a| a.kind == "INTERNAL_OWN_WRITES"),
            "{found:?}"
        );

        let txns: Vec<Txn> = serde_json::from_str(
            r#"[
                {"id": 1, "committed": true, "ops": [{"op": "read", "key": "x", "values": []}, {"op": "append", "key": "x", "value": 1}, {"op": "read", "key": "x", "values": [1]}, {"op": "append", "key": "x", "value": 2}, {"op": "read", "key": "x", "values": [1, 2]}]},
                {"id": 2, "committed": true, "ops": [{"op": "read", "key": "x", "values": [1, 2]}, {"op": "append", "key": "x", "value": 3}, {"op": "read", "key": "x", "values": [1, 2, 3]}]}
            ]"#,
        )
        .unwrap();
        assert!(check_list_append(&txns, IsolationLevel::Serializable).is_empty());
    }

    #[test]
    fn elle_says_when_a_history_carries_no_evidence() {
        use nothing_checked;
        assert!(nothing_checked(&[]).is_some());
        let uncommitted = vec![Txn {
            id: 1,
            committed: false,
            indeterminate: false,
            ops: vec![ListOp::Read {
                key: "x".into(),
                values: vec![],
            }],
        }];
        assert!(nothing_checked(&uncommitted).is_some_and(|d| d.contains("committed")));
        let write_only = vec![Txn {
            id: 1,
            committed: true,
            indeterminate: false,
            ops: vec![ListOp::Append {
                key: "x".into(),
                value: 1,
            }],
        }];
        assert!(nothing_checked(&write_only).is_some_and(|d| d.contains("no reads")));
        assert!(check_list_append(&write_only, IsolationLevel::Serializable).is_empty());
        let with_read = vec![Txn {
            id: 2,
            committed: true,
            indeterminate: false,
            ops: vec![ListOp::Read {
                key: "x".into(),
                values: vec![],
            }],
        }];
        assert_eq!(nothing_checked(&with_read), None);
    }

    /// The lost append is never observed, and says so itself: the order that was
    /// observed has to continue with it.

    #[test]
    fn elle_uses_committed_appends_that_nobody_observed() {
        let txns: Vec<Txn> = serde_json::from_str(
            r#"[
                {"id": 1, "committed": true, "ops": [{"op": "read", "key": "x", "values": []}, {"op": "append", "key": "x", "value": 1}]},
                {"id": 2, "committed": true, "ops": [{"op": "read", "key": "x", "values": []}, {"op": "append", "key": "x", "value": 2}]},
                {"id": 3, "committed": true, "ops": [{"op": "read", "key": "x", "values": [2]}]}
            ]"#,
        )
        .unwrap();
        for level in [
            IsolationLevel::SnapshotIsolation,
            IsolationLevel::Serializable,
        ] {
            let found = check_list_append(&txns, level);
            let cycle = found
                .iter()
                .find(|a| a.kind == "G_SINGLE_SI_VIOLATION")
                .map(|a| a.cycle.iter().map(|e| (e.0, e.2)).collect::<Vec<_>>());
            assert_eq!(cycle, Some(vec![(1, 2), (2, 1)]), "{found:?}");
        }
        assert!(check_list_append(&txns, IsolationLevel::ReadCommitted).is_empty());

        // Without the last read neither append is ordered, but both replaced
        // the same version.
        let found = check_list_append(&txns[..2], IsolationLevel::SnapshotIsolation);
        assert!(
            found.iter().any(|a| a.kind == "P4_LOST_UPDATE"),
            "{found:?}"
        );

        // Write skew that nothing reads afterwards.
        let txns: Vec<Txn> = serde_json::from_str(
            r#"[
                {"id": 1, "committed": true, "ops": [{"op": "read", "key": "x", "values": []}, {"op": "append", "key": "y", "value": 1}]},
                {"id": 2, "committed": true, "ops": [{"op": "read", "key": "y", "values": []}, {"op": "append", "key": "x", "value": 2}]}
            ]"#,
        )
        .unwrap();
        assert!(check_list_append(&txns, IsolationLevel::SnapshotIsolation).is_empty());
        let found = check_list_append(&txns, IsolationLevel::Serializable);
        assert!(found.iter().any(|a| a.kind == "G2_WRITE_SKEW"), "{found:?}");
    }

    #[test]
    fn elle_detects_write_skew_g2_and_allows_under_snapshot_isolation() {
        // Classic write skew on two keys x, y:
        // T1: R(x)=[], A(y, 1)
        // T2: R(y)=[], A(x, 2)
        // T3: R(x)=[2], R(y)=[1]
        // Produces T1 --rw--> T2 --rw--> T1 (G2 write skew, NOT G-single).
        let txns = vec![
            Txn {
                id: 1,
                committed: true,
                indeterminate: false,
                ops: vec![
                    ListOp::Read {
                        key: "x".into(),
                        values: vec![],
                    },
                    ListOp::Append {
                        key: "y".into(),
                        value: 1,
                    },
                ],
            },
            Txn {
                id: 2,
                committed: true,
                indeterminate: false,
                ops: vec![
                    ListOp::Read {
                        key: "y".into(),
                        values: vec![],
                    },
                    ListOp::Append {
                        key: "x".into(),
                        value: 2,
                    },
                ],
            },
            Txn {
                id: 3,
                committed: true,
                indeterminate: false,
                ops: vec![
                    ListOp::Read {
                        key: "x".into(),
                        values: vec![2],
                    },
                    ListOp::Read {
                        key: "y".into(),
                        values: vec![1],
                    },
                ],
            },
        ];
        assert!(check_list_append(&txns, IsolationLevel::SnapshotIsolation).is_empty());
        let g2 = check_list_append(&txns, IsolationLevel::Serializable);
        assert!(g2.iter().any(|a| a.kind == "G2_WRITE_SKEW"));
    }

    #[test]
    fn elle_reports_a_long_fork_under_snapshot_isolation() {
        // Two readers see two independent writes in opposite orders, so neither
        // order of the writers' commits explains both snapshots.
        let txns: Vec<Txn> = serde_json::from_str(
            r#"[
                {"id": 1, "committed": true, "ops": [{"op": "append", "key": "x", "value": 1}]},
                {"id": 2, "committed": true, "ops": [{"op": "append", "key": "y", "value": 2}]},
                {"id": 3, "committed": true, "ops": [{"op": "read", "key": "x", "values": [1]}, {"op": "read", "key": "y", "values": []}]},
                {"id": 4, "committed": true, "ops": [{"op": "read", "key": "x", "values": []}, {"op": "read", "key": "y", "values": [2]}]},
                {"id": 5, "committed": true, "ops": [{"op": "read", "key": "x", "values": [1]}, {"op": "read", "key": "y", "values": [2]}]}
            ]"#,
        )
        .unwrap();
        let found = check_list_append(&txns, IsolationLevel::SnapshotIsolation);
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].kind, "G_NONADJACENT_SI_VIOLATION");
        assert_eq!(found[0].cycle.len(), 4);
        assert!(check_list_append(&txns, IsolationLevel::ReadCommitted).is_empty());
    }

    #[test]
    fn elle_detects_g_single_lost_update_and_aborted_read() {
        // G-single: T1 writes x=1, T2 reads x=[1] and writes y=2, T1 reads y=[] -> T1 --wr--> T2, T1 --rw--> T2?
        // Better: T1 reads x=[] and appends x=1; T2 appends x=2; T1 observes x=[] (T1 --rw--> T2)
        // while final list is [2, 1] (T2 --ww--> T1) => cycle T1 --rw--> T2 --ww--> T1 (G-single / P4)!
        let txns = vec![
            Txn {
                id: 1,
                committed: true,
                indeterminate: false,
                ops: vec![
                    ListOp::Read {
                        key: "x".into(),
                        values: vec![],
                    },
                    ListOp::Append {
                        key: "x".into(),
                        value: 1,
                    },
                ],
            },
            Txn {
                id: 2,
                committed: true,
                indeterminate: false,
                ops: vec![ListOp::Append {
                    key: "x".into(),
                    value: 2,
                }],
            },
            Txn {
                id: 3,
                committed: true,
                indeterminate: false,
                ops: vec![ListOp::Read {
                    key: "x".into(),
                    values: vec![2, 1],
                }],
            },
        ];
        let si = check_list_append(&txns, IsolationLevel::SnapshotIsolation);
        assert!(si.iter().any(|a| a.kind == "G_SINGLE_SI_VIOLATION"));
    }

    #[test]
    fn elle_reports_reordered_or_partial_writes_from_another_transaction() {
        let reordered = vec![
            Txn {
                id: 1,
                committed: true,
                indeterminate: false,
                ops: vec![
                    ListOp::Append {
                        key: "z".into(),
                        value: 1,
                    },
                    ListOp::Append {
                        key: "z".into(),
                        value: 2,
                    },
                ],
            },
            Txn {
                id: 2,
                committed: true,
                indeterminate: false,
                ops: vec![ListOp::Read {
                    key: "z".into(),
                    values: vec![2, 1],
                }],
            },
        ];
        for level in [
            IsolationLevel::ReadCommitted,
            IsolationLevel::SnapshotIsolation,
            IsolationLevel::Serializable,
        ] {
            let found = check_list_append(&reordered, level);
            assert!(
                found.iter().any(|a| a.kind == "INTERNAL_WRITE_ORDER"),
                "{level:?}: {found:?}"
            );
        }

        // Seeing a later write of T1 without an earlier write violates ReadCommitted too.
        for observed in [vec![2], vec![1, 3]] {
            let txns = vec![
                Txn {
                    id: 1,
                    committed: true,
                    indeterminate: false,
                    ops: vec![
                        ListOp::Append {
                            key: "x".into(),
                            value: 1,
                        },
                        ListOp::Append {
                            key: "x".into(),
                            value: 2,
                        },
                        ListOp::Append {
                            key: "x".into(),
                            value: 3,
                        },
                    ],
                },
                Txn {
                    id: 2,
                    committed: true,
                    indeterminate: false,
                    ops: vec![ListOp::Read {
                        key: "x".into(),
                        values: observed.clone(),
                    }],
                },
            ];
            let found = check_list_append(&txns, IsolationLevel::ReadCommitted);
            assert!(
                found.iter().any(|a| a.kind == "G1b_INTERMEDIATE_READ"),
                "{observed:?}: {found:?}"
            );
        }
    }
}
