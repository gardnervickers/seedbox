//! Purely observational novelty and interesting-event signals.
//!
//! Signals read only committed [`Trace`] records and [`WorldView`] snapshots at
//! Driver barriers; they never alter guest execution, clocks, or scheduling.
use crate::{
    coverage::{Guidance, Pc},
    events::{happenings, What},
    faults::FaultKind,
};
use seedbox_branch::Trace;
use seedbox_driver::driver::{MachineId, WorldView};
use seedbox_machine::machine::Timestamp;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};

/// The length of the bare hex identifier starting at `start`, if one does: a
/// whole word of hex digits, one of them decimal, that has at least four or
/// begins with a decimal one. That covers member and transaction ids, hashes
/// and each group of a UUID, but not words such as `dead` or names such as
/// `node1`. A number and its unit can look the same, as in `512B` or `120d`,
/// so `64B` and `9d` have to count too.
fn bare_hex_len(bytes: &[u8], start: usize) -> Option<usize> {
    if start > 0 && bytes[start - 1].is_ascii_alphanumeric() {
        return None;
    }
    let word = bytes[start..]
        .iter()
        .take_while(|b| b.is_ascii_alphanumeric())
        .count();
    let word_bytes = &bytes[start..start + word];
    ((word >= 4 || bytes[start].is_ascii_digit())
        && word_bytes.iter().all(u8::is_ascii_hexdigit)
        && word_bytes.iter().any(u8::is_ascii_digit))
    .then_some(word)
}

/// Normalize a log line into a stable template by collapsing digits, hex
/// sequences, and whitespace runs so repeated messages with different IDs or
/// timestamps map to the same feature.
pub fn normalize_line(line: &str) -> String {
    let mut out = String::with_capacity(line.len().min(160));
    let mut in_num = false;
    let mut in_space = false;
    let bytes = line.as_bytes();
    let mut i = 0;
    while i < bytes.len() && out.len() < 160 {
        let b = bytes[i];
        // Not inside a word or the end of a number, as in `10x`, `1920x1080`
        // or `r0x1`.
        let hex_prefix = matches!(bytes[i..], [b'0', b'x' | b'X', digit, ..] if digit.is_ascii_hexdigit())
            && !(i > 0 && bytes[i - 1].is_ascii_alphanumeric());
        if hex_prefix {
            if !in_num {
                out.push('#');
                in_num = true;
            }
            in_space = false;
            i += 2;
            while i < bytes.len() && bytes[i].is_ascii_hexdigit() {
                i += 1;
            }
            continue;
        }
        if let Some(len) = bare_hex_len(bytes, i) {
            out.push('#');
            in_num = true;
            in_space = false;
            i += len;
            continue;
        }
        if b.is_ascii_digit() {
            if !in_num {
                out.push('#');
                in_num = true;
            }
            in_space = false;
        } else if b.is_ascii_whitespace() {
            in_num = false;
            if !in_space && !out.is_empty() {
                out.push(' ');
                in_space = true;
            }
        } else if !b.is_ascii() {
            let Some(ch) = line[i..].chars().next() else {
                break;
            };
            if out.len() + ch.len_utf8() > 160 {
                break;
            }
            in_num = false;
            in_space = false;
            out.push(ch);
            i += ch.len_utf8();
            continue;
        } else {
            in_num = false;
            in_space = false;
            out.push(char::from(b).to_ascii_lowercase());
        }
        i += 1;
    }
    out.trim_end().to_owned()
}

fn hash_feature(tag: u8, machine: Option<MachineId>, body: &str) -> u64 {
    let mut h = Sha256::new();
    h.update([tag]);
    match machine {
        Some(id) => h.update((id.index() as u32).to_le_bytes()),
        None => h.update(u32::MAX.to_le_bytes()),
    }
    h.update(body.as_bytes());
    let digest = h.finalize();
    u64::from_le_bytes(digest[..8].try_into().expect("8 digest bytes"))
}

fn hash_pair(a: u64, b: u64) -> u64 {
    let mut h = Sha256::new();
    h.update([6u8]);
    h.update(a.to_le_bytes());
    h.update(b.to_le_bytes());
    let digest = h.finalize();
    u64::from_le_bytes(digest[..8].try_into().expect("8 digest bytes"))
}

