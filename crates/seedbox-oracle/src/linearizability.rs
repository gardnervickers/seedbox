//! Porcupine-style memoized linearizability checker for atomic registers
//! (`Read`, `Write`, `Cas`) with indeterminate (timed-out) write support.
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};

/// Operation kind on a single key's atomic register (initial value `None`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum RegOp {
    Read {
        observed: Option<String>,
    },
    Write {
        value: String,
        /// True if the write returned an ambiguous timeout/disconnect error
        /// (so it may or may not have taken effect at any time `>= call_ns`).
        #[serde(default)]
        indeterminate: bool,
    },
    Cas {
        expected: Option<String>,
        new_value: String,
        succeeded: bool,
        #[serde(default)]
        indeterminate: bool,
    },
}

/// One invoked-and-returned client operation on `key`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoryOp {
    pub id: usize,
    pub client: usize,
    pub key: String,
    pub call_ns: u64,
    /// Return timestamp. For indeterminate operations that never returned
    /// cleanly, callers may pass `u64::MAX` (or the timeout timestamp; the
    /// checker automatically extends indeterminate ops to `+inf`).
    pub ret_ns: u64,
    pub op: RegOp,
}

/// Detailed witness when a key's history is not linearizable.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LinearizabilityViolation {
    pub key: String,
    pub detail: String,
    pub op_count: usize,
}

/// What a linearizability check concluded.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Verdict {
    /// Every key admits a valid linearization.
    Linearizable {
        keys: usize,
        /// Operations that had to be placed. Indeterminate operations are
        /// optional, so they are not evidence of anything.
        definite_ops: usize,
    },
    /// A key admits none; names the first such key.
    Violation(LinearizabilityViolation),
    /// The check reached no conclusion: there was nothing to check, or the
    /// search gave up before exhausting the possibilities. Not a pass.
    Indeterminate { detail: String },
}

/// Check linearizability independently for every key present in `history`.
///
/// A history with no operations, or none whose outcome is known, yields
/// [`Verdict::Indeterminate`]: an oracle that died before writing its
/// history must not be indistinguishable from a clean run. A key whose
/// search exhausts its state budget is indeterminate too, but only for the
/// whole history if no other key holds a definite violation.
///
/// What makes a history costly is how many operations on one key overlap, not
/// how long it is. A search that reaches its limits reports the key
/// indeterminate, never as a violation.
pub fn check_history(history: &[HistoryOp]) -> Verdict {
    check_within(history, LIMITS)
}

/// [`check_history`], within `limits` per key.
fn check_within(history: &[HistoryOp], limits: Limits) -> Verdict {
    if history.is_empty() {
        return Verdict::Indeterminate {
            detail: "history contains no operations".to_owned(),
        };
    }
    let definite_ops = history
        .iter()
        .filter(|op| !is_indeterminate(&op.op))
        .count();
    if definite_ops == 0 {
        return Verdict::Indeterminate {
            detail: format!(
                "all {} operations are indeterminate, so every register value linearizes them",
                history.len()
            ),
        };
    }
    let mut by_key: BTreeMap<&str, Vec<&HistoryOp>> = BTreeMap::new();
    for op in history {
        by_key.entry(op.key.as_str()).or_default().push(op);
    }
    let keys = by_key.len();
    // A key whose search ran out of states proves nothing, so it must not
    // stop the checker: a definite violation on any other key is on its own
    // sufficient evidence against the history. Keep the first indeterminate
    // result and keep going.
    let mut undecided: Option<Verdict> = None;
    for (key, mut ops) in by_key {
        // Sort by (call_ns, ret_ns, id) for deterministic traversal.
        ops.sort_by_key(|o| (o.call_ns, o.ret_ns, o.id));
        match check_single_key(key, &ops, limits) {
            Verdict::Linearizable { .. } => {}
            violation @ Verdict::Violation(_) => return violation,
            other => undecided = undecided.or(Some(other)),
        }
    }
    undecided.unwrap_or(Verdict::Linearizable { keys, definite_ops })
}

