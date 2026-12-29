//! Go-Explore Residual-State Cell Archive (`archive.rs`).
//!
//! Separates *transition novelty* (how loud a fault step was) from *residual
//! barrier state* (`ResidualCellKey`), so distinct transient faults that heal
//! back to the same quiescent cluster state collapse into one archive cell
//! rather than exhausting the bounded frontier.
use crate::{
    causal::CausalAnchor, coverage::Pc, hier_ts::DiscreteActionKey, links, signals::normalize_line,
    symmetry::OrbitPartition, Rng,
};
use seedbox_branch::{Entry, Program, Trace};
use seedbox_driver::driver::{Connection, MachineId, MachineState, WorldFootprint, WorldView};
use seedbox_machine::machine::{DiskTelemetry, Timestamp};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};

/// 64-bit role-canonical residual barrier state key (Go-Explore cell identity).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct ResidualCellKey(pub u64);

/// Cached barrier scene summary stored inside each `CellRecord` so
/// `CampaignPlanner::plan_wave` requires zero VM restores.
#[derive(Clone, Debug)]
pub struct SceneSummary {
    pub at: Timestamp,
    pub running: Vec<MachineId>,
    pub peers: Vec<MachineId>,
    pub connections: Vec<Connection>,
    pub min_latency_ns: u64,
    pub orbits: OrbitPartition,
    pub causal_anchors: Vec<CausalAnchor>,
}

impl Default for SceneSummary {
    fn default() -> Self {
        Self {
            at: Timestamp::from_nanos(0),
            running: Vec::new(),
            peers: Vec::new(),
            connections: Vec::new(),
            min_latency_ns: 0,
            orbits: OrbitPartition::default(),
            causal_anchors: Vec::new(),
        }
    }
}

/// PUCT + EcoFuzz statistics for one expanded discrete child action from a cell.
#[derive(Clone, Copy, Debug, Default)]
pub struct EdgeStats {
    pub visits: u32,
    pub in_flight: u32,
    pub reward_sum: f64,
    pub max_reward: f64,
    pub consecutive_dry: u32,
}

impl EdgeStats {
    pub fn record(&mut self, reward: f64, found_new: bool) {
        self.visits = self.visits.saturating_add(1);
        self.reward_sum += reward;
        if reward > self.max_reward {
            self.max_reward = reward;
        }
        if found_new {
            self.consecutive_dry = 0;
        } else {
            self.consecutive_dry = self.consecutive_dry.saturating_add(1);
        }
    }

    /// Record an avoided outcome (an ignored known signature or saturated
    /// repeat of an already-captured bug), decaying hit #1's `max_reward`
    /// hangover and immediately engaging EcoFuzz's exhaustion gate so PUCT
    /// moves budget to unexplored actions.
    pub fn record_avoid(&mut self) {
        self.visits = self.visits.saturating_add(1);
        self.max_reward *= 0.25;
        self.consecutive_dry = self.consecutive_dry.saturating_add(1).max(2);
    }

    pub fn puct_score(&self, parent_visits: u32, prior: f64, c_puct: f64) -> f64 {
        let q = if self.visits > 0 {
            let mean = self.reward_sum / f64::from(self.visits);
            0.6 * mean + 0.4 * self.max_reward
        } else {
            0.5
        };
        let bonus = c_puct * prior * (1.0 + f64::from(parent_visits)).sqrt()
            / (1.0 + f64::from(self.visits) + f64::from(self.in_flight));
        let raw = q + bonus;
        // EcoFuzz exhaustion gate: dry edges yield budget to live frontiers.
        if self.consecutive_dry >= 2 {
            raw * 0.10
        } else {
            raw
        }
    }
}