/// AFL-style log2 hit-count bucket so repeating an event 1x, 2x, 4x, 8x, ...
/// produces distinct novelty features instead of saturating after the first hit.
fn hit_count_bucket(count: u32) -> u8 {
    match count {
        0 => 0,
        1 => 1,
        2 => 2,
        3 => 3,
        4..=7 => 4,
        8..=15 => 5,
        16..=31 => 6,
        32..=63 => 7,
        _ => 8,
    }
}

fn hash_bucketed(feature: u64, bucket: u8) -> u64 {
    let mut h = Sha256::new();
    h.update([7u8, bucket]);
    h.update(feature.to_le_bytes());
    let digest = h.finalize();
    u64::from_le_bytes(digest[..8].try_into().expect("8 digest bytes"))
}

/// Extract observational feature hashes (raw features, AFL-style log2 hit-count
/// buckets, and 2-gram event transitions) from `trace` starting at `from`.
pub fn extract_features(trace: &Trace, from: usize, view: Option<&WorldView>) -> BTreeSet<u64> {
    let mut features = BTreeSet::new();
    let mut counts: BTreeMap<u64, u32> = BTreeMap::new();
    let mut prev_per_machine: BTreeMap<Option<MachineId>, u64> = BTreeMap::new();

    for happening in happenings(trace, from) {
        let Some((tag, text)) = happening.what.identity() else {
            continue;
        };
        let machine = happening.on();
        let hash = hash_feature(tag, machine, &text);
        features.insert(hash);
        let c = counts.entry(hash).or_insert(0);
        *c = c.saturating_add(1);
        // 2-gram transition sequence per machine captures ordering differences
        // (e.g. restore -> local snapshot vs local snapshot -> restore).
        if let Some(prev) = prev_per_machine.insert(machine, hash) {
            if prev != hash {
                features.insert(hash_pair(prev, hash));
            }
        }
    }
    for (hash, count) in counts {
        let b = hit_count_bucket(count);
        if b >= 2 {
            features.insert(hash_bucketed(hash, b));
        }
    }
    if let Some(view) = view {
        let mut sig = String::new();
        for m in &view.machines {
            sig.push_str(&format!("{}:{:?};", m.id.index(), m.state));
        }
        sig.push_str(&format!("handles={}", view.handles.len()));
        features.insert(hash_feature(4, None, &sig));
    }
    features
}

/// Extract structured `METRIC key=value` numeric gauges from `trace` (IJON-style
/// domain signals emitted by an oracle or instrumented service).
pub fn extract_metrics(trace: &Trace, from: usize) -> BTreeMap<String, i64> {
    let mut peaks: BTreeMap<String, i64> = BTreeMap::new();
    for happening in happenings(trace, from) {
        let What::Said(text) = happening.what else {
            continue;
        };
        let Some((_, rest)) = text.split_once("METRIC ") else {
            continue;
        };
        for tok in rest.split_whitespace() {
            let Some((k, v)) = tok.split_once('=') else {
                continue;
            };
            if let Ok(val) = v.parse::<i64>() {
                let entry = peaks.entry(k.to_owned()).or_insert(val);
                if val > *entry {
                    *entry = val;
                }
            }
        }
    }
    peaks
}

/// Global corpus of observed features, AFL-style wire-protocol edge coverage,
/// and IJON-style metric/footprint watermarks across explored branches.
#[derive(Clone, Debug, Default)]
pub struct Novelty {
    counts: BTreeMap<u64, u32>,
    watermarks: BTreeMap<String, i64>,
    wire_edges: BTreeSet<(u16, u8)>,
    delta_wire_edges: BTreeSet<(u16, u8)>,
    seen_edge_ids: BTreeSet<u16>,
    pcs: BTreeSet<Pc>,
}

/// A score, and what each signal found new whether or not it counted.
#[derive(Clone, Copy, Debug, Default)]
pub struct GuidedScore {
    pub score: NoveltyScore,
    pub log_new: usize,
    pub wire_new: usize,
}

