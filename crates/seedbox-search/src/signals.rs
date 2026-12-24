//! Purely observational novelty and interesting-event signals.
//!
//! Signals read only committed [`Trace`] records and [`WorldView`] snapshots at
//! Driver barriers; they never alter guest execution, clocks, or scheduling.
use seedbox_branch::{Entry, Record, Trace};
use seedbox_driver::driver::{EventKind, MachineId, WorldView};
use seedbox_machine::machine::Timestamp;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};

/// The length of the bare hex identifier starting at `start`, if one does: a
/// whole word of at least four hex digits, one of them decimal. That covers
/// member and transaction ids, hashes and each group of a UUID, but not words
/// such as `dead` or names such as `node1`.
fn bare_hex_len(bytes: &[u8], start: usize) -> Option<usize> {
    if start > 0 && bytes[start - 1].is_ascii_alphanumeric() {
        return None;
    }
    let word = bytes[start..]
        .iter()
        .take_while(|b| b.is_ascii_alphanumeric())
        .count();
    let word_bytes = &bytes[start..start + word];
    (word >= 4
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
        if b == b'0' && i + 1 < bytes.len() && (bytes[i + 1] == b'x' || bytes[i + 1] == b'X') {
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

    for record in trace.since(from) {
        if let Some(hash) = record_feature(record) {
            features.insert(hash);
            let c = counts.entry(hash).or_insert(0);
            *c = c.saturating_add(1);
            // 2-gram transition sequence per machine captures ordering differences
            // (e.g. restore -> local snapshot vs local snapshot -> restore).
            if let Some(prev) = prev_per_machine.insert(record.machine, hash) {
                if prev != hash {
                    features.insert(hash_pair(prev, hash));
                }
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

fn record_feature(record: &Record) -> Option<u64> {
    match &record.entry {
        Entry::Line { text, .. } => {
            let template = normalize_line(text);
            if template.is_empty() {
                return None;
            }
            Some(hash_feature(1, record.machine, &template))
        }
        Entry::Ready => Some(hash_feature(2, record.machine, "ready")),
        Entry::Exit { code } => Some(hash_feature(2, record.machine, &format!("exit:{code}"))),
        Entry::Transition { change, .. } => {
            Some(hash_feature(3, record.machine, &format!("{change:?}")))
        }
        Entry::Event(kind) => match kind.as_ref() {
            EventKind::BreakHit { name, machine, .. } => {
                Some(hash_feature(5, Some(*machine), name))
            }
            _ => None,
        },
    }
}

/// Extract structured `METRIC key=value` numeric gauges from `trace` (IJON-style
/// domain signals emitted by an oracle or instrumented service).
pub fn extract_metrics(trace: &Trace, from: usize) -> BTreeMap<String, i64> {
    let mut peaks: BTreeMap<String, i64> = BTreeMap::new();
    for record in trace.since(from) {
        let Entry::Line { text, .. } = &record.entry else {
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
    seen_edge_ids: BTreeSet<u16>,
    pc_counts: BTreeMap<(u64, u64), u32>,
}

/// Detailed breakdown from [`Novelty::observe_guided`].
#[derive(Clone, Copy, Debug, Default)]
pub struct GuidedScore {
    pub score: NoveltyScore,
    pub log_new: usize,
    pub wire_new: usize,
    pub pc_new: usize,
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
    /// (including distinct wire-protocol edges and PV PC blocks).
    pub fn unique_features(&self) -> usize {
        self.counts.len() + self.seen_edge_ids.len() + self.pc_counts.len()
    }

    /// Number of distinct PV translator basic-block PCs observed.
    pub fn unique_pcs(&self) -> usize {
        self.pc_counts.len()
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
        let mut res = self.observe(features);
        let mut record_watermark = |res: &mut NoveltyScore, name: &str, val: i64, bonus: f64| {
            let is_new_high = match self.watermarks.get(name) {
                None => true,
                Some(&prev) => val > prev,
            };
            if is_new_high {
                self.watermarks.insert(name.to_owned(), val);
                res.brand_new += 1;
                res.score += bonus;
            }
        };

        for (name, &val) in metrics {
            record_watermark(&mut res, name, val, 6.0);
        }

        if let Some(fp) = footprint {
            res.total_features += fp.wire_edges.len();
            for &(edge_id, bucket) in &fp.wire_edges {
                if self.seen_edge_ids.insert(edge_id) {
                    self.wire_edges.insert((edge_id, bucket));
                    res.brand_new += 1;
                    res.score += 2.0;
                } else if self.wire_edges.insert((edge_id, bucket)) {
                    res.brand_new += 1;
                    res.score += 0.5;
                }
            }
            // Post-heal residual footprint IJON watermarks.
            if fp.open_connections > 0 {
                record_watermark(&mut res, "fp:open_conns", fp.open_connections as i64, 3.0);
            }
            if fp.in_flight_frames > 0 {
                record_watermark(&mut res, "fp:in_flight", fp.in_flight_frames as i64, 3.0);
            }
            if fp.total_dropped > 0 {
                record_watermark(
                    &mut res,
                    "fp:dropped",
                    fp.total_dropped.min(i64::MAX as u64) as i64,
                    2.0,
                );
            }
            if fp.per_machine_sent.len() > 2 {
                // Skip index 0 (oracle) and compute service TX imbalance.
                let svc = &fp.per_machine_sent[1..];
                let min_tx = svc.iter().copied().min().unwrap_or(0);
                let max_tx = svc.iter().copied().max().unwrap_or(0);
                let imbalance = max_tx.saturating_sub(min_tx);
                if imbalance > 0 {
                    // Quantize to powers of 2 so tiny jitter doesn't spam watermarks.
                    let bucket = (u64::BITS - imbalance.leading_zeros()) as i64;
                    record_watermark(&mut res, "fp:tx_imbalance_log2", bucket, 3.0);
                }
            }
        }
        res
    }

    /// Score a branch under the chosen [`crate::coverage::Guidance`] mode while
    /// always tracking log, wire, and PV PC counts independently for telemetry.
    pub fn observe_guided(
        &mut self,
        guide: crate::coverage::Guidance,
        features: &BTreeSet<u64>,
        metrics: &BTreeMap<String, i64>,
        footprint: Option<&seedbox_driver::driver::WorldFootprint>,
        service_exec_pcs: &[(u64, u64)],
    ) -> GuidedScore {
        // Always update all three corpora so per-step diagnostics are comparable,
        // then combine only the signals active under `guide`.
        let log_res = self.observe(features);
        let mut metric_new = 0usize;
        let mut metric_score = 0.0f64;
        for (name, &val) in metrics {
            let is_new_high = match self.watermarks.get(name) {
                None => true,
                Some(&prev) => val > prev,
            };
            if is_new_high {
                self.watermarks.insert(name.to_owned(), val);
                metric_new += 1;
                metric_score += 6.0;
            }
        }

        let mut wire_new = 0usize;
        let mut wire_score = 0.0f64;
        let mut wire_total = 0usize;
        if let Some(fp) = footprint {
            wire_total = fp.wire_edges.len();
            for &(edge_id, bucket) in &fp.wire_edges {
                if self.seen_edge_ids.insert(edge_id) {
                    self.wire_edges.insert((edge_id, bucket));
                    wire_new += 1;
                    wire_score += 2.0;
                } else if self.wire_edges.insert((edge_id, bucket)) {
                    wire_new += 1;
                    wire_score += 0.5;
                }
            }
            let mut record_fp_wm = |name: &str, val: i64, bonus: f64| {
                let is_new_high = match self.watermarks.get(name) {
                    None => true,
                    Some(&prev) => val > prev,
                };
                if is_new_high {
                    self.watermarks.insert(name.to_owned(), val);
                    wire_new += 1;
                    wire_score += bonus;
                }
            };
            if fp.open_connections > 0 {
                record_fp_wm("fp:open_conns", fp.open_connections as i64, 3.0);
            }
            if fp.in_flight_frames > 0 {
                record_fp_wm("fp:in_flight", fp.in_flight_frames as i64, 3.0);
            }
            if fp.total_dropped > 0 {
                record_fp_wm(
                    "fp:dropped",
                    fp.total_dropped.min(i64::MAX as u64) as i64,
                    2.0,
                );
            }
            if fp.per_machine_sent.len() > 2 {
                let svc = &fp.per_machine_sent[1..];
                let min_tx = svc.iter().copied().min().unwrap_or(0);
                let max_tx = svc.iter().copied().max().unwrap_or(0);
                let imbalance = max_tx.saturating_sub(min_tx);
                if imbalance > 0 {
                    let bucket = (u64::BITS - imbalance.leading_zeros()) as i64;
                    record_fp_wm("fp:tx_imbalance_log2", bucket, 3.0);
                }
            }
        }

        let mut pc_new = 0usize;
        let mut per_module_new: BTreeMap<u64, usize> = BTreeMap::new();
        for &(module_hash, file_offset) in service_exec_pcs {
            let entry = self
                .pc_counts
                .entry((module_hash, file_offset))
                .or_insert(0);
            if *entry == 0 {
                pc_new += 1;
                *per_module_new.entry(module_hash).or_insert(0) += 1;
            }
            *entry = entry.saturating_add(1);
        }
        // Per-module logarithmic novelty on brand-new blocks only:
        // - Zero repeat-block inflation when a crashed binary reboots and recompiles boot code.
        // - Keeps smaller SUT binaries (e.g. jepsen-node) balanced against larger dependencies
        //   (e.g. rustfs) and on the same scale as log/metric novelty.
        let pc_score: f64 = per_module_new
            .values()
            .map(|&n| 10.0 * (1.0 + n as f64).ln())
            .sum();

        let mut combined = NoveltyScore::default();
        if guide.uses_logs() {
            combined.brand_new += log_res.brand_new + metric_new;
            combined.score += log_res.score + metric_score;
            combined.repeated += log_res.repeated;
            combined.total_features += log_res.total_features;
        }
        if guide.uses_wire() {
            combined.brand_new += wire_new;
            combined.score += wire_score;
            combined.total_features += wire_total;
        }
        if guide.uses_pc() {
            combined.brand_new += pc_new;
            combined.score += pc_score;
            combined.total_features += service_exec_pcs.len();
        }
        GuidedScore {
            score: combined,
            log_new: log_res.brand_new + metric_new,
            wire_new,
            pc_new,
        }
    }
}

/// An interesting moment observed on a scout run that warrants rewinding to
/// `at - lead_time` and injecting targeted faults.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InterestingEvent {
    pub at: Timestamp,
    pub machine: Option<MachineId>,
    pub reason: String,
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
            keywords: [
                "leader", "elect", "raft", "quorum", "commit", "snapshot", "compact", "rebalanc",
                "failover", "recover", "panic", "fatal", "timeout", "error",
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
    /// chronological order, deduplicated per machine by `cooldown_ns`.
    pub fn detect(&self, trace: &Trace, from: usize) -> Vec<InterestingEvent> {
        let mut events = Vec::new();
        let mut last_at: BTreeMap<Option<MachineId>, u64> = BTreeMap::new();
        for record in trace.since(from) {
            let at_ns = record.at.as_nanos();
            if at_ns < self.after_ns {
                continue;
            }
            let reason = match &record.entry {
                Entry::Event(kind) => match kind.as_ref() {
                    EventKind::BreakHit { name, .. } => Some(format!("break:{name}")),
                    _ => None,
                },
                Entry::Transition { change, .. } => Some(format!("transition:{change:?}")),
                Entry::Line { text, .. } => {
                    let lower = text.to_ascii_lowercase();
                    self.keywords
                        .iter()
                        .find(|kw| lower.contains(kw.as_str()))
                        .map(|kw| format!("log:{kw}"))
                }
                Entry::Exit { code } => Some(format!("exit:{code}")),
                Entry::Ready => None,
            };
            let Some(reason) = reason else { continue };
            let prev = last_at.get(&record.machine).copied();
            if prev.is_some_and(|p| at_ns.saturating_sub(p) < self.cooldown_ns) {
                continue;
            }
            last_at.insert(record.machine, at_ns);
            events.push(InterestingEvent {
                at: record.at,
                machine: record.machine,
                reason,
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
}
