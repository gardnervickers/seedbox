//! Shared campaign KnowledgeBase: step-windowed `CleanSpineBaseline`,
//! counterfactual novelty scoring, `DiskEpochTable`, and Igor-aware
//! `GlobalBugTabu`.
use crate::{
    archive::{ResidualCellKey, SharedCellArchive},
    causal::{CausalAnchor, CausalGraph},
    coverage::Pc,
    hier_ts::{DiscreteActionKey, SharedHierTS},
    signals::{extract_features, extract_metrics},
    timing_gp::TimingGpPool,
    FailureClass, FailureKind, FailureTriage,
};
use seedbox_branch::Trace;
use seedbox_driver::driver::{MachineId, WorldFootprint, WorldView};
use seedbox_machine::machine::{DiskTelemetry, Timestamp};
use std::collections::{BTreeMap, BTreeSet};

/// One dirty pre-flush disk epoch discovered on a clean baseline walk.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CleanDiskEpoch {
    pub machine: MachineId,
    pub flush_ordinal: u64,
    pub writes_before_flush: u64,
    pub dirty_sectors: u64,
    /// Nearest clean checkpoint timestamp at or before this epoch.
    pub checkpoint_at: Timestamp,
    /// Flush ordinal relative to `checkpoint_at` (for `What::BlockRequest`).
    pub flush_ordinal_from_checkpoint: u64,
    /// When `Some(t_ns)`, advance directly to `t_ns` to crash inside an
    /// unflushed dirty-write window rather than waiting for `DiskOp::Flush`.
    pub crash_at_ns: Option<u64>,
}

/// Step-windowed clean-spine baseline captured once per `sim_seed`.
#[derive(Clone, Debug)]
pub struct CleanSpineBaseline {
    pub sim_seed: u64,
    pub ready_at: Timestamp,
    pub horizon_end: Timestamp,
    /// Per-depth baseline feature sets `B_d`.
    pub per_depth_features: Vec<BTreeSet<u64>>,
    /// Union `B_<=D` of all fault-free features across the clean horizon.
    pub union_features: BTreeSet<u64>,
    /// Baseline ARM64 PCs seen without faults.
    pub union_pcs: BTreeSet<Pc>,
    /// Clean-spine watermark ceilings `W^clean(m)` for metrics & footprint gauges.
    pub clean_watermarks: BTreeMap<String, i64>,
    /// Clean-spine causal HB graph & top depth-1 causal anchors.
    pub causal_graph: CausalGraph,
    pub causal_anchors: Vec<CausalAnchor>,
    /// Clean checkpoint timestamps saved along the spine.
    pub checkpoint_times: Vec<Timestamp>,
    /// Non-empty dirty disk epochs observed on the clean spine.
    pub disk_epochs: Vec<CleanDiskEpoch>,
    /// Total observed writes/flushes per machine across the clean spine.
    pub disk_totals: BTreeMap<MachineId, (u64, u64)>,
}

impl Default for CleanSpineBaseline {
    fn default() -> Self {
        Self {
            sim_seed: 0,
            ready_at: Timestamp::from_nanos(0),
            horizon_end: Timestamp::from_nanos(0),
            per_depth_features: Vec::new(),
            union_features: BTreeSet::new(),
            union_pcs: BTreeSet::new(),
            clean_watermarks: BTreeMap::new(),
            causal_graph: CausalGraph::default(),
            causal_anchors: Vec::new(),
            checkpoint_times: Vec::new(),
            disk_epochs: Vec::new(),
            disk_totals: BTreeMap::new(),
        }
    }
}

impl CleanSpineBaseline {
    /// Extract clean baseline features for one sub-step `d`.
    pub fn record_step(
        &mut self,
        trace: &Trace,
        trace_from: usize,
        view: Option<&WorldView>,
        wire_delta_edges: &[(u16, u8)],
        pcs: &[Pc],
        footprint: Option<&WorldFootprint>,
    ) {
        let mut step_feats = extract_features(trace, trace_from, view);
        for &(edge_id, bucket) in wire_delta_edges {
            step_feats.insert(hash_wire_delta(edge_id, bucket));
        }
        self.union_features.extend(step_feats.iter().copied());
        self.per_depth_features.push(step_feats);
        self.union_pcs.extend(pcs.iter().copied());

        for (k, v) in extract_metrics(trace, trace_from) {
            let entry = self.clean_watermarks.entry(k).or_insert(v);
            if v > *entry {
                *entry = v;
            }
        }
        if let Some(fp) = footprint {
            for (k, v) in [
                ("fp:open_conns", fp.open_connections as i64),
                ("fp:in_flight", fp.in_flight_frames as i64),
            ] {
                let entry = self.clean_watermarks.entry(k.to_owned()).or_insert(v);
                if v > *entry {
                    *entry = v;
                }
            }
        }
    }