/// Result of scoring a branch's extracted features against [`Novelty`].
#[derive(Clone, Copy, Debug, Default)]
pub struct NoveltyScore {
    /// Number of brand-new features (including new metric watermarks) never seen before.
    pub brand_new: usize,
    /// Rarity-weighted novelty score (higher = more unusual state).
    pub score: f64,
    /// The part of `score` that came from features seen before.
    pub repeated: f64,
    /// Total distinct features in this slice.
    pub total_features: usize,
}

impl Novelty {
    pub fn new() -> Self {
        Self::default()
    }

    /// Number of unique observational features seen across the entire search
    /// (including distinct wire-protocol edges, not application code).
    pub fn unique_features(&self) -> usize {
        self.counts.len() + self.seen_edge_ids.len()
    }

    /// Count this application code as seen, scoring nothing for it.
    pub fn prime_pcs(&mut self, pcs: impl IntoIterator<Item = Pc>) {
        self.pcs.extend(pcs);
    }

    /// Prime wire-protocol edges, branch-delta buckets, and residual footprint
    /// watermarks from an unfaulted baseline run so routine clean-run traffic
    /// does not score as fault novelty on the first probe.
    pub fn prime_wire_footprint(&mut self, fp: &seedbox_driver::driver::WorldFootprint) {
        for &(edge_id, bucket) in &fp.wire_edges {
            self.seen_edge_ids.insert(edge_id);
            self.wire_edges.insert((edge_id, bucket));
            for delta_bucket in 1..=bucket {
                self.delta_wire_edges.insert((edge_id, delta_bucket));
            }
        }
        let dropped = fp.total_dropped.min(i64::MAX as u64) as i64;
        for (name, val) in [
            ("fp:open_conns", fp.open_connections as i64),
            ("fp:in_flight", fp.in_flight_frames as i64),
            ("fp:dropped", dropped),
            ("fp:tx_imbalance_log2", tx_imbalance_log2(fp)),
        ] {
            if val > 0 {
                let entry = self.watermarks.entry(name.to_owned()).or_insert(val);
                if val > *entry {
                    *entry = val;
                }
            }
        }
    }

    /// Number of distinct AFL-style wire-protocol edges observed.
    pub fn unique_wire_edges(&self) -> usize {
        self.seen_edge_ids.len()
    }

    /// Record `features` and return how novel they were.
    pub fn observe(&mut self, features: &BTreeSet<u64>) -> NoveltyScore {
        let mut brand_new = 0usize;
        let mut score = 0.0f64;
        let mut repeated = 0.0f64;
        for &feature in features {
            let entry = self.counts.entry(feature).or_insert(0);
            if *entry == 0 {
                brand_new += 1;
                score += 2.0;
            } else {
                repeated += 1.0 / (1.0 + f64::from(*entry));
            }
            *entry = entry.saturating_add(1);
        }
        NoveltyScore {
            brand_new,
            score: score + repeated,
            repeated,
            total_features: features.len(),
        }
    }

    /// Record `features` together with structured `METRIC k=v` peaks, awarding
    /// strong watermark novelty whenever a branch pushes any metric to a new high.
    pub fn observe_with_metrics(
        &mut self,
        features: &BTreeSet<u64>,
        metrics: &BTreeMap<String, i64>,
    ) -> NoveltyScore {
        self.observe_with_footprint(features, metrics, None)
    }

    /// Record `features`, structured `METRIC k=v` peaks, and an optional
    /// strictly observational [`seedbox_driver::driver::WorldFootprint`]
    /// (AFL-style wire-protocol edge bitmap + post-heal residual footprint
    /// IJON watermarks: open sockets, in-flight frames, drops, peer TX imbalance).
    pub fn observe_with_footprint(
        &mut self,
        features: &BTreeSet<u64>,
        metrics: &BTreeMap<String, i64>,
        footprint: Option<&seedbox_driver::driver::WorldFootprint>,
    ) -> NoveltyScore {
        self.observe_guided(Guidance::LogAndWire, features, metrics, footprint, &[])
            .score
    }

    /// Record every signal and score the ones `guide` uses.
    pub fn observe_guided(
        &mut self,
        guide: Guidance,
        features: &BTreeSet<u64>,
        metrics: &BTreeMap<String, i64>,
        footprint: Option<&seedbox_driver::driver::WorldFootprint>,
        pcs: &[Pc],
    ) -> GuidedScore {
        self.observe_guided_with_parent(guide, features, metrics, footprint, None, pcs)
    }