fn is_indeterminate(op: &RegOp) -> bool {
    match op {
        RegOp::Read { .. } => false,
        RegOp::Write { indeterminate, .. } | RegOp::Cas { indeterminate, .. } => *indeterminate,
    }
}

/// What one key's search may use before it gives up. The defaults keep it
/// under about 400 MiB, so an oracle can run it in a small guest.
#[derive(Clone, Copy)]
struct Limits {
    /// Bytes held by remembered positions and pending choices, estimated high.
    bytes: usize,
    /// Positions compared, which bounds time.
    comparisons: usize,
}

const LIMITS: Limits = Limits {
    bytes: 300 << 20,
    comparisons: 200_000_000,
};

/// A register value: 0 is the initial, absent one.
type Value = usize;

#[derive(Clone, Copy)]
enum Step {
    Read(Value),
    Write(Value),
    /// A compare-and-set that applied, or whose outcome is unknown.
    Swap(Value, Value),
    /// A compare-and-set that found some other value.
    Mismatch(Value),
}

impl Step {
    /// The register after this step on `state`, or `None` if it cannot run there.
    fn run(self, state: Value) -> Option<Value> {
        match self {
            Step::Read(seen) => (seen == state).then_some(state),
            Step::Write(value) => Some(value),
            Step::Swap(expected, value) => (expected == state).then_some(value),
            Step::Mismatch(expected) => (expected != state).then_some(state),
        }
    }

    /// Whether this step leaves the register as it is wherever it runs.
    fn only_observes(self) -> bool {
        match self {
            Step::Read(_) | Step::Mismatch(_) => true,
            Step::Swap(expected, value) => expected == value,
            Step::Write(_) => false,
        }
    }

    /// The value the register must hold for this step to run, if one.
    fn needs(self) -> Option<Value> {
        match self {
            Step::Read(value) | Step::Swap(value, _) => Some(value),
            Step::Write(_) | Step::Mismatch(_) => None,
        }
    }
}

struct Op {
    call_ns: u64,
    ret_ns: u64,
    step: Step,
}

/// A set of operation indices.
#[derive(Clone, PartialEq, Eq, Hash)]
struct Bits(Vec<u64>);

impl Bits {
    fn new(len: usize) -> Self {
        Self(vec![0; len.div_ceil(64)])
    }
    fn has(&self, i: usize) -> bool {
        self.0[i / 64] & (1 << (i % 64)) != 0
    }
    fn flip(&mut self, i: usize) {
        self.0[i / 64] ^= 1 << (i % 64);
    }
    fn within(&self, other: &Self) -> bool {
        self.0.iter().zip(&other.0).all(|(a, b)| a & !b == 0)
    }
}

/// An operation placed in the order: one whose outcome is known, or not.
#[derive(Clone, Copy)]
enum Placed {
    Known(usize),
    Unknown(usize),
}

/// Wing and Gong's search for one key, with memoized positions. Three rules
/// keep unknown outcomes from multiplying it, none of which can miss an order:
///
/// - A known operation that may come next and can never change the register
///   comes next. Moving it forward disturbs nothing. A write of the value the
///   register already holds does not qualify: a later one may need it.
/// - An unknown operation is placed only where some remaining operation needs
///   its value, or a mismatched compare-and-set needs the current one gone.
///   Anywhere else, the order without it is as good.
/// - A position is abandoned if the same known operations and register were
///   reached before with no unknown operation this one still has.
struct Search<'a> {
    known: &'a [Op],
    unknown: &'a [Op],
    placed: Bits,
    used: Bits,
    /// Known operations before this one are all placed.
    first: usize,
    left: usize,
    state: Value,
    order: Vec<Placed>,
    /// Per value, remaining operations that need the register to hold it.
    needed: Vec<usize>,
    /// Per value, remaining mismatches that need it to hold another.
    unwanted: Vec<usize>,
    /// Per known position and register, the smallest unknown sets that led there.
    seen: HashMap<(usize, Vec<u64>, Value), Vec<Bits>>,
    /// Distinct positions entered.
    explored: usize,
    /// What [`Limits`] bounds.
    bytes: usize,
    comparisons: usize,
}