/// Lightweight, thread-independent archive cell (owns zero `Branch<Snapshot>`).
#[derive(Clone, Debug)]
pub struct CellRecord {
    pub key: ResidualCellKey,
    pub sim_seed: u64,
    pub topology_hash: u64,
    pub pinned_root: bool,
    /// Complete external `Program` prefix from `t = 0` reaching this state.
    pub program_prefix: Program,
    /// Ancestor lineage feature hashes (NGU episodic deduplication).
    pub lineage_features: BTreeSet<u64>,
    pub scene: SceneSummary,
    pub depth: usize,
    pub fault_spans: usize,
    pub arrival_div: f64,
    /// Exponential moving average of *outgoing* child productivity.
    pub ema_yield: f64,
    pub has_watermark_anomaly: bool,
    /// Last timing coordinate that yielded a high near-miss watermark here.
    pub near_miss_timing: Option<[f64; 2]>,
    pub times_seen: u32,
    pub times_chosen: u32,
    pub times_chosen_since_new: u32,
    /// WU-UCT in-flight unobserved slot count for the current wave.
    pub in_flight: u32,
    pub children: BTreeMap<DiscreteActionKey, EdgeStats>,
}

/// Inputs required to hash a 6-tuple symmetry-canonical `ResidualCellKey`.
pub struct ResidualHashInput<'a> {
    pub view: &'a WorldView,
    pub orbits: &'a OrbitPartition,
    pub active_cuts: &'a BTreeSet<(MachineId, MachineId)>,
    pub connections: &'a [Connection],
    pub footprint: Option<&'a WorldFootprint>,
    pub prev_footprint: Option<&'a WorldFootprint>,
    pub trace: &'a Trace,
    /// Lower-bound trace record index guaranteed <= every record with
    /// `at >= tail_since_ns`, allowing `Trace::since` to skip earlier blocks.
    pub trace_scan_from: usize,
    pub tail_since_ns: u64,
    pub clean_baseline_features: &'a BTreeSet<u64>,
    pub missing_baseline_ratio: f64,
    pub metrics_before: &'a BTreeMap<String, i64>,
    pub metrics_after: &'a BTreeMap<String, i64>,
    pub disk_telemetry: &'a BTreeMap<MachineId, DiskTelemetry>,
    pub non_baseline_pcs: &'a [Pc],
}