    /// Record every signal and score the ones `guide` uses.
    ///
    /// When `parent_footprint` is provided, wire-protocol edge coverage,
    /// dropped frames, and per-machine TX imbalance are scored by their branch
    /// delta relative to the parent checkpoint rather than cumulative boot
    /// counts since `t = 0`.
    pub fn observe_guided_with_parent(
        &mut self,
        guide: Guidance,
        features: &BTreeSet<u64>,
        metrics: &BTreeMap<String, i64>,
        footprint: Option<&seedbox_driver::driver::WorldFootprint>,
        parent_footprint: Option<&seedbox_driver::driver::WorldFootprint>,
        pcs: &[Pc],
    ) -> GuidedScore {
        let logs = self.observe(features);
        let mut log_new = logs.brand_new;
        let mut wire_new = 0;
        let mut res = if guide.uses_logs() {
            logs
        } else {
            NoveltyScore::default()
        };
        let mut watermark = |name: &str, val: i64| {
            let is_new_high = self.watermarks.get(name).is_none_or(|&prev| val > prev);
            if is_new_high {
                self.watermarks.insert(name.to_owned(), val);
            }
            is_new_high
        };
        for (name, &val) in metrics {
            if watermark(name, val) {
                log_new += 1;
                if guide.uses_logs() {
                    res.add(6.0);
                }
            }
        }

        if let Some(fp) = footprint {
            let mut found = |bonus: f64| {
                wire_new += 1;
                if guide.uses_wire() {
                    res.add(bonus);
                }
            };
            let active_wire_edges = if let Some(parent) = parent_footprint {
                let parent_edges: BTreeMap<u16, u8> = parent.wire_edges.iter().copied().collect();
                let mut changed = 0usize;
                for &(edge_id, bucket) in &fp.wire_edges {
                    let prev = parent_edges.get(&edge_id).copied().unwrap_or(0);
                    if bucket > prev {
                        changed += 1;
                        let delta_bucket = bucket - prev;
                        if self.seen_edge_ids.insert(edge_id) {
                            self.wire_edges.insert((edge_id, bucket));
                            self.delta_wire_edges.insert((edge_id, delta_bucket));
                            found(2.0);
                        } else if self.delta_wire_edges.insert((edge_id, delta_bucket)) {
                            self.wire_edges.insert((edge_id, bucket));
                            found(0.5);
                        }
                    }
                }
                changed
            } else {
                for &(edge_id, bucket) in &fp.wire_edges {
                    if self.seen_edge_ids.insert(edge_id) {
                        self.wire_edges.insert((edge_id, bucket));
                        found(2.0);
                    } else if self.wire_edges.insert((edge_id, bucket)) {
                        found(0.5);
                    }
                }
                fp.wire_edges.len()
            };
            // Post-heal residual footprint IJON watermarks. A count of zero is
            // no state worth reaching.
            let dropped = parent_footprint
                .map_or(fp.total_dropped, |parent| {
                    fp.total_dropped.saturating_sub(parent.total_dropped)
                })
                .min(i64::MAX as u64) as i64;
            let imbalance = parent_footprint.map_or_else(
                || tx_imbalance_log2(fp),
                |parent| delta_tx_imbalance_log2(fp, parent),
            );
            for (name, val, bonus) in [
                ("fp:open_conns", fp.open_connections as i64, 3.0),
                ("fp:in_flight", fp.in_flight_frames as i64, 3.0),
                ("fp:dropped", dropped, 2.0),
                ("fp:tx_imbalance_log2", imbalance, 3.0),
            ] {
                if val > 0 && watermark(name, val) {
                    found(bonus);
                }
            }
            if guide.uses_wire() {
                res.total_features += active_wire_edges;
            }
        }

        // The logarithm, taken per module, keeps a small service's few new
        // blocks comparable with a large one's many. Blocks seen before score
        // nothing, or a machine that reboots would earn its whole start-up.
        let mut new_by_module: BTreeMap<u64, usize> = BTreeMap::new();
        for &pc in pcs {
            if self.pcs.insert(pc) {
                *new_by_module.entry(pc.0).or_default() += 1;
            }
        }
        if guide.uses_pc() {
            res.total_features += pcs.len();
            for new in new_by_module.into_values() {
                res.brand_new += new;
                res.score += 10.0 * (1.0 + new as f64).ln();
            }
        }
        GuidedScore {
            score: res,
            log_new,
            wire_new,
        }
    }
}