    /// Record clean disk epochs from a machine's `DiskTelemetry` delta.
    ///
    /// Captures explicit `VIRTIO_BLK_T_FLUSH` epochs when present, and also
    /// synthesizes time-anchored dirty-window epochs when unflushed sectors
    /// exist without an explicit flush (e.g. `O_DIRECT` without `fsync` or
    /// async page-cache writeback on Kafka/databases).
    pub fn record_disk_epochs(
        &mut self,
        machine: MachineId,
        telemetry: &DiskTelemetry,
        checkpoint_at: Timestamp,
        flushes_at_checkpoint: u64,
        step_at: Timestamp,
    ) {
        self.disk_totals
            .insert(machine, (telemetry.total_writes, telemetry.total_flushes));
        let mut recorded_flush = false;
        for ep in &telemetry.recent_epochs {
            if ep.dirty_sectors_before_flush == 0 || ep.flush_ordinal <= flushes_at_checkpoint {
                continue;
            }
            let already = self
                .disk_epochs
                .iter()
                .any(|e| e.machine == machine && e.flush_ordinal == ep.flush_ordinal);
            if !already {
                self.disk_epochs.push(CleanDiskEpoch {
                    machine,
                    flush_ordinal: ep.flush_ordinal,
                    writes_before_flush: ep.writes_before_flush,
                    dirty_sectors: ep.dirty_sectors_before_flush,
                    checkpoint_at,
                    flush_ordinal_from_checkpoint: ep
                        .flush_ordinal
                        .saturating_sub(flushes_at_checkpoint),
                    crash_at_ns: None,
                });
                recorded_flush = true;
            }
        }
        if !recorded_flush && telemetry.current_unflushed_sectors > 0 && step_at > checkpoint_at {
            let synthetic_ord = (1u64 << 63) | step_at.as_nanos();
            let already = self
                .disk_epochs
                .iter()
                .any(|e| e.machine == machine && e.flush_ordinal == synthetic_ord);
            if !already {
                self.disk_epochs.push(CleanDiskEpoch {
                    machine,
                    flush_ordinal: synthetic_ord,
                    writes_before_flush: telemetry.total_writes,
                    dirty_sectors: telemetry.current_unflushed_sectors,
                    checkpoint_at,
                    flush_ordinal_from_checkpoint: 0,
                    crash_at_ns: Some(step_at.as_nanos()),
                });
            }
        }
    }

    /// Select up to `max_epochs` stratified dirty epochs (early / mid / late +
    /// largest dirty buffers) across all machines.
    pub fn select_stratified_epochs(&self, max_epochs: usize) -> Vec<CleanDiskEpoch> {
        if self.disk_epochs.is_empty() || max_epochs == 0 {
            return Vec::new();
        }
        let mut sorted = self.disk_epochs.clone();
        sorted.sort_by_key(|e| (e.flush_ordinal, e.machine));
        let mut picked: Vec<CleanDiskEpoch> = Vec::new();
        let push_unique = |picked: &mut Vec<CleanDiskEpoch>, ep: &CleanDiskEpoch| {
            if !picked
                .iter()
                .any(|p| p.machine == ep.machine && p.flush_ordinal == ep.flush_ordinal)
            {
                picked.push(ep.clone());
            }
        };
        // Early, middle, late temporal terciles first.
        push_unique(&mut picked, &sorted[0]);
        if sorted.len() >= 3 {
            push_unique(&mut picked, &sorted[sorted.len() / 2]);
        }
        if sorted.len() >= 2 {
            push_unique(&mut picked, sorted.last().unwrap());
        }
        // Fill remaining slots by largest dirty sector count.
        let mut by_dirty = sorted;
        by_dirty.sort_by(|a, b| {
            b.dirty_sectors
                .cmp(&a.dirty_sectors)
                .then_with(|| a.flush_ordinal.cmp(&b.flush_ordinal))
        });
        for ep in &by_dirty {
            if picked.len() >= max_epochs {
                break;
            }
            push_unique(&mut picked, ep);
        }
        picked.truncate(max_epochs);
        picked
    }

    pub fn has_any_disk_activity(&self) -> bool {
        !self.disk_epochs.is_empty() || self.disk_totals.values().any(|&(w, f)| w > 0 || f > 0)
    }

    /// Whether `machine` performed any persistent disk writes or flushes on the
    /// clean baseline spine (used to skip disk-only faults on stateless nodes).
    pub fn machine_has_disk_activity(&self, machine: MachineId) -> bool {
        self.disk_epochs.iter().any(|e| e.machine == machine)
            || self
                .disk_totals
                .get(&machine)
                .is_some_and(|&(w, f)| w > 0 || f > 0)
    }