/// Compute `(ResidualCellKey, topology_hash)` strictly from role-canonical
/// barrier state, stripping `MachineId` indices so symmetric replicas and
/// healed transient faults collapse cleanly.
pub fn compute_residual_cell_key(input: &ResidualHashInput<'_>) -> (ResidualCellKey, u64) {
    let mut h = Sha256::new();
    h.update(b"seedbox-residual-cell-v2\0");

    // 1. Topology(s)
    let mut topo_h = Sha256::new();
    topo_h.update(b"topo\0");
    let mut cut_deg: BTreeMap<MachineId, u64> = BTreeMap::new();
    for &(a, b) in input.active_cuts {
        *cut_deg.entry(a).or_default() += 1;
        *cut_deg.entry(b).or_default() += 1;
    }
    let mut topo_nodes: Vec<(String, u8, u8)> = Vec::new();
    for m in &input.view.machines {
        if m.id == MachineId::ORACLE {
            continue;
        }
        let tier = links::service_kind(m.name.as_deref().unwrap_or("?")).to_owned();
        let st = match m.state {
            MachineState::Running => 0,
            MachineState::Paused => 1,
            MachineState::Down => 2,
            MachineState::Stopped => 3,
            MachineState::Frozen => 4,
            MachineState::Exited(_) => 5,
            _ => 6,
        };
        let deg_b = bucket_small(cut_deg.get(&m.id).copied().unwrap_or(0));
        topo_nodes.push((tier, st, deg_b));
    }
    topo_nodes.sort();
    for (tier, st, deg_b) in &topo_nodes {
        topo_h.update(tier.as_bytes());
        topo_h.update([0, *st, *deg_b]);
    }
    // Connected component sizes under symmetric reachability (undirected non-cut).
    let comp_sizes = partition_component_sizes(input.view, input.active_cuts);
    for sz in &comp_sizes {
        topo_h.update((*sz as u32).to_le_bytes());
    }
    topo_h.update([u8::from(!input.view.handles.is_empty())]);
    let topo_digest = topo_h.finalize();
    let topology_hash = u64::from_le_bytes(topo_digest[..8].try_into().expect("8 bytes"));
    h.update(topo_digest);

    // 2. RoleComm(s)
    let mut name_to_id: BTreeMap<&str, MachineId> = BTreeMap::new();
    for m in &input.view.machines {
        if let Some(name) = m.name.as_deref() {
            name_to_id.insert(name, m.id);
        }
    }
    let mut peer_conns: BTreeMap<MachineId, u64> = BTreeMap::new();
    let mut has_oracle: BTreeSet<MachineId> = BTreeSet::new();
    for c in input.connections {
        let from_id = name_to_id.get(c.from.as_str()).copied();
        let to_id = name_to_id.get(c.to.as_str()).copied();
        match (from_id, to_id) {
            (Some(f), Some(t)) if f == MachineId::ORACLE => {
                has_oracle.insert(t);
            }
            (Some(f), Some(t)) if t == MachineId::ORACLE => {
                has_oracle.insert(f);
            }
            (Some(f), Some(t)) => {
                *peer_conns.entry(f).or_default() += 1;
                *peer_conns.entry(t).or_default() += 1;
            }
            _ => {}
        }
    }
    let mut role_comm: Vec<(String, u8, u8, u8)> = Vec::new();
    for m in &input.view.machines {
        if m.id == MachineId::ORACLE {
            continue;
        }
        let tier = links::service_kind(m.name.as_deref().unwrap_or("?")).to_owned();
        let role = input.orbits.role_of(m.id) as u8;
        let conn_b = bucket_small(peer_conns.get(&m.id).copied().unwrap_or(0));
        let orc = u8::from(has_oracle.contains(&m.id));
        role_comm.push((tier, role, conn_b, orc));
    }
    role_comm.sort();
    h.update(b"rolecomm\0");
    for (tier, r, cb, o) in role_comm {
        h.update(tier.as_bytes());
        h.update([0, r, cb, o]);
    }

    // 3. ResidualFootprint(s) — strictly non-cumulative step/barrier quantities!
    h.update(b"fp\0");
    if let Some(fp) = input.footprint {
        let in_flight_b = bucket_small(fp.in_flight_frames as u64);
        let step_imbalance = step_tx_imbalance_log2(fp, input.prev_footprint);
        let cpu_skew = step_cpu_skew_bucket(fp, input.prev_footprint);
        h.update([in_flight_b, step_imbalance, cpu_skew]);
    }

    // 4. TailBehavior(s) — final 250ms non-baseline templates + J_miss + metrics sign
    h.update(b"tail\0");
    let mut tail_templates: BTreeSet<(String, u8, String)> = BTreeSet::new();
    for rec in input.trace.since(input.trace_scan_from) {
        if rec.at.as_nanos() < input.tail_since_ns {
            continue;
        }
        let Some(m) = rec.machine else { continue };
        if m == MachineId::ORACLE {
            continue;
        }
        if let Entry::Line { text, .. } = &rec.entry {
            let norm = normalize_line(text.as_str());
            if norm.is_empty() {
                continue;
            }
            let h_line = quick_template_hash(&norm);
            if !input.clean_baseline_features.contains(&h_line) {
                let tier = input.orbits.tier_of(m).to_owned();
                let role = input.orbits.role_of(m) as u8;
                tail_templates.insert((tier, role, norm));
            }
        }
    }
    for (tier, role, tmpl) in tail_templates.into_iter().take(16) {
        h.update(tier.as_bytes());
        h.update([0, role]);
        h.update(tmpl.as_bytes());
        h.update([0]);
    }
    let j_quartile = ((input.missing_baseline_ratio.clamp(0.0, 1.0) * 4.0) as u8).min(3);
    h.update([j_quartile]);
    for (k, &after_v) in input.metrics_after {
        let before_v = input.metrics_before.get(k).copied().unwrap_or(0);
        let sign: u8 = match after_v.cmp(&before_v) {
            std::cmp::Ordering::Less => 0,
            std::cmp::Ordering::Equal => 1,
            std::cmp::Ordering::Greater => 2,
        };
        h.update(k.as_bytes());
        h.update([0, sign]);
    }

    // 5. DiskClass(s) — per-tier durable-digest equality partition + unflushed bucket
    h.update(b"disk\0");
    if !input.disk_telemetry.is_empty() {
        let mut by_tier_digests: BTreeMap<String, BTreeMap<String, usize>> = BTreeMap::new();
        let mut unflushed_multiset: Vec<(String, u8, u8)> = Vec::new();
        for (&m, dt) in input.disk_telemetry {
            let tier = input.orbits.tier_of(m).to_owned();
            if let Some(d) = &dt.durable_digest {
                *by_tier_digests
                    .entry(tier.clone())
                    .or_default()
                    .entry(d.clone())
                    .or_default() += 1;
            }
            let unf_b = match dt.current_unflushed_sectors {
                0 => 0,
                1..=7 => 1,
                _ => 2,
            };
            unflushed_multiset.push((tier, input.orbits.role_of(m) as u8, unf_b));
        }
        for (tier, groups) in by_tier_digests {
            let mut sizes: Vec<usize> = groups.into_values().collect();
            sizes.sort_unstable();
            h.update(tier.as_bytes());
            h.update([0]);
            for sz in sizes {
                h.update((sz as u32).to_le_bytes());
            }
        }
        unflushed_multiset.sort();
        for (tier, role, ub) in unflushed_multiset {
            h.update(tier.as_bytes());
            h.update([0, role, ub]);
        }
    }

    // 6. CodeMilestone(s) — log2 count bucket + top-2 deterministic non-baseline PCs
    h.update(b"pc\0");
    if !input.non_baseline_pcs.is_empty() {
        let b = bucket_small(input.non_baseline_pcs.len() as u64);
        h.update([b]);
        let mut sorted: Vec<Pc> = input.non_baseline_pcs.to_vec();
        sorted.sort_unstable();
        sorted.dedup();
        for &(m, off) in sorted.iter().take(2) {
            h.update(m.to_le_bytes());
            h.update(off.to_le_bytes());
        }
    }

    let digest = h.finalize();
    let key = u64::from_le_bytes(digest[..8].try_into().expect("8 bytes"));
    (ResidualCellKey(key), topology_hash)
}