/// A choice point: the length of the order and the register when it was
/// reached, and the operations still to try there.
struct Choice {
    depth: usize,
    state: Value,
    next: Vec<Placed>,
}

impl Choice {
    fn bytes(&self) -> usize {
        2 * size_of::<Self>() + self.next.capacity() * size_of::<Placed>()
    }
}

/// What a remembered position takes beyond its bits, with the table's spare
/// room and the allocations' own.
const POSITION_BYTES: usize = 320;

impl Search<'_> {
    fn op(&self, placed: Placed) -> Step {
        match placed {
            Placed::Known(i) => self.known[i].step,
            Placed::Unknown(i) => self.unknown[i].step,
        }
    }

    fn count(&mut self, step: Step, remaining: bool) {
        let change = |count: &mut usize| *count = if remaining { *count + 1 } else { *count - 1 };
        if let Some(value) = step.needs() {
            change(&mut self.needed[value]);
        }
        if let Step::Mismatch(value) = step {
            change(&mut self.unwanted[value]);
        }
    }

    fn place(&mut self, placed: Placed, state: Value) {
        self.count(self.op(placed), false);
        match placed {
            Placed::Known(i) => {
                self.placed.flip(i);
                self.left -= 1;
                while self.first < self.known.len() && self.placed.has(self.first) {
                    self.first += 1;
                }
            }
            Placed::Unknown(i) => self.used.flip(i),
        }
        self.order.push(placed);
        self.state = state;
    }

    fn undo_to(&mut self, depth: usize, state: Value) {
        for placed in self.order.split_off(depth) {
            self.count(self.op(placed), true);
            match placed {
                Placed::Known(i) => {
                    self.placed.flip(i);
                    self.left += 1;
                    self.first = self.first.min(i);
                }
                Placed::Unknown(i) => self.used.flip(i),
            }
        }
        self.state = state;
    }

    /// The latest time the next operation may have been called: the earliest
    /// return among the known ones left.
    fn deadline(&self) -> u64 {
        let mut deadline = u64::MAX;
        for (i, op) in self.known.iter().enumerate().skip(self.first) {
            if op.call_ns > deadline {
                break;
            }
            if !self.placed.has(i) {
                deadline = deadline.min(op.ret_ns);
            }
        }
        deadline
    }

    /// Place every operation the first rule allows, then list the others that
    /// may come next, best tried first at the end.
    fn choices(&mut self) -> Vec<Placed> {
        loop {
            let deadline = self.deadline();
            let mut next = Vec::new();
            let mut free = None;
            for (i, op) in self.known.iter().enumerate().skip(self.first) {
                if op.call_ns > deadline {
                    break;
                }
                if self.placed.has(i) {
                    continue;
                }
                match op.step.run(self.state) {
                    Some(_) if op.step.only_observes() => {
                        free = Some(i);
                        break;
                    }
                    Some(_) => next.push(Placed::Known(i)),
                    None => {}
                }
            }
            if let Some(i) = free {
                self.place(Placed::Known(i), self.state);
                continue;
            }
            if self.left == 0 {
                return next;
            }
            next.sort_by_key(|placed| match placed {
                Placed::Known(i) => std::cmp::Reverse(self.known[*i].ret_ns),
                Placed::Unknown(_) => unreachable!("only known operations so far"),
            });
            let unknown = self
                .unknown
                .iter()
                .enumerate()
                .take_while(|(_, op)| op.call_ns <= deadline);
            let useful = unknown.filter(|(i, op)| {
                !self.used.has(*i)
                    && op.step.run(self.state).is_some_and(|state| {
                        state != self.state
                            && (self.needed[state] > 0 || self.unwanted[self.state] > 0)
                    })
            });
            next.splice(0..0, useful.map(|(i, _)| Placed::Unknown(i)));
            return next;
        }
    }

    /// Whether this position is new, by the third rule; remembers it if so.
    fn enter(&mut self) -> bool {
        // Every known operation before `first` is placed, and none is far past it.
        let mut window = &self.placed.0[self.first / 64..];
        while let [rest @ .., 0] = window {
            window = rest;
        }
        let words = window.len() + self.used.0.len();
        let bytes = POSITION_BYTES + words * size_of::<u64>();
        let sets = self
            .seen
            .entry((self.first, window.to_vec(), self.state))
            .or_default();
        self.comparisons += 1 + sets.len();
        if sets.iter().any(|set| set.within(&self.used)) {
            return false;
        }
        let before = sets.len();
        sets.retain(|set| !self.used.within(set));
        self.bytes -= (before - sets.len()) * bytes;
        sets.push(self.used.clone());
        self.bytes += bytes;
        self.explored += 1;
        true
    }

    /// `Some(true)` if an order exists, `None` if the search gave up.
    fn run(&mut self, limits: Limits) -> Option<bool> {
        let mut stack: Vec<Choice> = Vec::new();
        loop {
            let next = self.choices();
            if self.left == 0 {
                return Some(true);
            }
            if self.enter() {
                let choice = Choice {
                    depth: self.order.len(),
                    state: self.state,
                    next,
                };
                self.bytes += choice.bytes();
                stack.push(choice);
            }
            if self.bytes >= limits.bytes || self.comparisons >= limits.comparisons {
                return None;
            }
            loop {
                let Some(choice) = stack.last_mut() else {
                    return Some(false);
                };
                let (depth, state) = (choice.depth, choice.state);
                if let Some(placed) = choice.next.pop() {
                    self.undo_to(depth, state);
                    let state = self.op(placed).run(state).expect("listed as runnable");
                    self.place(placed, state);
                    break;
                }
                self.bytes -= choice.bytes();
                stack.pop();
            }
        }
    }
}