    pub fn depth_baseline(&self, depth: usize) -> Option<&BTreeSet<u64>> {
        self.per_depth_features.get(depth)
    }
}

/// Result of counterfactual novelty evaluation for one branch step.
#[derive(Clone, Copy, Debug, Default)]
pub struct CounterfactualScore {
    pub raw_divergence: f64,
    pub normalized_divergence: f64,
    pub unseen_div_features: usize,
    pub missing_baseline_ratio: f64,
    pub watermark_anomaly: bool,
    pub new_pcs: usize,
}

/// Global counterfactual novelty tracker with count-based soft decay
/// `1 / sqrt(1 + N(f))` and depth-indexed normalization.
#[derive(Clone, Debug, Default)]
pub struct CounterfactualNovelty {
    global_counts: BTreeMap<u64, u32>,
    depth_counts: BTreeMap<(usize, u64), u32>,
    watermarks: BTreeMap<String, i64>,
    seen_pcs: BTreeSet<Pc>,
    ema_max_by_depth: BTreeMap<usize, f64>,
}

impl CounterfactualNovelty {
    pub fn unique_divergent_features(&self) -> usize {
        self.global_counts.len()
    }

    pub fn unique_divergent_pcs(&self) -> usize {
        self.seen_pcs.len()
    }

    /// Deterministically merge a committed wave slot's newly divergent features
    /// into the coordinator's global counts & depth-indexed EMA normalizer.
    pub fn merge_committed_step(&mut self, child_depth: usize, features: &BTreeSet<u64>, raw: f64) {
        for &f in features {
            let g = self.global_counts.entry(f).or_insert(0);
            *g = g.saturating_add(1);
            let d = self.depth_counts.entry((child_depth, f)).or_insert(0);
            *d = d.saturating_add(1);
        }
        if raw > 0.0 {
            let ema = self.ema_max_by_depth.entry(child_depth).or_insert(1.0);
            *ema = (0.85 * *ema + 0.15 * raw.max(*ema)).max(1.0);
        }
    }

    /// Score step `depth` (child depth >= 1) relative to `baseline` and
    /// `ancestor_lineage` **without mutating `self`**, enabling zero-clone
    /// shared reads across parallel worker lanes.
    #[allow(clippy::too_many_arguments)]
    pub fn score_step_readonly(
        &self,
        child_depth: usize,
        baseline: Option<&CleanSpineBaseline>,
        ancestor_lineage: &BTreeSet<u64>,
        step_features: &BTreeSet<u64>,
        wire_delta_edges: &[(u16, u8)],
        new_link_hashes: &[u64],
        metrics: &BTreeMap<String, i64>,
        footprint: Option<&WorldFootprint>,
        pcs: &[Pc],
    ) -> (CounterfactualScore, BTreeSet<u64>) {
        let mut all_step = step_features.clone();
        for &(edge_id, bucket) in wire_delta_edges {
            all_step.insert(hash_wire_delta(edge_id, bucket));
        }
        for &lh in new_link_hashes {
            all_step.insert(lh);
        }

        let clean_union = baseline.map(|b| &b.union_features);
        let mut raw = 0.0f64;
        let mut unseen_div = 0usize;
        let mut newly_divergent = BTreeSet::new();

        for &f in &all_step {
            if clean_union.is_some_and(|u| u.contains(&f)) || ancestor_lineage.contains(&f) {
                continue;
            }
            newly_divergent.insert(f);
            let g_cnt = self.global_counts.get(&f).copied().unwrap_or(0);
            let d_cnt = self
                .depth_counts
                .get(&(child_depth, f))
                .copied()
                .unwrap_or(0);
            if g_cnt == 0 {
                unseen_div += 1;
            }
            let depth_bonus = if d_cnt == 0 { 2.0 } else { 1.0 };
            raw += depth_bonus / (1.0 + f64::from(g_cnt)).sqrt();
        }

        let missing_ratio = baseline
            .and_then(|b| b.depth_baseline(child_depth.saturating_sub(1)))
            .map_or(0.0, |b_d| {
                if b_d.is_empty() {
                    0.0
                } else {
                    let missing = b_d.iter().filter(|f| !all_step.contains(f)).count();
                    missing as f64 / b_d.len() as f64
                }
            });
        raw += 1.5 * missing_ratio;

        let mut watermark_anomaly = false;
        let mut check_wm = |name: &str, val: i64| {
            let clean_ceil = baseline
                .and_then(|b| b.clean_watermarks.get(name).copied())
                .unwrap_or(0);
            let seen_ceil = self.watermarks.get(name).copied().unwrap_or(clean_ceil);
            if val > clean_ceil && val > seen_ceil {
                watermark_anomaly = true;
                raw += 4.0;
                unseen_div += 1;
            }
        };
        for (name, &val) in metrics {
            check_wm(name, val);
        }
        if let Some(fp) = footprint {
            if fp.open_connections > 0 {
                check_wm("fp:open_conns", fp.open_connections as i64);
            }
            if fp.in_flight_frames > 0 {
                check_wm("fp:in_flight", fp.in_flight_frames as i64);
            }
        }

        let mut new_by_mod: BTreeMap<u64, usize> = BTreeMap::new();
        let mut step_seen_pcs: BTreeSet<Pc> = BTreeSet::new();
        let mut new_pcs = 0usize;
        for &pc in pcs {
            if baseline.is_some_and(|b| b.union_pcs.contains(&pc)) {
                continue;
            }
            if !self.seen_pcs.contains(&pc) && step_seen_pcs.insert(pc) {
                *new_by_mod.entry(pc.0).or_default() += 1;
                new_pcs += 1;
                unseen_div += 1;
            }
        }
        for count in new_by_mod.into_values() {
            raw += 10.0 * (1.0 + count as f64).ln();
        }

        let mut scale = self
            .ema_max_by_depth
            .get(&child_depth)
            .copied()
            .unwrap_or(4.0);
        if raw > scale {
            scale = 0.7 * scale + 0.3 * raw;
        }
        let norm = (1.0 + raw / scale.max(1.0)).ln();

        (
            CounterfactualScore {
                raw_divergence: raw,
                normalized_divergence: norm,
                unseen_div_features: unseen_div,
                missing_baseline_ratio: missing_ratio,
                watermark_anomaly,
                new_pcs,
            },
            newly_divergent,
        )
    }