fn quick_template_hash(norm: &str) -> u64 {
    let mut h = Sha256::new();
    h.update(b"tmpl\0");
    h.update(norm.as_bytes());
    u64::from_le_bytes(h.finalize()[..8].try_into().expect("8 bytes"))
}

fn bucket_small(n: u64) -> u8 {
    match n {
        0 => 0,
        1 => 1,
        2..=3 => 2,
        4..=15 => 3,
        16..=63 => 4,
        _ => 5,
    }
}

fn step_tx_imbalance_log2(cur: &WorldFootprint, prev: Option<&WorldFootprint>) -> u8 {
    let mut lo = u64::MAX;
    let mut hi = 0u64;
    let mut count = 0usize;
    for (idx, &sent) in cur.per_machine_sent.iter().enumerate() {
        if idx == MachineId::ORACLE.index() {
            continue;
        }
        let base = prev
            .and_then(|p| p.per_machine_sent.get(idx).copied())
            .unwrap_or(0);
        let d = sent.saturating_sub(base);
        lo = lo.min(d);
        hi = hi.max(d);
        count += 1;
    }
    if count < 2 || hi <= lo {
        0
    } else {
        bucket_small(hi - lo)
    }
}

fn step_cpu_skew_bucket(cur: &WorldFootprint, prev: Option<&WorldFootprint>) -> u8 {
    let mut vals = Vec::new();
    for (idx, &cpu) in cur.per_machine_active_cpu_ns.iter().enumerate() {
        if idx == MachineId::ORACLE.index() {
            continue;
        }
        let base = prev
            .and_then(|p| p.per_machine_active_cpu_ns.get(idx).copied())
            .unwrap_or(0);
        vals.push(cpu.saturating_sub(base));
    }
    if vals.len() < 2 {
        return 0;
    }
    let min = *vals.iter().min().unwrap_or(&0);
    let max = *vals.iter().max().unwrap_or(&0);
    if max <= min.saturating_mul(2).saturating_add(1_000_000) {
        0
    } else if max <= min.saturating_mul(5).saturating_add(5_000_000) {
        1
    } else {
        2
    }
}

fn partition_component_sizes(
    view: &WorldView,
    cuts: &BTreeSet<(MachineId, MachineId)>,
) -> Vec<usize> {
    let live: Vec<MachineId> = view
        .machines
        .iter()
        .filter(|m| m.id != MachineId::ORACLE && m.state == MachineState::Running)
        .map(|m| m.id)
        .collect();
    let mut visited: BTreeSet<MachineId> = BTreeSet::new();
    let mut sizes = Vec::new();
    for &start in &live {
        if !visited.insert(start) {
            continue;
        }
        let mut stack = vec![start];
        let mut sz = 0usize;
        while let Some(u) = stack.pop() {
            sz += 1;
            for &v in &live {
                if !visited.contains(&v) && !cuts.contains(&(u, v)) && !cuts.contains(&(v, u)) {
                    visited.insert(v);
                    stack.push(v);
                }
            }
        }
        sizes.push(sz);
    }
    sizes.sort_unstable();
    sizes
}