impl NoveltyScore {
    /// Count one brand-new thing worth `bonus`.
    pub(crate) fn add(&mut self, bonus: f64) {
        self.brand_new += 1;
        self.score += bonus;
    }
}

/// How many times as many packets the busiest service sent as the quietest, as
/// a power of two so that tiny jitter does not spam watermarks. A ratio, so that
/// a short branch compares with the long clean run that primed the watermark.
fn tx_imbalance_log2(fp: &seedbox_driver::driver::WorldFootprint) -> i64 {
    // The oracle is first.
    let services = fp.per_machine_sent.get(1..).unwrap_or_default();
    imbalance_log2(services.iter().copied())
}

fn imbalance_log2(sent: impl Iterator<Item = u64> + Clone) -> i64 {
    let (Some(min), Some(max)) = (sent.clone().min(), sent.max()) else {
        return 0;
    };
    i64::from((max.saturating_add(1) / min.saturating_add(1)).ilog2())
}

/// Branch-delta TX imbalance across non-oracle services relative to `parent`.
fn delta_tx_imbalance_log2(
    fp: &seedbox_driver::driver::WorldFootprint,
    parent: &seedbox_driver::driver::WorldFootprint,
) -> i64 {
    let services = fp.per_machine_sent.get(1..).unwrap_or_default();
    let parent_services = parent.per_machine_sent.get(1..).unwrap_or_default();
    imbalance_log2(
        services.iter().enumerate().map(|(idx, &sent)| {
            sent.saturating_sub(parent_services.get(idx).copied().unwrap_or(0))
        }),
    )
}

/// An interesting moment observed on a scout run that warrants rewinding to
/// `at - lead_time` and injecting targeted faults.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InterestingEvent {
    pub at: Timestamp,
    pub machine: Option<MachineId>,
    pub reason: String,
    /// Whether a fault belongs at this very moment, not some time before it.
    pub exact: bool,
}

impl InterestingEvent {
    /// Whether a machine is held at a breakpoint from this moment on.
    pub(crate) fn is_break(&self) -> bool {
        self.reason.starts_with("break:")
    }

    /// Whether `kind` belongs at this very moment. One that a held machine
    /// refuses has to land before the breakpoint it is aimed at.
    pub(crate) fn exact_for(&self, kind: FaultKind) -> bool {
        self.exact && (!self.is_break() || kind.reaches_held_machine())
    }
}

/// Configurable detector for interesting events in a [`Trace`].
#[derive(Clone, Debug)]
pub struct Detector {
    /// Case-insensitive substrings in stdout/stderr lines that mark protocol
    /// transitions (elections, commits, snapshots, compactions, failovers).
    pub keywords: Vec<String>,
    /// Minimum simulated-time spacing between two events on the same machine so
    /// bursty logging does not flood the probe queue.
    pub cooldown_ns: u64,
    /// Ignore events before this simulated timestamp (e.g. initial boot noise).
    pub after_ns: u64,
}

impl Default for Detector {
    fn default() -> Self {
        Self {
            // Order rare structural transitions ahead of generic high-frequency
            // terms (`commit`, `raft`) so lines like "raft: starting snapshot"
            // classify under their specific category rather than cooling down
            // under generic `log:raft`.
            keywords: [
                "snapshot", "compact", "rebalanc", "failover", "recover", "panic", "fatal",
                "elect", "leader", "quorum", "timeout", "error", "commit", "raft",
            ]
            .into_iter()
            .map(str::to_owned)
            .collect(),
            cooldown_ns: 200_000_000, // 200ms sim time
            after_ns: 0,
        }
    }
}