    /// Score step `depth` (child depth >= 1) relative to `baseline` and
    /// `ancestor_lineage`, updating global and depth-local rarity counts.
    #[allow(clippy::too_many_arguments)]
    pub fn score_step(
        &mut self,
        child_depth: usize,
        baseline: Option<&CleanSpineBaseline>,
        ancestor_lineage: &BTreeSet<u64>,
        step_features: &BTreeSet<u64>,
        wire_delta_edges: &[(u16, u8)],
        new_link_hashes: &[u64],
        metrics: &BTreeMap<String, i64>,
        footprint: Option<&WorldFootprint>,
        pcs: &[Pc],
    ) -> (CounterfactualScore, BTreeSet<u64>) {
        let mut all_step = step_features.clone();
        for &(edge_id, bucket) in wire_delta_edges {
            all_step.insert(hash_wire_delta(edge_id, bucket));
        }
        for &lh in new_link_hashes {
            all_step.insert(lh);
        }

        let clean_union = baseline.map(|b| &b.union_features);
        let mut raw = 0.0f64;
        let mut unseen_div = 0usize;
        let mut newly_divergent = BTreeSet::new();

        for &f in &all_step {
            if clean_union.is_some_and(|u| u.contains(&f)) || ancestor_lineage.contains(&f) {
                continue;
            }
            newly_divergent.insert(f);
            let g_cnt = self.global_counts.entry(f).or_insert(0);
            let d_cnt = self.depth_counts.entry((child_depth, f)).or_insert(0);
            if *g_cnt == 0 {
                unseen_div += 1;
            }
            let depth_bonus = if *d_cnt == 0 { 2.0 } else { 1.0 };
            raw += depth_bonus / (1.0 + f64::from(*g_cnt)).sqrt();
            *g_cnt = g_cnt.saturating_add(1);
            *d_cnt = d_cnt.saturating_add(1);
        }

        // Counterfactual omission ratio J_miss against B_{child_depth - 1}.
        let missing_ratio = baseline
            .and_then(|b| b.depth_baseline(child_depth.saturating_sub(1)))
            .map_or(0.0, |b_d| {
                if b_d.is_empty() {
                    0.0
                } else {
                    let missing = b_d.iter().filter(|f| !all_step.contains(f)).count();
                    missing as f64 / b_d.len() as f64
                }
            });
        raw += 1.5 * missing_ratio;

        // Baseline-relative watermarks.
        let mut watermark_anomaly = false;
        let mut check_wm = |name: &str, val: i64| {
            let clean_ceil = baseline
                .and_then(|b| b.clean_watermarks.get(name).copied())
                .unwrap_or(0);
            let seen_ceil = self.watermarks.get(name).copied().unwrap_or(clean_ceil);
            if val > clean_ceil && val > seen_ceil {
                self.watermarks.insert(name.to_owned(), val);
                watermark_anomaly = true;
                raw += 4.0;
                unseen_div += 1;
            }
        };
        for (name, &val) in metrics {
            check_wm(name, val);
        }
        if let Some(fp) = footprint {
            if fp.open_connections > 0 {
                check_wm("fp:open_conns", fp.open_connections as i64);
            }
            if fp.in_flight_frames > 0 {
                check_wm("fp:in_flight", fp.in_flight_frames as i64);
            }
        }

        // Non-baseline ARM64 PC blocks (log-compressed per module).
        let mut new_by_mod: BTreeMap<u64, usize> = BTreeMap::new();
        let mut new_pcs = 0usize;
        for &pc in pcs {
            if baseline.is_some_and(|b| b.union_pcs.contains(&pc)) {
                continue;
            }
            if self.seen_pcs.insert(pc) {
                *new_by_mod.entry(pc.0).or_default() += 1;
                new_pcs += 1;
                unseen_div += 1;
            }
        }
        for count in new_by_mod.into_values() {
            raw += 10.0 * (1.0 + count as f64).ln();
        }

        // Per-depth running scale normalization + log compression.
        let scale_entry = self.ema_max_by_depth.entry(child_depth).or_insert(4.0);
        if raw > *scale_entry {
            *scale_entry = 0.7 * *scale_entry + 0.3 * raw;
        }
        let norm = (1.0 + raw / scale_entry.max(1.0)).ln();

        (
            CounterfactualScore {
                raw_divergence: raw,
                normalized_divergence: norm,
                unseen_div_features: unseen_div,
                missing_baseline_ratio: missing_ratio,
                watermark_anomaly,
                new_pcs,
            },
            newly_divergent,
        )
    }
}