/// `ops` are one key's operations in order of invocation.
fn check_single_key<'a>(key: &str, ops: &[&'a HistoryOp], limits: Limits) -> Verdict {
    let mut values: BTreeMap<&'a str, Value> = BTreeMap::new();
    let mut id = |value: Option<&'a String>| {
        value.map_or(0, |value| {
            let next = values.len() + 1;
            *values.entry(value).or_insert(next)
        })
    };
    let (mut known, mut unknown) = (Vec::new(), Vec::new());
    for op in ops {
        let indeterminate = is_indeterminate(&op.op);
        let step = match &op.op {
            RegOp::Read { observed } => Step::Read(id(observed.as_ref())),
            RegOp::Write { value, .. } => Step::Write(id(Some(value))),
            RegOp::Cas {
                expected,
                new_value,
                succeeded,
                ..
            } => {
                let (expected, new_value) = (id(expected.as_ref()), id(Some(new_value)));
                if indeterminate || *succeeded {
                    Step::Swap(expected, new_value)
                } else {
                    Step::Mismatch(expected)
                }
            }
        };
        let side = if indeterminate {
            &mut unknown
        } else {
            &mut known
        };
        side.push(Op {
            call_ns: op.call_ns,
            ret_ns: op.ret_ns,
            step,
        });
    }
    let mut search = Search {
        known: &known,
        unknown: &unknown,
        placed: Bits::new(known.len() + 1),
        used: Bits::new(unknown.len()),
        first: 0,
        left: known.len(),
        state: 0,
        order: Vec::new(),
        needed: vec![0; values.len() + 1],
        unwanted: vec![0; values.len() + 1],
        seen: HashMap::new(),
        explored: 0,
        bytes: 0,
        comparisons: 0,
    };
    for op in known.iter().chain(&unknown) {
        search.count(op.step, true);
    }
    let n = ops.len();
    match search.run(limits) {
        Some(true) => Verdict::Linearizable {
            keys: 1,
            definite_ops: known.len(),
        },
        // Giving up proves nothing: the remaining orders were never tried.
        None => Verdict::Indeterminate {
            detail: format!(
                "search budget exhausted on key `{key}` ({n} ops) \
                 before a linearization was found or ruled out"
            ),
        },
        Some(false) => Verdict::Violation(LinearizabilityViolation {
            key: key.to_owned(),
            detail: format!(
                "non-linearizable register history on key `{key}` ({n} ops, explored {} states)",
                search.explored
            ),
            op_count: n,
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn linearizability_accepts_concurrent_and_indeterminate_histories() {
        // W(1) [0..10], concurrent R(1) [2..8], indeterminate W(2) [5..MAX] that took effect,
        // later R(2) [12..15], and an indeterminate W(3) [14..MAX] that never took effect.
        let hist = vec![
            HistoryOp {
                id: 1,
                client: 1,
                key: "k".into(),
                call_ns: 0,
                ret_ns: 10,
                op: RegOp::Write {
                    value: "1".into(),
                    indeterminate: false,
                },
            },
            HistoryOp {
                id: 2,
                client: 2,
                key: "k".into(),
                call_ns: 2,
                ret_ns: 8,
                op: RegOp::Read {
                    observed: Some("1".into()),
                },
            },
            HistoryOp {
                id: 3,
                client: 1,
                key: "k".into(),
                call_ns: 5,
                ret_ns: u64::MAX,
                op: RegOp::Write {
                    value: "2".into(),
                    indeterminate: true,
                },
            },
            HistoryOp {
                id: 4,
                client: 2,
                key: "k".into(),
                call_ns: 12,
                ret_ns: 15,
                op: RegOp::Read {
                    observed: Some("2".into()),
                },
            },
            HistoryOp {
                id: 5,
                client: 3,
                key: "k".into(),
                call_ns: 14,
                ret_ns: u64::MAX,
                op: RegOp::Write {
                    value: "3".into(),
                    indeterminate: true,
                },
            },
        ];
        assert_eq!(
            check_history(&hist),
            Verdict::Linearizable {
                keys: 1,
                // The three definite operations; the indeterminate writes are
                // optional and so are not evidence.
                definite_ops: 3,
            }
        );
    }

    /// A key whose search ran out of states says nothing about the history. A
    /// definite violation on another key says everything, so the checker has to
    /// look at the other keys before giving up.

    #[test]
    fn a_limit_reached_on_a_known_position_still_counts() {
        let op = |id: usize, call_ns, ret_ns, op| HistoryOp {
            id,
            client: id,
            key: "k".into(),
            call_ns,
            ret_ns,
            op,
        };
        let write = RegOp::Write {
            value: "1".into(),
            indeterminate: false,
        };
        let read = RegOp::Read {
            observed: Some("2".into()),
        };
        // The search ends by reaching the position after both writes again, by
        // the other order, which is its sixth comparison.
        let history = [
            op(0, 0, 1, write.clone()),
            op(1, 0, 1, write),
            op(2, 2, 3, read),
        ];
        let within = |comparisons| {
            check_within(
                &history,
                Limits {
                    comparisons,
                    ..LIMITS
                },
            )
        };
        assert!(matches!(within(6), Verdict::Indeterminate { .. }));
        assert!(matches!(within(7), Verdict::Violation(_)));
    }

    #[test]
    fn an_exhausted_key_cannot_hide_a_violation_on_another() {
        let mut ops = Vec::new();
        // Key `a`: concurrent writes of distinct values, with every order to try.
        for id in 0..18 {
            ops.push(HistoryOp {
                id,
                client: id,
                key: "a".into(),
                call_ns: 0,
                ret_ns: 1_000,
                op: RegOp::Write {
                    value: id.to_string(),
                    indeterminate: false,
                },
            });
        }
        // ... and then a read of something nobody wrote.
        ops.push(HistoryOp {
            id: 100,
            client: 1,
            key: "a".into(),
            call_ns: 2_000,
            ret_ns: 3_000,
            op: RegOp::Read {
                observed: Some("99".into()),
            },
        });
        let few = Limits {
            bytes: 1 << 20,
            ..LIMITS
        };
        let exhausted = check_within(&ops, few);
        assert!(
            matches!(exhausted, Verdict::Indeterminate { .. }),
            "expected the budget to run out on key `a`, got {exhausted:?}"
        );

        // Key `b` fails immediately, and sorts after `a`.
        ops.push(HistoryOp {
            id: 200,
            client: 2,
            key: "b".into(),
            call_ns: 0,
            ret_ns: 10,
            op: RegOp::Read {
                observed: Some("7".into()),
            },
        });
        match check_within(&ops, few) {
            Verdict::Violation(v) => assert_eq!(v.key, "b"),
            other => panic!("a definite violation outranks an exhausted search: {other:?}"),
        }
    }

    #[test]
    fn linearizability_rejects_stale_read_after_write_completes() {
        let hist = vec![
            HistoryOp {
                id: 1,
                client: 1,
                key: "k".into(),
                call_ns: 0,
                ret_ns: 10,
                op: RegOp::Write {
                    value: "1".into(),
                    indeterminate: false,
                },
            },
            HistoryOp {
                id: 2,
                client: 1,
                key: "k".into(),
                call_ns: 15,
                ret_ns: 20,
                op: RegOp::Write {
                    value: "2".into(),
                    indeterminate: false,
                },
            },
            // Strictly after W(2) returned, reading "1" is non-linearizable!
            HistoryOp {
                id: 3,
                client: 2,
                key: "k".into(),
                call_ns: 25,
                ret_ns: 30,
                op: RegOp::Read {
                    observed: Some("1".into()),
                },
            },
        ];
        match check_history(&hist) {
            Verdict::Violation(v) => assert_eq!(v.key, "k"),
            other => panic!("expected a violation, got {other:?}"),
        }
    }

    /// A timed-out commit that took effect is not an aborted read, and one that
    /// did not is not evidence of anything.

    #[test]
    fn an_empty_or_wholly_indeterminate_history_checks_nothing() {
        assert!(matches!(check_history(&[]), Verdict::Indeterminate { .. }));
        let hist = vec![
            HistoryOp {
                id: 1,
                client: 1,
                key: "k".into(),
                call_ns: 0,
                ret_ns: u64::MAX,
                op: RegOp::Write {
                    value: "1".into(),
                    indeterminate: true,
                },
            },
            HistoryOp {
                id: 2,
                client: 1,
                key: "k".into(),
                call_ns: 1,
                ret_ns: u64::MAX,
                op: RegOp::Cas {
                    expected: None,
                    new_value: "2".into(),
                    succeeded: false,
                    indeterminate: true,
                },
            },
        ];
        match check_history(&hist) {
            Verdict::Indeterminate { detail } => {
                assert!(detail.contains("indeterminate"), "{detail}")
            }
            other => panic!("expected indeterminate, got {other:?}"),
        }
    }

    #[test]
    fn a_write_of_the_current_value_may_be_needed_later() {
        let write = |value: &str| RegOp::Write {
            value: value.into(),
            indeterminate: false,
        };
        // Both writes of 2 overlap the swap of 2 for 1: one goes before it, and
        // the other after it, to explain the read.
        let ops = [
            (0, 2, write("2")),
            (
                1,
                9,
                RegOp::Cas {
                    expected: Some("2".into()),
                    new_value: "1".into(),
                    succeeded: true,
                    indeterminate: false,
                },
            ),
            (1, 9, write("2")),
            (
                10,
                11,
                RegOp::Read {
                    observed: Some("2".into()),
                },
            ),
        ];
        let history: Vec<_> = (0..)
            .zip(ops)
            .map(|(id, (call_ns, ret_ns, op))| HistoryOp {
                id,
                client: id,
                key: "k".into(),
                call_ns,
                ret_ns,
                op,
            })
            .collect();
        assert!(matches!(
            check_history(&history),
            Verdict::Linearizable { .. }
        ));
    }
}