/// Bounded Go-Explore residual cell archive shared across all wave slots.
#[derive(Clone, Debug, Default)]
pub struct SharedCellArchive {
    cells: BTreeMap<(u64, ResidualCellKey), CellRecord>,
    /// Global encounter counts per cell key (monotone across replacements/evictions).
    seen_counts: BTreeMap<ResidualCellKey, u32>,
    pub total_admitted: usize,
    pub total_replaced: usize,
    pub total_evicted: usize,
}

/// Result of proposing a newly reached child state into the archive.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AdmitOutcome {
    NewCell,
    ReplacedShorterOrBetter,
    CollapsedDuplicate,
    RejectedFull,
}

impl SharedCellArchive {
    pub fn len(&self) -> usize {
        self.cells.len()
    }

    pub fn is_empty(&self) -> bool {
        self.cells.is_empty()
    }

    pub fn unique_cells_ever(&self) -> usize {
        self.seen_counts.len()
    }

    pub fn get(&self, sim_seed: u64, key: ResidualCellKey) -> Option<&CellRecord> {
        self.cells.get(&(sim_seed, key))
    }

    pub fn get_mut(&mut self, sim_seed: u64, key: ResidualCellKey) -> Option<&mut CellRecord> {
        self.cells.get_mut(&(sim_seed, key))
    }

    pub fn values(&self) -> impl Iterator<Item = &CellRecord> {
        self.cells.values()
    }

    /// Pin a post-ready clean root cell (never evicted).
    pub fn insert_root(&mut self, mut record: CellRecord) {
        record.pinned_root = true;
        record.times_seen = record.times_seen.max(1);
        *self.seen_counts.entry(record.key).or_default() += 1;
        self.cells.insert((record.sim_seed, record.key), record);
    }

    /// Propose `candidate` under current stage archive cap `cap`.
    pub fn admit(&mut self, mut candidate: CellRecord, cap: usize) -> AdmitOutcome {
        let seen = self.seen_counts.entry(candidate.key).or_default();
        *seen = seen.saturating_add(1);
        let global_seen = *seen;
        candidate.times_seen = global_seen;

        let map_key = (candidate.sim_seed, candidate.key);
        if let Some(existing) = self.cells.get_mut(&map_key) {
            existing.times_seen = global_seen;
            if candidate.has_watermark_anomaly && candidate.near_miss_timing.is_some() {
                existing.has_watermark_anomaly = true;
                existing.near_miss_timing = candidate.near_miss_timing;
            }
            let strictly_better = candidate.depth < existing.depth
                || (candidate.depth == existing.depth
                    && candidate.fault_spans < existing.fault_spans)
                || (candidate.depth == existing.depth
                    && candidate.fault_spans == existing.fault_spans
                    && candidate.arrival_div > existing.arrival_div + 0.25);
            if strictly_better && !existing.pinned_root {
                existing.program_prefix = candidate.program_prefix;
                existing.lineage_features = candidate.lineage_features;
                existing.scene = candidate.scene;
                existing.depth = candidate.depth;
                existing.fault_spans = candidate.fault_spans;
                existing.arrival_div = candidate.arrival_div;
                existing.times_chosen_since_new /= 2;
                self.total_replaced += 1;
                return AdmitOutcome::ReplacedShorterOrBetter;
            }
            return AdmitOutcome::CollapsedDuplicate;
        }

        if self.cells.len() >= cap.max(1) {
            let candidate_ret =
                self.retention_score(&candidate, &self.depth_counts(), &self.topo_counts());
            let Some((victim_key, victim_ret)) = self.weakest_unpinned() else {
                return AdmitOutcome::RejectedFull;
            };
            if candidate_ret <= victim_ret {
                return AdmitOutcome::RejectedFull;
            }
            self.cells.remove(&victim_key);
            self.total_evicted += 1;
        }
        self.cells.insert(map_key, candidate);
        self.total_admitted += 1;
        AdmitOutcome::NewCell
    }