/// Compute per-step wire-edge deltas `(edge_id, bucket)` from raw edge maps.
pub fn diff_wire_edges(before: &BTreeMap<u16, u8>, after: &BTreeMap<u16, u8>) -> Vec<(u16, u8)> {
    let mut out = Vec::new();
    for (&edge_id, &a_cnt) in after {
        let b_cnt = before.get(&edge_id).copied().unwrap_or(0);
        let delta = a_cnt.saturating_sub(b_cnt);
        if delta > 0 {
            let bucket = match delta {
                1 => 1,
                2 => 2,
                3 => 3,
                4..=7 => 4,
                8..=15 => 5,
                16..=31 => 6,
                32..=127 => 7,
                _ => 8,
            };
            out.push((edge_id, bucket));
        }
    }
    out
}

fn hash_wire_delta(edge_id: u16, bucket: u8) -> u64 {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    h.update([0x57, bucket]);
    h.update(edge_id.to_le_bytes());
    u64::from_le_bytes(h.finalize()[..8].try_into().expect("8 bytes"))
}

/// Igor-aware global bug-signature tabu tracker (Glover 1989 + Jiang et al. CCS 2021).
#[derive(Clone, Debug, Default)]
pub struct GlobalBugTabu {
    /// Campaign-wide hit count per normalized triage signature.
    sig_hits: BTreeMap<String, usize>,
    /// Repeat/avoidance hit counts per exact `(cell, action)` region: `(count, is_specific)`.
    region_hits: BTreeMap<(ResidualCellKey, DiscreteActionKey), (u32, bool)>,
    /// Known signatures explicitly ignored/tabooed from the start of a campaign
    /// (e.g. via `--ignore-signature` or `--known-buckets`).
    ignored_signatures: BTreeSet<String>,
    /// Count of probes that hit an explicitly ignored signature.
    ignored_hits: usize,
}

/// Outcome of recording a failure against `GlobalBugTabu`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BugNovelty {
    ExpectedEio,
    Ignored,
    BrandNew,
    Repeat {
        hit_number: usize,
        is_specific: bool,
    },
}

impl BugNovelty {
    /// Whether this outcome should actively steer the search away from its
    /// triggering `(cell, action)` basin (an explicitly ignored known bug or a
    /// saturated repeat of an already-captured signature).
    pub const fn is_avoided(self) -> bool {
        matches!(
            self,
            Self::Ignored
                | Self::Repeat {
                    is_specific: true,
                    ..
                }
                | Self::Repeat {
                    hit_number: 3..,
                    is_specific: false,
                }
        )
    }

    /// Priority ordering when aggregating multiple distinct failures from one
    /// probe: `BrandNew` always wins over repeats/ignored findings so a known
    /// bug on the same trace never masks reward for a newly discovered bug.
    pub const fn priority(self) -> u8 {
        match self {
            Self::ExpectedEio => 0,
            Self::Ignored => 1,
            Self::Repeat {
                is_specific: true, ..
            }
            | Self::Repeat {
                hit_number: 3..,
                is_specific: false,
            } => 2,
            Self::Repeat { .. } => 3,
            Self::BrandNew => 4,
        }
    }
}