impl Detector {
    /// Scan `trace` from index `from` and return interesting events in
    /// chronological order, deduplicated per `(machine, reason)` by `cooldown_ns`.
    pub fn detect(&self, trace: &Trace, from: usize) -> Vec<InterestingEvent> {
        let mut events = Vec::new();
        let mut last_at: BTreeMap<(Option<MachineId>, String), u64> = BTreeMap::new();
        let lowered_keywords: Vec<(&str, String)> = self
            .keywords
            .iter()
            .map(|kw| (kw.as_str(), kw.to_ascii_lowercase()))
            .collect();
        for happening in happenings(trace, from) {
            let at_ns = happening.at.as_nanos();
            if at_ns < self.after_ns {
                continue;
            }
            let (reason, exact) = match happening.what {
                What::Reached { name, .. } => (format!("break:{name}"), true),
                What::Changed(change) => (format!("transition:{change:?}"), false),
                What::Said(text) => {
                    let lower = text.to_ascii_lowercase();
                    let Some((kw, _)) = lowered_keywords
                        .iter()
                        .find(|(_, kw_lower)| lower.contains(kw_lower.as_str()))
                    else {
                        continue;
                    };
                    (format!("log:{kw}"), false)
                }
                What::Exited(code) => (format!("exit:{code}"), false),
                What::Ready => continue,
            };
            let machine = happening.on();
            let key = (machine, reason.clone());
            let prev = last_at.get(&key).copied();
            if prev.is_some_and(|p| at_ns.saturating_sub(p) < self.cooldown_ns) {
                continue;
            }
            last_at.insert(key, at_ns);
            events.push(InterestingEvent {
                at: happening.at,
                machine,
                reason,
                exact,
            });
        }
        events
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_line_collapses_numbers_and_hex() {
        assert_eq!(
            normalize_line("2026-12-19 10:20:30.123 INFO term=42 ptr=0xdeadbeef leader=node1"),
            "#-#-# #:#:#.# info term=# ptr=# leader=node#"
        );
        assert_eq!(
            normalize_line("2026-12-19 10:20:31.999 INFO term=99 ptr=0x1234 leader=node3"),
            "#-#-# #:#:#.# info term=# ptr=# leader=node#"
        );
    }

    /// Without this, etcd's member ids or any UUID make every line its own
    /// template: one bug fills many buckets and routine lines look novel.
    #[test]
    fn normalize_line_collapses_hex_identifiers_without_a_prefix() {
        for (one, other, template) in [
            (
                "panic: member 8e9e05c52164694d lost",
                "panic: member fd422379fda50e48 lost",
                "panic: member # lost",
            ),
            (
                "txn 550e8400-e29b-41d4-a716-446655440000 aborted",
                "txn 6ba7b810-9dad-11d1-80b4-00c04fd430c8 aborted",
                "txn #-#-#-#-# aborted",
            ),
        ] {
            assert_eq!(normalize_line(one), template);
            assert_eq!(normalize_line(other), template);
        }
        // Words and names that merely contain hex digits stay.
        assert_eq!(normalize_line("dead node1 added"), "dead node# added");
        assert_ne!(normalize_line("feed failed"), normalize_line("face failed"));
    }

    /// A panic is one finding however much it was writing at the time.
    #[test]
    fn a_number_is_collapsed_with_its_unit_whatever_its_length() {
        for (lines, template) in [
            (["wrote 64B", "wrote 512B", "wrote 4096B"], "wrote #"),
            (["9d ago", "21d ago", "120d ago"], "# ago"),
            (["grew 2x", "grew 10x", "grew 100x"], "grew #x"),
            (["9x9", "1920x1080", "1921x0"], "#x#"),
            (["r0x1", "r1x1", "r10x10"], "r#x#"),
            (["took 5ms", "took 10ms", "took 1500ms"], "took #ms"),
            (["at 0x0", "at 0xbeef", "at 0xdeadbeef"], "at #"),
        ] {
            for line in lines {
                assert_eq!(normalize_line(line), template, "{line}");
            }
        }
    }

    #[test]
    fn normalize_line_preserves_utf8_and_is_idempotent() {
        let normalized = normalize_line("panicked at café.rs:42");
        assert_eq!(normalized, "panicked at café.rs:#");
        assert_eq!(normalize_line(&normalized), normalized);

        // Multibyte characters straddling the 160-byte cap are never split and
        // stay idempotent.
        for pad in [157, 158, 159, 160] {
            let line = format!("{}🦀café", "a".repeat(pad));
            let truncated = normalize_line(&line);
            assert!(truncated.len() <= 160, "pad={pad}: len={}", truncated.len());
            assert_eq!(normalize_line(&truncated), truncated);
        }
    }

    #[test]
    fn novelty_rewards_new_and_rare_features() {
        let mut novelty = Novelty::new();
        let a: BTreeSet<u64> = [1, 2, 3].into_iter().collect();
        let first = novelty.observe(&a);
        assert_eq!(first.brand_new, 3);
        assert_eq!(novelty.unique_features(), 3);
        let second = novelty.observe(&a);
        assert_eq!(second.brand_new, 0);
        assert!(second.score < first.score);
    }

    #[test]
    fn detector_matches_mixed_case_keywords_case_insensitively() {
        use seedbox_driver::{
            driver::{Event, EventKind, MachineResponse, Position},
            pv::{Response, Stream},
        };

        let mut trace = Trace::default();
        let line = |seq, ns, bytes: &[u8]| Event {
            sequence: seq,
            at: Timestamp::from_nanos(ns),
            position: Position {
                boundary_index: 0,
                completed_quanta: 0,
                at: Timestamp::from_nanos(ns),
            },
            kind: EventKind::Output(MachineResponse {
                machine: MachineId::ORACLE,
                boot: 0,
                at: Timestamp::from_nanos(ns),
                payload: Response::ApplicationOutput {
                    stream: Stream::Stdout,
                    bytes: bytes.to_vec(),
                },
            }),
        };
        trace.take([
            line(1, 100_000_000, b"elected new leader in term 3\n"),
            line(2, 400_000_000, b"SNAPSHOT COMPLETE\n"),
        ]);

        let detector = Detector {
            keywords: vec!["Leader".into(), "SnapShot".into()],
            cooldown_ns: 100_000_000,
            after_ns: 0,
        };
        let events = detector.detect(&trace, 0);
        assert_eq!(events.len(), 2, "{events:?}");
        assert_eq!(events[0].reason, "log:Leader");
        assert_eq!(events[1].reason, "log:SnapShot");
    }

    #[test]
    fn detector_preserves_breakpoint_machine_and_uses_per_category_cooldown() {
        use seedbox_driver::{
            driver::{Event, EventKind, MachineResponse, Position},
            pv::{Response, Stream},
        };

        let pos = |ns| Position {
            boundary_index: 0,
            completed_quanta: 0,
            at: Timestamp::from_nanos(ns),
        };
        let line = |seq, machine, ns, bytes: &[u8]| Event {
            sequence: seq,
            at: Timestamp::from_nanos(ns),
            position: pos(ns),
            kind: EventKind::Output(MachineResponse {
                machine,
                boot: 0,
                at: Timestamp::from_nanos(ns),
                payload: Response::ApplicationOutput {
                    stream: Stream::Stdout,
                    bytes: bytes.to_vec(),
                },
            }),
        };
        let brk = |seq, machine, ns, name: &str| Event {
            sequence: seq,
            at: Timestamp::from_nanos(ns),
            position: pos(ns),
            kind: EventKind::BreakHit {
                machine,
                boot: 0,
                name: name.to_owned(),
                break_id: seq as u32,
            },
        };

        let m1 = MachineId::at(1);
        let m2 = MachineId::at(2);
        let mut trace = Trace::default();
        trace.take([
            line(1, m1, 100_000_000, b"commit applied idx=1\n"),
            // Distinct category 20ms later on the same machine must NOT be masked.
            line(2, m1, 120_000_000, b"raft: starting snapshot transfer\n"),
            // Guest BreakHit on m2 (record.machine is None, Happening::on() is Some(m2)).
            brk(3, m2, 130_000_000, "apply_fence"),
            // Duplicate `log:commit` 40ms after the first IS cooled down.
            line(4, m1, 140_000_000, b"commit applied idx=2\n"),
            // Another BreakHit on m1 50ms after `log:commit` is NOT masked.
            brk(5, m1, 150_000_000, "wal_flush"),
        ]);

        let events = Detector::default().detect(&trace, 0);
        let summary: Vec<_> = events
            .iter()
            .map(|e| (e.at.as_nanos(), e.machine, e.reason.as_str(), e.exact))
            .collect();
        assert_eq!(
            summary,
            vec![
                (100_000_000, Some(m1), "log:commit", false),
                (120_000_000, Some(m1), "log:snapshot", false),
                (130_000_000, Some(m2), "break:apply_fence", true),
                (150_000_000, Some(m1), "break:wal_flush", true),
            ]
        );

        // Verify BreakHit participates in per-machine 2-gram feature tracking
        // under `happening.on()` (so ordering of log + breakpoint on m2 differs).
        let mut trace_ab = Trace::default();
        trace_ab.take([
            line(1, m2, 100, b"alpha step\n"),
            brk(2, m2, 200, "apply_fence"),
        ]);
        let mut trace_ba = Trace::default();
        trace_ba.take([
            brk(1, m2, 100, "apply_fence"),
            line(2, m2, 200, b"alpha step\n"),
        ]);
        assert_ne!(
            extract_features(&trace_ab, 0, None),
            extract_features(&trace_ba, 0, None),
            "breakpoint must join per-machine 2-grams via Happening::on()"
        );
    }

    #[test]
    fn clean_primed_delta_wire_scoring_ignores_baseline_and_rewards_branch_deltas() {
        use seedbox_driver::driver::WorldFootprint;

        let empty_f = BTreeSet::new();
        let empty_m = BTreeMap::new();
        let clean_end = WorldFootprint {
            open_connections: 3,
            in_flight_frames: 1,
            total_delivered: 120,
            total_dropped: 0,
            per_machine_sent: vec![10, 50, 48],
            wire_edges: vec![(0x100, 4), (0x200, 2)],
            ..WorldFootprint::default()
        };

        let mut nov = Novelty::new();
        let _ = nov.observe_guided(Guidance::All, &empty_f, &empty_m, Some(&clean_end), &[]);
        nov.prime_wire_footprint(&clean_end);

        // Probe #1 rewinds to a checkpoint where edge 0x100 was at bucket 2,
        // and during the probe advances routinely to bucket 3 (delta=1 <= clean bucket 4).
        let parent_cp = WorldFootprint {
            open_connections: 2,
            in_flight_frames: 1,
            total_delivered: 40,
            total_dropped: 0,
            per_machine_sent: vec![4, 20, 19],
            wire_edges: vec![(0x100, 2), (0x200, 2)],
            ..WorldFootprint::default()
        };
        let probe1_routine = WorldFootprint {
            open_connections: 3,
            in_flight_frames: 1,
            total_delivered: 70,
            total_dropped: 0,
            per_machine_sent: vec![6, 32, 31],
            wire_edges: vec![(0x100, 3), (0x200, 2)],
            ..WorldFootprint::default()
        };
        let g1 = nov.observe_guided_with_parent(
            Guidance::LogAndWire,
            &empty_f,
            &empty_m,
            Some(&probe1_routine),
            Some(&parent_cp),
            &[],
        );
        assert_eq!(
            g1.wire_new, 0,
            "clean-primed baseline wire traffic must not leak into Probe #1"
        );
        assert_eq!(g1.score.brand_new, 0);

        // Probe #2 triggers a genuinely new wire edge + branch drop relative to parent.
        let probe2_faulted = WorldFootprint {
            open_connections: 3,
            in_flight_frames: 1,
            total_delivered: 75,
            total_dropped: 2,
            per_machine_sent: vec![6, 60, 20],
            wire_edges: vec![(0x100, 3), (0x200, 2), (0x999, 1)],
            ..WorldFootprint::default()
        };
        let g2 = nov.observe_guided_with_parent(
            Guidance::LogAndWire,
            &empty_f,
            &empty_m,
            Some(&probe2_faulted),
            Some(&parent_cp),
            &[],
        );
        assert!(
            g2.wire_new >= 3,
            "new wire edge, dropped delta, and TX imbalance delta must score: {g2:?}"
        );
        assert_eq!(nov.unique_wire_edges(), 3);
    }
}