    /// Update parent productivity counters after a child rollout commits.
    pub fn credit_parent(
        &mut self,
        sim_seed: u64,
        parent_key: ResidualCellKey,
        child_norm_div: f64,
        discovered_new: bool,
    ) {
        if let Some(p) = self.cells.get_mut(&(sim_seed, parent_key)) {
            p.times_chosen = p.times_chosen.saturating_add(1);
            p.in_flight = p.in_flight.saturating_sub(1);
            p.ema_yield = 0.65 * p.ema_yield + 0.35 * child_norm_div;
            if discovered_new {
                p.times_chosen_since_new = 0;
            } else {
                p.times_chosen_since_new = p.times_chosen_since_new.saturating_add(1);
            }
        }
    }

    /// Select one eligible parent cell (`depth < max_depth`, `sim_seed` in
    /// `active_seeds`) proportionally to its Go-Explore + WU-UCT weight `W(c)`,
    /// and increment `in_flight` immediately.
    pub fn select_parent(
        &mut self,
        active_seeds: &[u64],
        max_depth: usize,
        rng: &mut Rng,
    ) -> Option<(u64, ResidualCellKey)> {
        let depth_counts = self.depth_counts();
        let mut weighted: Vec<((u64, ResidualCellKey), f64)> = Vec::new();
        let mut total_w = 0.0f64;
        for (&k, c) in &self.cells {
            if c.depth >= max_depth || !active_seeds.contains(&c.sim_seed) {
                continue;
            }
            if c.scene.running.is_empty() {
                continue;
            }
            let n_d = (*depth_counts.get(&c.depth).unwrap_or(&1)).max(1) as f64;
            let recovery_bonus = if c.depth > 0 && !c.scene.causal_anchors.is_empty() {
                0.75
            } else {
                0.0
            };
            // Encourage rapid deepening of novel, unexpanded depth-1/2 trajectories
            // (matching Atlas's depth-first trajectory escalation on small budgets).
            let deepen_bonus = if c.depth > 0 && c.times_chosen == 0 && c.in_flight == 0 {
                1.25 * (c.depth as f64) * (0.5 + c.arrival_div.min(1.5))
            } else {
                0.0
            };
            let num = 1.0
                + 2.0 * c.ema_yield
                + if c.has_watermark_anomaly { 0.75 } else { 0.0 }
                + recovery_bonus
                + deepen_bonus;
            let denom = (1.0 + f64::from(c.times_seen)).sqrt()
                * (1.0 + f64::from(c.times_chosen) + f64::from(c.in_flight)).sqrt()
                * (1.0 + f64::from(c.times_chosen_since_new)).powf(1.5)
                * n_d.sqrt();
            let w = (num / denom).max(1e-6);
            total_w += w;
            weighted.push((k, w));
        }
        if weighted.is_empty() {
            return None;
        }
        let u = (rng.next_u64() as f64 / (u64::MAX as f64 + 1.0)) * total_w;
        let mut acc = 0.0;
        let mut chosen = weighted.last().unwrap().0;
        for (k, w) in weighted {
            acc += w;
            if u <= acc {
                chosen = k;
                break;
            }
        }
        if let Some(c) = self.cells.get_mut(&chosen) {
            c.in_flight = c.in_flight.saturating_add(1);
        }
        Some(chosen)
    }

    /// Return recent near-miss watermark timing coordinates for Stage IV GP refinement.
    pub fn near_miss_timings(&self) -> Vec<[f64; 2]> {
        self.cells
            .values()
            .filter_map(|c| {
                c.has_watermark_anomaly
                    .then_some(c.near_miss_timing)
                    .flatten()
            })
            .take(4)
            .collect()
    }

    fn depth_counts(&self) -> BTreeMap<usize, usize> {
        let mut map = BTreeMap::new();
        for c in self.cells.values() {
            *map.entry(c.depth).or_default() += 1;
        }
        map
    }

    fn topo_counts(&self) -> BTreeMap<u64, usize> {
        let mut map = BTreeMap::new();
        for c in self.cells.values() {
            *map.entry(c.topology_hash).or_default() += 1;
        }
        map
    }