impl GlobalBugTabu {
    pub fn unique_signatures(&self) -> usize {
        self.sig_hits.len()
    }

    /// Add one normalized triage signature to the campaign's ignore/avoid list.
    pub fn add_ignored(&mut self, signature: impl Into<String>) {
        let sig = signature.into();
        if !sig.is_empty() {
            self.ignored_signatures.insert(sig);
        }
    }

    /// Add multiple normalized triage signatures to the ignore/avoid list.
    pub fn extend_ignored<I, S>(&mut self, signatures: I)
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        for s in signatures {
            self.add_ignored(s);
        }
    }

    pub fn is_ignored(&self, signature: &str) -> bool {
        self.ignored_signatures.contains(signature)
    }

    pub fn ignored_signatures(&self) -> &BTreeSet<String> {
        &self.ignored_signatures
    }

    pub fn ignored_hits(&self) -> usize {
        self.ignored_hits
    }

    pub fn is_specific(kind: &FailureKind, triage: &FailureTriage) -> bool {
        triage.oracle_tag.is_some()
            || triage.alert_template.is_some()
            || matches!(
                kind,
                FailureKind::PropertyViolated { .. }
                    | FailureKind::RequirementUnmet { .. }
                    | FailureKind::ServiceUnhealthy { .. }
                    | FailureKind::BusySpin { .. }
                    | FailureKind::NetworkStorm { .. }
            )
    }

    /// Record region avoidance hits across all actions in a triggering step
    /// (including `k >= 2` compound partners).
    pub fn record_region_avoidance(
        &mut self,
        cell: ResidualCellKey,
        actions: &[DiscreteActionKey],
        is_specific: bool,
        weight: u32,
    ) {
        let w = weight.max(1);
        for action in actions {
            let entry = self
                .region_hits
                .entry((cell, action.clone()))
                .or_insert((0, is_specific));
            entry.0 = entry.0.saturating_add(w);
            entry.1 |= is_specific;
        }
    }

    /// Record a failure signature and optional triggering `(cell, action)` region.
    pub fn record(
        &mut self,
        kind: &FailureKind,
        triage: &FailureTriage,
        region: Option<(ResidualCellKey, DiscreteActionKey)>,
        found_new_non_bug_features: bool,
    ) -> BugNovelty {
        if triage.class == FailureClass::ExpectedFailStopOnEio {
            return BugNovelty::ExpectedEio;
        }
        if self.ignored_signatures.contains(&triage.signature) {
            self.ignored_hits = self.ignored_hits.saturating_add(1);
            if let Some(reg) = region {
                let entry = self.region_hits.entry(reg).or_insert((0, true));
                entry.0 = entry.0.saturating_add(2);
                entry.1 = true;
            }
            return BugNovelty::Ignored;
        }
        let is_specific = Self::is_specific(kind, triage);
        let count = self.sig_hits.entry(triage.signature.clone()).or_insert(0);
        *count += 1;
        let hit_number = *count;
        if hit_number > 1 && (is_specific || !found_new_non_bug_features) {
            if let Some(reg) = region {
                let entry = self.region_hits.entry(reg).or_insert((0, is_specific));
                entry.0 = entry.0.saturating_add(1);
                entry.1 |= is_specific;
            }
        }
        if hit_number == 1 {
            BugNovelty::BrandNew
        } else {
            BugNovelty::Repeat {
                hit_number,
                is_specific,
            }
        }
    }

    /// Soft deflation multiplier in `[0.01, 1.0]` for `(cell, action)`.
    pub fn region_multiplier(&self, cell: ResidualCellKey, action: &DiscreteActionKey) -> f64 {
        let Some(&(m, is_specific)) = self.region_hits.get(&(cell, action.clone())) else {
            return 1.0;
        };
        if is_specific {
            0.25_f64.powi(m.min(6) as i32)
        } else {
            // Coarse generic exit-code signature: Igor guard floors at 0.15.
            0.65_f64.powi(m.min(8) as i32).max(0.15)
        }
    }
}

/// Complete wave-synchronized knowledge base shared across all emitters.
#[derive(Clone, Debug, Default)]
pub struct KnowledgeBase {
    pub baselines: BTreeMap<u64, CleanSpineBaseline>,
    pub archive: SharedCellArchive,
    pub hierts: SharedHierTS,
    pub timing_gp: TimingGpPool,
    pub novelty: CounterfactualNovelty,
    pub bug_tabu: GlobalBugTabu,
    /// Campaign-wide deduplicated post-crash disk digests `(sim_seed, machine, sha256)`.
    pub seen_crash_disks: BTreeSet<(u64, MachineId, String)>,
    /// Epoch-crash queue of deduplicated work items discovered by preview passes.
    pub pending_crash_modes: Vec<PendingCrashWork>,
    /// Epochs already previewed `(sim_seed, machine, flush_ordinal)`.
    pub previewed_epochs: BTreeSet<(u64, MachineId, u64)>,
    /// Calibrated clean-reboot flush count per `(sim_seed, machine)` for Stage-B double-crash.
    pub boot_flush_baseline: BTreeMap<(u64, MachineId), u64>,
    pub total_crash_modes_previewed: usize,
    pub total_crash_boots_deduped: usize,
    pub total_noops_pruned: usize,
    pub total_pre_fork_snaps: usize,
}

/// One deduplicated post-crash disk recovery probe queued for `epoch-crash-sweep`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingCrashWork {
    pub sim_seed: u64,
    pub target: MachineId,
    pub peer_for_pace: Option<MachineId>,
    pub checkpoint_at_ns: u64,
    pub flush_ordinal: u64,
    pub flush_ordinal_from_checkpoint: u64,
    pub crash_at_ns: Option<u64>,
    pub mode: seedbox_driver::pv::CrashDiskMode,
    pub double_crash_flush_nth: Option<u64>,
    pub use_write_hold: bool,
    pub surviving_digest: String,
    pub dirty_sectors: u64,
}

/// Bounded scale-invariant reward `r_t in [0, 1]` for HierTS & timing GP.
pub fn compute_step_reward(
    bug: Option<BugNovelty>,
    score: &CounterfactualScore,
    admitted_new_cell: bool,
    interacted: bool,
) -> f64 {
    if let Some(b) = bug {
        return match b {
            BugNovelty::ExpectedEio | BugNovelty::Ignored => 0.0,
            BugNovelty::BrandNew => 1.0,
            BugNovelty::Repeat {
                hit_number,
                is_specific,
            } => {
                if !is_specific && hit_number == 2 {
                    0.20
                } else {
                    0.0
                }
            }
        };
    }
    if !interacted {
        return 0.0;
    }
    let nov_term = 0.65 * (1.0 - (-score.normalized_divergence / 1.25).exp());
    let cell_term = if admitted_new_cell { 0.15 } else { 0.0 };
    (nov_term + cell_term).clamp(0.0, 1.0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{faults::FaultKind, symmetry::OrbitRole};

    #[test]
    fn counterfactual_novelty_subtracts_clean_spine_and_decays_gently() {
        let mut base = CleanSpineBaseline::default();
        base.union_features.insert(100);
        base.per_depth_features.push(BTreeSet::from([100, 101]));

        let mut nov = CounterfactualNovelty::default();
        let (s1, div1) = nov.score_step(
            1,
            Some(&base),
            &BTreeSet::new(),
            &BTreeSet::from([100, 200]),
            &[],
            &[],
            &BTreeMap::new(),
            None,
            &[],
        );
        // Feature 100 was subtracted as baseline; feature 200 is newly divergent;
        // feature 101 was missing from B_0 so J_miss = 0.5.
        assert_eq!(s1.unseen_div_features, 1);
        assert!(div1.contains(&200) && !div1.contains(&100));
        assert!((s1.missing_baseline_ratio - 0.5).abs() < 1e-6);

        // Second step from a sibling seeing feature 200 still gets soft rarity > 0
        // (no binary 2.0 -> 0 cliff), while ancestor lineage excludes it.
        let (s2, _) = nov.score_step(
            1,
            Some(&base),
            &BTreeSet::new(),
            &BTreeSet::from([100, 200]),
            &[],
            &[],
            &BTreeMap::new(),
            None,
            &[],
        );
        assert!(s2.raw_divergence > 0.5);

        let (s_loop, _) = nov.score_step(
            2,
            Some(&base),
            &BTreeSet::from([200]),
            &BTreeSet::from([100, 200]),
            &[],
            &[],
            &BTreeMap::new(),
            None,
            &[],
        );
        assert_eq!(s_loop.unseen_div_features, 0);

        let nov_ro = nov.clone();
        let (s_mut, div_mut) = nov.score_step(
            1,
            Some(&base),
            &BTreeSet::new(),
            &BTreeSet::from([100, 200]),
            &[],
            &[],
            &BTreeMap::new(),
            None,
            &[],
        );
        let (s_ro, div_ro) = nov_ro.score_step_readonly(
            1,
            Some(&base),
            &BTreeSet::new(),
            &BTreeSet::from([100, 200]),
            &[],
            &[],
            &BTreeMap::new(),
            None,
            &[],
        );
        assert_eq!(div_mut, div_ro);
        assert!((s_mut.raw_divergence - s_ro.raw_divergence).abs() < 1e-12);
        assert!((s_mut.normalized_divergence - s_ro.normalized_divergence).abs() < 1e-12);
        assert_eq!(s_mut.unseen_div_features, s_ro.unseen_div_features);
        assert_eq!(s_mut.watermark_anomaly, s_ro.watermark_anomaly);
        assert_eq!(s_mut.new_pcs, s_ro.new_pcs);
    }

    #[test]
    fn igor_tabu_deflates_specific_strongly_and_floors_coarse_exit_codes() {
        let mut tabu = GlobalBugTabu::default();
        let cell = ResidualCellKey(7);
        let action = DiscreteActionKey::new(FaultKind::Crash, OrbitRole::Primary, "ev");
        let coarse_triage = FailureTriage {
            class: FailureClass::ZeroEioCrashOrUnavailable,
            oracle_tag: None,
            alert_template: None,
            injected_eio: false,
            signature: "oracle(1)::-::-".into(),
        };
        let coarse_kind = FailureKind::OracleFailed { code: 1 };
        for _ in 0..8 {
            tabu.record(
                &coarse_kind,
                &coarse_triage,
                Some((cell, action.clone())),
                false,
            );
        }
        assert!((tabu.region_multiplier(cell, &action) - 0.15).abs() < 1e-6);
        // A different event_class on the same (cell, kind, role) is not crushed.
        let other_ev = DiscreteActionKey::new(FaultKind::Crash, OrbitRole::Primary, "scene:orbit");
        assert!((tabu.region_multiplier(cell, &other_ev) - 1.0).abs() < 1e-6);

        let specific_triage = FailureTriage {
            class: FailureClass::ConsistencyOrDataLoss,
            oracle_tag: Some("LOST_WRITE".into()),
            alert_template: None,
            injected_eio: false,
            signature: "oracle(1)::LOST_WRITE::-".into(),
        };
        let cell2 = ResidualCellKey(8);
        for _ in 0..4 {
            tabu.record(
                &coarse_kind,
                &specific_triage,
                Some((cell2, action.clone())),
                false,
            );
        }
        assert!(tabu.region_multiplier(cell2, &action) < 0.05);
    }

    #[test]
    fn ignored_signatures_deflate_immediately_and_yield_zero_reward() {
        let mut tabu = GlobalBugTabu::default();
        let cell = ResidualCellKey(11);
        let action = DiscreteActionKey::new(FaultKind::Crash, OrbitRole::Primary, "ev");
        let known_sig = "prop(known_torn_write)::-::-";
        tabu.add_ignored(known_sig);
        assert!(tabu.is_ignored(known_sig));

        let known_triage = FailureTriage {
            class: FailureClass::PropertyViolation,
            oracle_tag: None,
            alert_template: None,
            injected_eio: false,
            signature: known_sig.into(),
        };
        let kind = FailureKind::PropertyViolated {
            property: "known_torn_write".into(),
        };
        let novelty = tabu.record(&kind, &known_triage, Some((cell, action.clone())), true);
        assert_eq!(novelty, BugNovelty::Ignored);
        assert!(novelty.is_avoided());
        assert_eq!(tabu.ignored_hits(), 1);
        assert_eq!(tabu.unique_signatures(), 0);
        // Immediate strong deflation (0.25^2 = 0.0625) on first ignored hit.
        assert!(tabu.region_multiplier(cell, &action) <= 0.0625 + 1e-9);
        assert_eq!(
            compute_step_reward(Some(novelty), &CounterfactualScore::default(), false, true),
            0.0
        );
        // BrandNew always outranks Ignored and Repeat in multi-failure aggregation.
        assert!(BugNovelty::BrandNew.priority() > BugNovelty::Ignored.priority());
        assert!(
            BugNovelty::BrandNew.priority()
                > BugNovelty::Repeat {
                    hit_number: 2,
                    is_specific: false,
                }
                .priority()
        );
    }

    #[test]
    fn specific_repeat_yields_zero_reward_while_coarse_gets_one_retry() {
        let score = CounterfactualScore::default();
        let spec_rep = BugNovelty::Repeat {
            hit_number: 2,
            is_specific: true,
        };
        assert!(spec_rep.is_avoided());
        assert_eq!(
            compute_step_reward(Some(spec_rep), &score, false, true),
            0.0
        );

        let coarse_rep2 = BugNovelty::Repeat {
            hit_number: 2,
            is_specific: false,
        };
        assert!(!coarse_rep2.is_avoided());
        assert!(compute_step_reward(Some(coarse_rep2), &score, false, true) > 0.0);

        let coarse_rep3 = BugNovelty::Repeat {
            hit_number: 3,
            is_specific: false,
        };
        assert!(coarse_rep3.is_avoided());
        assert_eq!(
            compute_step_reward(Some(coarse_rep3), &score, false, true),
            0.0
        );
    }
}