    fn retention_score(
        &self,
        c: &CellRecord,
        depth_counts: &BTreeMap<usize, usize>,
        topo_counts: &BTreeMap<u64, usize>,
    ) -> f64 {
        let base = (1.0 + 2.0 * c.ema_yield + if c.has_watermark_anomaly { 0.75 } else { 0.0 })
            / ((1.0 + f64::from(c.times_seen)).sqrt()
                * (1.0 + f64::from(c.times_chosen_since_new)).powf(1.5));
        let depth_shield = if depth_counts.get(&c.depth).copied().unwrap_or(0) <= 1 {
            2.0
        } else {
            0.0
        };
        let topo_shield = if topo_counts.get(&c.topology_hash).copied().unwrap_or(0) <= 1 {
            2.0
        } else {
            0.0
        };
        base + depth_shield + topo_shield
    }

    fn weakest_unpinned(&self) -> Option<((u64, ResidualCellKey), f64)> {
        let depth_counts = self.depth_counts();
        let topo_counts = self.topo_counts();
        self.cells
            .iter()
            .filter(|(_, c)| !c.pinned_root)
            .map(|(&k, c)| (k, self.retention_score(c, &depth_counts, &topo_counts)))
            .min_by(|a, b| a.1.total_cmp(&b.1).then_with(|| a.0.cmp(&b.0)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dummy_cell(key: u64, depth: usize, spans: usize, div: f64, topo: u64) -> CellRecord {
        CellRecord {
            key: ResidualCellKey(key),
            sim_seed: 1,
            topology_hash: topo,
            pinned_root: false,
            program_prefix: Program::default(),
            lineage_features: BTreeSet::new(),
            scene: SceneSummary {
                running: vec![MachineId::at(1)],
                ..Default::default()
            },
            depth,
            fault_spans: spans,
            arrival_div: div,
            ema_yield: 0.5,
            has_watermark_anomaly: false,
            near_miss_timing: None,
            times_seen: 1,
            times_chosen: 0,
            times_chosen_since_new: 0,
            in_flight: 0,
            children: BTreeMap::new(),
        }
    }

    #[test]
    fn healed_duplicate_cells_collapse_and_keep_shallower_representative() {
        let mut archive = SharedCellArchive::default();
        archive.insert_root(dummy_cell(0, 0, 0, 0.0, 1));
        assert_eq!(
            archive.admit(dummy_cell(42, 2, 2, 1.0, 2), 4),
            AdmitOutcome::NewCell
        );
        // Same residual key at deeper depth collapses without taking a second slot.
        assert_eq!(
            archive.admit(dummy_cell(42, 3, 3, 2.0, 2), 4),
            AdmitOutcome::CollapsedDuplicate
        );
        assert_eq!(archive.len(), 2);
        // Shallower path to same cell replaces stored prefix while preserving times_seen.
        assert_eq!(
            archive.admit(dummy_cell(42, 1, 1, 0.5, 2), 4),
            AdmitOutcome::ReplacedShorterOrBetter
        );
        let c = archive.get(1, ResidualCellKey(42)).unwrap();
        assert_eq!(c.depth, 1);
        assert_eq!(c.times_seen, 3);
    }

    #[test]
    fn eviction_never_drops_pinned_root_and_protects_unique_depth_topology() {
        let mut archive = SharedCellArchive::default();
        archive.insert_root(dummy_cell(0, 0, 0, 0.0, 10));
        archive.admit(dummy_cell(1, 1, 1, 0.2, 20), 3);
        archive.admit(dummy_cell(2, 1, 1, 0.2, 20), 3);
        // Exhaust cell 2 so it becomes weakest unpinned.
        archive.credit_parent(1, ResidualCellKey(2), 0.0, false);
        archive.credit_parent(1, ResidualCellKey(2), 0.0, false);
        let outcome = archive.admit(dummy_cell(3, 2, 2, 0.8, 30), 3);
        assert_eq!(outcome, AdmitOutcome::NewCell);
        assert!(archive.get(1, ResidualCellKey(0)).is_some());
        assert!(archive.get(1, ResidualCellKey(2)).is_none());
        assert!(archive.get(1, ResidualCellKey(3)).is_some());
    }
}
