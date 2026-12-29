//! Passive deterministic wave coordinator (`CampaignPlanner`).
//!
//! Owns zero threads, zero VM handles, zero I/O, and zero host clocks.
//! Produces deterministic `WavePlan`s of width `W_r` (strictly independent of
//! host `--lanes`) and merges `SlotOutcome`s and wave-(r-1) `AuxOutcome`s in
//! canonical order at each wave barrier.
use crate::{
    archive::{AdmitOutcome, CellRecord, ResidualCellKey},
    causal::{CausalAnchor, CausalGraph, FaultInteraction},
    effort::{CurriculumConfig, EscalationStage, WaveStage},
    faults::{build_fault_with_connections, FaultKind, FaultSpan},
    hier_ts::DiscreteActionKey,
    knowledge::{
        compute_step_reward, BugNovelty, CleanSpineBaseline, CounterfactualScore, KnowledgeBase,
        PendingCrashWork,
    },
    symmetry::OrbitRole,
    timing_gp::{decode_log_duration_ns, decode_log_offset_ns},
    triage_failure, Failure, Rng,
};
use seedbox_branch::{Input, Program};
use seedbox_driver::{
    driver::{InputKey, MachineId},
    pv::CrashDiskMode,
};
use seedbox_machine::machine::Timestamp;
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    time::Duration,
};

/// Active portfolio emitters in `seedbox-search` v2.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum EmitterKind {
    CausalTree,
    CrashSweep,
    Plain,
}

impl EmitterKind {
    pub fn parse_list(spec: &str) -> Result<Vec<Self>, String> {
        let trimmed = spec.trim();
        if trimmed.eq_ignore_ascii_case("portfolio") || trimmed.eq_ignore_ascii_case("all") {
            return Ok(vec![Self::CausalTree, Self::CrashSweep, Self::Plain]);
        }
        let mut out = Vec::new();
        for tok in trimmed.split(',') {
            let item = tok.trim().to_ascii_lowercase();
            if item.is_empty() {
                continue;
            }
            let emitter = match item.as_str() {
                "causal-tree" | "tree" | "explore" => Self::CausalTree,
                "crash-sweep" | "epoch-crash-sweep" => Self::CrashSweep,
                "plain" => Self::Plain,
                "scout" | "reallocate" | "realloc" | "chain" | "depth2" | "explore-pc-bandit"
                | "pc-bandit" => {
                    return Err(format!(
                        "legacy arm `{item}` has been replaced by `causal-tree` (use `--arms portfolio` or `--arms causal-tree,crash-sweep,plain`)"
                    ))
                }
                other => {
                    return Err(format!(
                        "unknown arm `{other}` (expected causal-tree, crash-sweep, plain, or portfolio)"
                    ))
                }
            };
            if !out.contains(&emitter) {
                out.push(emitter);
            }
        }
        if out.is_empty() {
            return Err("arms list cannot be empty".into());
        }
        Ok(out)
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::CausalTree => "causal-tree",
            Self::CrashSweep => "crash-sweep",
            Self::Plain => "plain",
        }
    }
}

/// Deterministic work specification for one `epoch-crash-sweep` wave slot.
#[derive(Clone, Debug)]
pub enum CrashEpochTask {
    /// Step A: hold pre-flush epoch, crash cleanly, preview candidate modes on
    /// host `Store`, and deduplicate surviving digests before any recovery boot.
    PreviewEpoch {
        target: MachineId,
        peer_for_pace: Option<MachineId>,
        checkpoint_at_ns: u64,
        flush_ordinal: u64,
        flush_ordinal_from_checkpoint: u64,
        crash_at_ns: Option<u64>,
        dirty_sectors: u64,
        candidate_modes: Vec<CrashDiskMode>,
        use_write_hold: bool,
    },
    /// Step B: boot recovery VM for one unique deduplicated post-crash disk.
    RunMode(PendingCrashWork),
}

/// Concrete deterministic work item for one slot inside a wave.
#[derive(Clone, Debug)]
#[allow(clippy::large_enum_variant)]
pub enum SlotOperation {
    /// Lazily build `CleanSpineBaseline` for a newly unlocked `sim_seed`.
    PrimeCleanSeed {
        sim_seed: u64,
        horizon: Duration,
        step_window: Duration,
    },
    /// Unified `causal-tree` step from an archived residual cell.
    TreeProbe {
        parent_cell: ResidualCellKey,
        program_prefix: Program,
        rewind_to: Timestamp,
        action_keys: Vec<DiscreteActionKey>,
        timing_coords: Vec<[f64; 2]>,
        spans: Vec<FaultSpan>,
        fault_kinds: Vec<FaultKind>,
        span_actions: Vec<(InputKey, DiscreteActionKey)>,
        step_window: Duration,
        run_recovery_screen: bool,
        judge_at_end: bool,
        snapped: bool,
    },
    /// Pre-flush block-request epoch preview or deduplicated recovery boot.
    CrashEpochProbe(CrashEpochTask),
    /// Unguided uniform random probe from the post-ready root.
    PlainProbe {
        fault_at: Timestamp,
        target: MachineId,
        kind: FaultKind,
        span: FaultSpan,
        probe_window: Duration,
    },
}

/// One deterministic slot in `WavePlan`.
#[derive(Clone, Debug)]
pub struct SlotSpec {
    pub round: usize,
    pub slot_id: usize,
    pub sim_seed: u64,
    pub emitter: EmitterKind,
    pub operation: SlotOperation,
}

/// Deterministic auxiliary job scheduled in wave `r + 1` for unique buckets
/// first discovered in wave `r`.
#[derive(Clone, Debug)]
pub struct ShrinkAuxJob {
    pub bucket_signature: String,
    pub discovered_round: usize,
    pub discovered_slot: usize,
    pub emitter: EmitterKind,
    pub sim_seed: u64,
    pub original_span_actions: Vec<(InputKey, DiscreteActionKey)>,
    pub failure: Failure,
    pub characterize_window: bool,
}

/// Complete deterministic plan for wave `round`.
#[derive(Clone, Debug)]
pub struct WavePlan {
    pub round: usize,
    pub stage: WaveStage,
    pub slots: Vec<SlotSpec>,
    pub aux_jobs: Vec<ShrinkAuxJob>,
}

/// Trigger-window width classification produced in Stage IV (`Effort::Max`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TriggerWindowSummary {
    pub offsets_ms: Vec<i64>,
    pub reproduced_count: usize,
    pub total_tested: usize,
    pub classification: String,
}

/// Result returned by a worker lane for one `SlotSpec`.
#[derive(Clone, Debug)]
pub struct SlotOutcome {
    pub round: usize,
    pub slot_id: usize,
    pub sim_seed: u64,
    pub emitter: EmitterKind,
    pub parent_cell: Option<ResidualCellKey>,
    pub action_keys: Vec<DiscreteActionKey>,
    pub timing_coords: Vec<[f64; 2]>,
    pub fault_kinds: Vec<FaultKind>,
    pub span_actions: Vec<(InputKey, DiscreteActionKey)>,
    pub decided: bool,
    pub interaction: FaultInteraction,
    pub score: CounterfactualScore,
    pub child_cell: Option<CellRecord>,
    pub failure: Option<Failure>,
    pub primed_baseline: Option<(CleanSpineBaseline, CellRecord)>,
    /// Modes previewed by `CrashEpochTask::PreviewEpoch`.
    pub previewed_modes: Vec<PendingCrashWork>,
    pub previewed_count: usize,
    pub previewed_epoch_key: Option<(u64, MachineId, u64)>,
    /// Optional clean-reboot flush count calibration observed on first `AllLost`.
    pub calibrated_boot_flushes: Option<(u64, MachineId, u64)>,
    pub wall_ms: f64,
}

/// Result returned by a worker lane for one `ShrinkAuxJob`.
#[derive(Clone, Debug)]
pub struct AuxOutcome {
    pub bucket_signature: String,
    pub discovered_round: usize,
    pub discovered_slot: usize,
    pub emitter: EmitterKind,
    pub sim_seed: u64,
    pub original_span_actions: Vec<(InputKey, DiscreteActionKey)>,
    pub shrunk_failure: Option<Failure>,
    pub shrunk_inputs: Option<usize>,
    pub retained_keys: BTreeSet<String>,
    pub cold_reproduced: Option<bool>,
    pub trigger_window: Option<TriggerWindowSummary>,
}

/// Summary of one committed wave (recorded in `HuntReport`).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WaveSummary {
    pub round: usize,
    pub stage: EscalationStage,
    pub wave_width: usize,
    pub slots_executed: usize,
    pub emitter_slots: BTreeMap<EmitterKind, usize>,
    #[serde(default)]
    pub emitter_new_cells: BTreeMap<EmitterKind, usize>,
    pub new_cells: usize,
    pub new_divergent_features: usize,
    pub new_buckets: usize,
    pub noops_pruned: usize,
    pub crash_boots_deduped: usize,
}

/// Per-emitter EMA utility state for the Autofz/BandFuzz round meta-scheduler.
#[derive(Clone, Copy, Debug)]
struct EmitterUtility {
    ema: f64,
    total_slots: usize,
    waves_since_plain: usize,
}

impl Default for EmitterUtility {
    fn default() -> Self {
        Self {
            ema: 1.0,
            total_slots: 0,
            waves_since_plain: 0,
        }
    }
}

/// Pure, passive, deterministic campaign planner.
pub struct CampaignPlanner {
    pub campaign_seed: u64,
    pub curriculum: CurriculumConfig,
    pub emitters: Vec<EmitterKind>,
    pub horizon: Duration,
    pub step_window: Duration,
    pub probe_window: Duration,
    pub fault_duration_min: Duration,
    pub fault_duration_max: Duration,
    pub kb: KnowledgeBase,
    pending_aux: Vec<ShrinkAuxJob>,
    emitter_stats: BTreeMap<EmitterKind, EmitterUtility>,
    pub round: usize,
    global_slot_seq: usize,
    pub stop_on_first_failure: bool,
    pub first_hit_seen: bool,
}

impl CampaignPlanner {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        campaign_seed: u64,
        curriculum: CurriculumConfig,
        emitters: Vec<EmitterKind>,
        horizon: Duration,
        step_window: Duration,
        probe_window: Duration,
        fault_duration_min: Duration,
        fault_duration_max: Duration,
        stop_on_first_failure: bool,
    ) -> Self {
        let mut emitter_stats = BTreeMap::new();
        for &e in &emitters {
            emitter_stats.insert(e, EmitterUtility::default());
        }
        Self {
            campaign_seed,
            curriculum,
            emitters,
            horizon,
            step_window,
            probe_window,
            fault_duration_min,
            fault_duration_max,
            kb: KnowledgeBase::default(),
            pending_aux: Vec::new(),
            emitter_stats,
            round: 0,
            global_slot_seq: 0,
            stop_on_first_failure,
            first_hit_seen: false,
        }
    }

    /// Seed the planner with the preflight clean-spine baseline & root cell so
    /// Stage I (`Effort::Low`) pays 0 extra baseline rollouts.
    pub fn seed_preflight(&mut self, baseline: CleanSpineBaseline, root_cell: CellRecord) {
        let sim_seed = baseline.sim_seed;
        self.kb.baselines.insert(sim_seed, baseline);
        self.kb.archive.insert_root(root_cell);
    }

    pub fn is_done(&self) -> bool {
        if self.stop_on_first_failure && self.first_hit_seen {
            return true;
        }
        self.curriculum
            .max_waves
            .is_some_and(|max_w| self.round >= max_w)
    }

    pub fn has_pending_aux(&self) -> bool {
        !self.pending_aux.is_empty()
    }

    pub fn take_pending_aux(&mut self) -> Vec<ShrinkAuxJob> {
        std::mem::take(&mut self.pending_aux)
    }

    /// Deterministically plan wave `self.round` with zero I/O and zero clocks.
    pub fn plan_wave(&mut self) -> WavePlan {
        let round = self.round;
        let stage = self.curriculum.stage_for_round(round);
        let active_seeds = self.curriculum.seeds.active_seeds(&stage);
        let fault_menu = self.curriculum.faults.resolve(&stage);
        let aux_jobs = std::mem::take(&mut self.pending_aux);

        let mut slots = Vec::with_capacity(stage.wave_width);
        let mut wave_in_flight_timings: BTreeMap<(FaultKind, OrbitRole), Vec<[f64; 2]>> =
            BTreeMap::new();
        let near_miss = if stage.enable_near_miss_refinement {
            self.kb.archive.near_miss_timings()
        } else {
            Vec::new()
        };

        // 1. Check whether any newly unlocked `sim_seed` needs lazy clean-spine priming.
        let unprimed: Vec<u64> = active_seeds
            .iter()
            .copied()
            .filter(|s| !self.kb.baselines.contains_key(s))
            .collect();
        for sim_seed in unprimed {
            if slots.len() >= stage.wave_width {
                break;
            }
            let slot_id = slots.len();
            slots.push(SlotSpec {
                round,
                slot_id,
                sim_seed,
                emitter: EmitterKind::CausalTree,
                operation: SlotOperation::PrimeCleanSeed {
                    sim_seed,
                    horizon: self.horizon,
                    step_window: self.step_window,
                },
            });
        }

        let primed_seeds: Vec<u64> = active_seeds
            .iter()
            .copied()
            .filter(|s| self.kb.baselines.contains_key(s))
            .collect();
        if primed_seeds.is_empty() {
            return WavePlan {
                round,
                stage,
                slots,
                aux_jobs,
            };
        }

        // 2. Allocate remaining wave slots across active emitters.
        let remaining = stage.wave_width.saturating_sub(slots.len());
        let emitter_plan = self.allocate_emitters(round, remaining, &stage, &primed_seeds);

        for emitter in emitter_plan {
            let slot_id = slots.len();
            let seq = self.global_slot_seq;
            self.global_slot_seq += 1;
            let mut rng = slot_rng(self.campaign_seed, round, slot_id);

            let maybe_spec = match emitter {
                EmitterKind::CrashSweep => {
                    self.plan_crash_slot(round, slot_id, &stage, &primed_seeds, &mut rng)
                }
                EmitterKind::Plain => {
                    self.plan_plain_slot(round, slot_id, &primed_seeds, &fault_menu, &mut rng)
                }
                EmitterKind::CausalTree => self.plan_tree_slot(
                    round,
                    slot_id,
                    seq,
                    &stage,
                    &primed_seeds,
                    &fault_menu,
                    &mut wave_in_flight_timings,
                    &near_miss,
                    &mut rng,
                ),
            };

            // If CrashSweep has no dirty epochs left (e.g. diskless cluster), yield cleanly to CausalTree.
            let spec = maybe_spec.or_else(|| {
                if self.emitters.contains(&EmitterKind::CausalTree) {
                    self.plan_tree_slot(
                        round,
                        slot_id,
                        seq,
                        &stage,
                        &primed_seeds,
                        &fault_menu,
                        &mut wave_in_flight_timings,
                        &near_miss,
                        &mut rng,
                    )
                } else {
                    self.plan_plain_slot(round, slot_id, &primed_seeds, &fault_menu, &mut rng)
                }
            });

            if let Some(s) = spec {
                slots.push(s);
            }
        }

        WavePlan {
            round,
            stage,
            slots,
            aux_jobs,
        }
    }

    /// Commit completed wave outcomes in canonical `slot_id` order (`0..W_r`).
    pub fn commit_wave(
        &mut self,
        mut outcomes: Vec<SlotOutcome>,
        mut aux_outcomes: Vec<AuxOutcome>,
    ) -> WaveSummary {
        let round = self.round;
        let stage = self.curriculum.stage_for_round(round);
        outcomes.sort_by_key(|o| o.slot_id);
        aux_outcomes.sort_by_key(|a| (a.discovered_round, a.discovered_slot));

        // 1. Apply wave-(r-1) ShrinkReport counterfactual credit first.
        for aux in &aux_outcomes {
            if !aux.retained_keys.is_empty() && !aux.original_span_actions.is_empty() {
                let bystanders: Vec<DiscreteActionKey> = aux
                    .original_span_actions
                    .iter()
                    .filter(|(k, _)| !aux.retained_keys.contains(k.as_str()))
                    .map(|(_, a)| a.clone())
                    .collect();
                if !bystanders.is_empty() {
                    let per_fault = 1.0 / aux.original_span_actions.len() as f64;
                    self.kb
                        .hierts
                        .apply_shrink_counterfactual(&bystanders, per_fault);
                }
            }
        }

        let mut emitter_slots: BTreeMap<EmitterKind, usize> = BTreeMap::new();
        let mut emitter_new_buckets: BTreeMap<EmitterKind, usize> = BTreeMap::new();
        let mut emitter_new_cells: BTreeMap<EmitterKind, usize> = BTreeMap::new();
        let mut emitter_new_feats: BTreeMap<EmitterKind, usize> = BTreeMap::new();
        let mut new_cells = 0usize;
        let mut new_divergent_features = 0usize;
        let mut new_buckets = 0usize;
        let mut noops_pruned = 0usize;
        let mut crash_boots_deduped = 0usize;

        for out in outcomes {
            *emitter_slots.entry(out.emitter).or_default() += 1;

            if let Some((baseline, root)) = out.primed_baseline {
                self.kb.baselines.insert(baseline.sim_seed, baseline);
                self.kb.archive.insert_root(root);
                continue;
            }
            if let Some(ep_key) = out.previewed_epoch_key {
                self.kb.previewed_epochs.insert(ep_key);
                self.kb.total_crash_modes_previewed += out.previewed_count;
                let mut admitted_modes = 0usize;
                for work in out.previewed_modes {
                    if self.kb.seen_crash_disks.insert((
                        work.sim_seed,
                        work.target,
                        work.surviving_digest.clone(),
                    )) {
                        self.kb.pending_crash_modes.push(work);
                        admitted_modes += 1;
                    }
                }
                let deduped = out.previewed_count.saturating_sub(admitted_modes);
                self.kb.total_crash_boots_deduped += deduped;
                crash_boots_deduped += deduped;
                continue;
            }
            if let Some((seed, machine, boot_flushes)) = out.calibrated_boot_flushes {
                self.kb
                    .boot_flush_baseline
                    .entry((seed, machine))
                    .or_insert(boot_flushes);
            }

            // Release WU-UCT in-flight counters on HierTS leaves.
            for action in &out.action_keys {
                self.kb.hierts.clear_in_flight(action);
            }

            if !out.interaction.interacted && out.failure.is_none() {
                noops_pruned += 1;
                self.kb.total_noops_pruned += 1;
            }

            // Process failure & Igor-aware soft tabu.
            let mut bug_novelty = None;
            if let Some(failure) = &out.failure {
                let triage = triage_failure(failure);
                let region = out
                    .parent_cell
                    .zip(out.action_keys.first())
                    .map(|(c, a)| (c, a.clone()));
                let bn = self.kb.bug_tabu.record(
                    &failure.kind,
                    &triage,
                    region,
                    out.score.unseen_div_features > 0,
                );
                if bn == BugNovelty::BrandNew {
                    new_buckets += 1;
                    *emitter_new_buckets.entry(out.emitter).or_default() += 1;
                    self.first_hit_seen = true;
                    // Schedule deterministic 1x shrink+verify AuxJob in wave r + 1.
                    self.pending_aux.push(ShrinkAuxJob {
                        bucket_signature: triage.signature,
                        discovered_round: out.round,
                        discovered_slot: out.slot_id,
                        emitter: out.emitter,
                        sim_seed: out.sim_seed,
                        original_span_actions: out.span_actions.clone(),
                        failure: failure.clone(),
                        characterize_window: stage.characterize_window,
                    });
                }
                bug_novelty = Some(bn);
            }

            // Admit healthy, interacting child cell into Go-Explore archive.
            let mut admitted_new = false;
            if out.failure.is_none() && out.interaction.interacted {
                if let Some(child) = out.child_cell {
                    self.kb.novelty.merge_committed_step(
                        child.depth,
                        &child.lineage_features,
                        out.score.raw_divergence,
                    );
                    let res = self.kb.archive.admit(child, stage.archive_cap);
                    if res == AdmitOutcome::NewCell {
                        admitted_new = true;
                        new_cells += 1;
                        *emitter_new_cells.entry(out.emitter).or_default() += 1;
                    }
                }
            }
            new_divergent_features += out.score.unseen_div_features;
            *emitter_new_feats.entry(out.emitter).or_default() += out.score.unseen_div_features;

            // Compute bounded reward & update HierTS, PUCT edges, Ridge, Timing GP.
            let reward = compute_step_reward(
                bug_novelty,
                &out.score,
                admitted_new,
                out.interaction.interacted,
            );
            let found_new = admitted_new
                || out.score.unseen_div_features > 0
                || bug_novelty == Some(BugNovelty::BrandNew);

            if let Some(parent_key) = out.parent_cell {
                self.kb.archive.credit_parent(
                    out.sim_seed,
                    parent_key,
                    out.score.normalized_divergence,
                    found_new,
                );
                if let Some(parent) = self.kb.archive.get_mut(out.sim_seed, parent_key) {
                    for action in &out.action_keys {
                        let edge = parent.children.entry(action.clone()).or_default();
                        edge.in_flight = edge.in_flight.saturating_sub(1);
                        edge.record(reward, found_new);
                    }
                }
            }

            if !out.action_keys.is_empty() {
                let weight = 1.0 / out.action_keys.len() as f64;
                for action in &out.action_keys {
                    self.kb.hierts.update_leaf(action, weight, reward);
                }
                if !out.fault_kinds.is_empty() {
                    self.kb.hierts.update_ridge(&out.fault_kinds, reward);
                }
            }
            for (&kind, &z) in out.fault_kinds.iter().zip(out.timing_coords.iter()) {
                self.kb.timing_gp.observe(kind, z, reward);
            }
        }

        // Update Autofz/BandFuzz emitter utilities.
        for (&emitter, st) in &mut self.emitter_stats {
            let slots = emitter_slots.get(&emitter).copied().unwrap_or(0);
            if emitter == EmitterKind::Plain {
                if slots > 0 {
                    st.waves_since_plain = 0;
                } else {
                    st.waves_since_plain += 1;
                }
            }
            if slots > 0 {
                st.total_slots += slots;
                let nb = emitter_new_buckets.get(&emitter).copied().unwrap_or(0) as f64;
                let nc = emitter_new_cells.get(&emitter).copied().unwrap_or(0) as f64;
                let nf = emitter_new_feats.get(&emitter).copied().unwrap_or(0) as f64;
                let util = (5.0 * nb + 1.0 * nc + 0.5 * (1.0 + nf).ln()) / slots as f64;
                st.ema = 0.65 * st.ema + 0.35 * util;
            }
        }

        self.round += 1;
        WaveSummary {
            round,
            stage: stage.stage,
            wave_width: stage.wave_width,
            slots_executed: emitter_slots.values().sum(),
            emitter_slots,
            emitter_new_cells,
            new_cells,
            new_divergent_features,
            new_buckets,
            noops_pruned,
            crash_boots_deduped,
        }
    }

    fn allocate_emitters(
        &self,
        round: usize,
        remaining: usize,
        stage: &WaveStage,
        primed_seeds: &[u64],
    ) -> Vec<EmitterKind> {
        if remaining == 0 {
            return Vec::new();
        }
        if self.emitters.len() == 1 {
            return vec![self.emitters[0]; remaining];
        }
        let has_crash_work = self.emitters.contains(&EmitterKind::CrashSweep)
            && self.has_crash_work(stage, primed_seeds);
        let has_tree = self.emitters.contains(&EmitterKind::CausalTree);
        let has_plain = self.emitters.contains(&EmitterKind::Plain);

        let mut plan = Vec::with_capacity(remaining);

        // Floor 1: Plain hedge gets 1 slot every 2 waves (capped <= 15%).
        if has_plain {
            let plain_due = round == 0
                || self
                    .emitter_stats
                    .get(&EmitterKind::Plain)
                    .is_some_and(|s| s.waves_since_plain >= 1);
            if plain_due && plan.len() < remaining {
                plan.push(EmitterKind::Plain);
            }
        }

        // Floor 2: CrashSweep gets >= 1 slot while dirty epochs/modes remain.
        if has_crash_work && plan.len() < remaining {
            plan.push(EmitterKind::CrashSweep);
            if round <= 1 && remaining >= 6 && plan.len() < remaining {
                plan.push(EmitterKind::CrashSweep);
            }
        }

        // Floor 3: CausalTree gets >= 50% of slots.
        if has_tree {
            let target_tree = remaining.div_ceil(2);
            while plan
                .iter()
                .filter(|&&e| e == EmitterKind::CausalTree)
                .count()
                < target_tree
                && plan.len() < remaining
            {
                plan.push(EmitterKind::CausalTree);
            }
        }

        // Fill remaining slots by Autofz UCB utility.
        while plan.len() < remaining {
            let mut best = self.emitters[0];
            let mut best_score = f64::NEG_INFINITY;
            for &e in &self.emitters {
                if e == EmitterKind::CrashSweep && !has_crash_work {
                    continue;
                }
                if e == EmitterKind::Plain {
                    let cur_plain = plan.iter().filter(|&&x| x == EmitterKind::Plain).count();
                    if cur_plain >= 1 {
                        continue;
                    }
                }
                let st = self.emitter_stats.get(&e).copied().unwrap_or_default();
                let ucb = st.ema
                    + 0.75 * ((1.0 + round as f64).ln() / (1.0 + st.total_slots as f64)).sqrt();
                if ucb > best_score {
                    best_score = ucb;
                    best = e;
                }
            }
            plan.push(best);
        }
        plan
    }

    fn has_crash_work(&self, stage: &WaveStage, primed_seeds: &[u64]) -> bool {
        if !self.kb.pending_crash_modes.is_empty() {
            return true;
        }
        for &seed in primed_seeds {
            if let Some(base) = self.kb.baselines.get(&seed) {
                for ep in base.select_stratified_epochs(stage.max_crash_epochs) {
                    if !self
                        .kb
                        .previewed_epochs
                        .contains(&(seed, ep.machine, ep.flush_ordinal))
                    {
                        return true;
                    }
                }
            }
        }
        false
    }

    fn plan_crash_slot(
        &mut self,
        round: usize,
        slot_id: usize,
        stage: &WaveStage,
        primed_seeds: &[u64],
        _rng: &mut Rng,
    ) -> Option<SlotSpec> {
        // Prefer running already-deduplicated recovery boots from the queue.
        if let Some(work) = self.kb.pending_crash_modes.pop() {
            return Some(SlotSpec {
                round,
                slot_id,
                sim_seed: work.sim_seed,
                emitter: EmitterKind::CrashSweep,
                operation: SlotOperation::CrashEpochProbe(CrashEpochTask::RunMode(work)),
            });
        }
        // Otherwise pick the next unpreviewed dirty epoch from any primed seed.
        for &seed in primed_seeds {
            let Some(base) = self.kb.baselines.get(&seed) else {
                continue;
            };
            let epochs = base.select_stratified_epochs(stage.max_crash_epochs);
            for ep in epochs {
                if self
                    .kb
                    .previewed_epochs
                    .contains(&(seed, ep.machine, ep.flush_ordinal))
                {
                    continue;
                }
                // Mark as in-flight previewed so two slots in the same wave don't duplicate it.
                self.kb
                    .previewed_epochs
                    .insert((seed, ep.machine, ep.flush_ordinal));
                let candidate_modes = crash_modes_for_stage(stage.stage);
                let peer_for_pace = if stage.enable_pace_crash {
                    base.disk_totals.keys().copied().find(|&m| m != ep.machine)
                } else {
                    None
                };
                return Some(SlotSpec {
                    round,
                    slot_id,
                    sim_seed: seed,
                    emitter: EmitterKind::CrashSweep,
                    operation: SlotOperation::CrashEpochProbe(CrashEpochTask::PreviewEpoch {
                        target: ep.machine,
                        peer_for_pace,
                        checkpoint_at_ns: ep.checkpoint_at.as_nanos(),
                        flush_ordinal: ep.flush_ordinal,
                        flush_ordinal_from_checkpoint: ep.flush_ordinal_from_checkpoint.max(1),
                        crash_at_ns: ep.crash_at_ns,
                        dirty_sectors: ep.dirty_sectors,
                        candidate_modes,
                        use_write_hold: false,
                    }),
                });
            }
        }
        None
    }

    fn plan_plain_slot(
        &self,
        round: usize,
        slot_id: usize,
        primed_seeds: &[u64],
        fault_menu: &[FaultKind],
        rng: &mut Rng,
    ) -> Option<SlotSpec> {
        if fault_menu.is_empty() {
            return None;
        }
        let sim_seed = primed_seeds[(round + slot_id) % primed_seeds.len()];
        let base = self.kb.baselines.get(&sim_seed)?;
        let root = self
            .kb
            .archive
            .values()
            .find(|c| c.sim_seed == sim_seed && c.pinned_root)?;
        if root.scene.running.is_empty() {
            return None;
        }
        let span_ns = base
            .horizon_end
            .as_nanos()
            .saturating_sub(base.ready_at.as_nanos())
            .max(1);
        let offset = rng.range_u64(0, span_ns.saturating_sub(1));
        let fault_at = Timestamp::from_nanos(base.ready_at.as_nanos().saturating_add(offset));
        let target = root.scene.running[rng.range_usize(root.scene.running.len())];
        let duration = Duration::from_nanos(rng.range_u64(
            self.fault_duration_min.as_nanos() as u64,
            self.fault_duration_max.as_nanos() as u64,
        ));
        let id = format!("pl-r{round}-s{slot_id}");
        let mut menu: Vec<FaultKind> = fault_menu
            .iter()
            .copied()
            .filter(|k| !k.is_disk_only() || base.machine_has_disk_activity(target))
            .collect();
        if menu.is_empty() {
            menu = fault_menu.to_vec();
        }
        while !menu.is_empty() {
            let kind = menu.swap_remove(rng.range_usize(menu.len()));
            if let Some(span) = build_fault_with_connections(
                kind,
                target,
                &root.scene.peers,
                &root.scene.connections,
                root.scene.min_latency_ns,
                fault_at,
                duration,
                &id,
                rng,
            ) {
                return Some(SlotSpec {
                    round,
                    slot_id,
                    sim_seed,
                    emitter: EmitterKind::Plain,
                    operation: SlotOperation::PlainProbe {
                        fault_at,
                        target,
                        kind,
                        span,
                        probe_window: self.probe_window,
                    },
                });
            }
        }
        None
    }

    #[allow(clippy::too_many_arguments)]
    fn plan_tree_slot(
        &mut self,
        round: usize,
        slot_id: usize,
        seq: usize,
        stage: &WaveStage,
        primed_seeds: &[u64],
        fault_menu: &[FaultKind],
        wave_in_flight_timings: &mut BTreeMap<(FaultKind, OrbitRole), Vec<[f64; 2]>>,
        near_miss: &[[f64; 2]],
        rng: &mut Rng,
    ) -> Option<SlotSpec> {
        if fault_menu.is_empty() {
            return None;
        }
        let (sim_seed, parent_key) =
            self.kb
                .archive
                .select_parent(primed_seeds, stage.max_depth, rng)?;
        let parent = self.kb.archive.get(sim_seed, parent_key)?.clone();
        let baseline = self.kb.baselines.get(&sim_seed)?;
        let rotation = (sim_seed as usize)
            .wrapping_add(round)
            .wrapping_add(slot_id);

        // Build deduplicated candidate discrete actions across canonical orbit
        // roles & phase-compatible causal anchors so each DiscreteActionKey
        // receives exactly one Thompson-sampling draw.
        let reps = parent
            .scene
            .orbits
            .unary_representatives(&parent.scene.running, rotation);
        let anchors = if !parent.scene.causal_anchors.is_empty() {
            parent.scene.causal_anchors.clone()
        } else if parent.depth == 0 {
            baseline.causal_anchors.clone()
        } else {
            Vec::new()
        };

        let build_candidates = |filter_disk: bool| {
            let mut by_key: BTreeMap<DiscreteActionKey, Vec<(MachineId, Option<CausalAnchor>)>> =
                BTreeMap::new();
            for &kind in fault_menu {
                if !anchors.is_empty() {
                    for anchor in anchors.iter().take(8) {
                        if !parent.scene.running.contains(&anchor.target)
                            || !anchor.phase.matches_kind(kind)
                        {
                            continue;
                        }
                        if filter_disk
                            && kind.is_disk_only()
                            && !baseline.machine_has_disk_activity(anchor.target)
                        {
                            continue;
                        }
                        let role = parent.scene.orbits.role_of(anchor.target);
                        let key = DiscreteActionKey::new(kind, role, anchor.event_class.clone());
                        by_key
                            .entry(key)
                            .or_default()
                            .push((anchor.target, Some(anchor.clone())));
                    }
                }
                for &rep in &reps {
                    if filter_disk
                        && kind.is_disk_only()
                        && !baseline.machine_has_disk_activity(rep)
                    {
                        continue;
                    }
                    let role = parent.scene.orbits.role_of(rep);
                    let key = DiscreteActionKey::new(kind, role, "scene:orbit");
                    by_key.entry(key).or_default().push((rep, None));
                }
            }
            by_key
                .into_iter()
                .map(|(key, group)| {
                    let max_prio = group
                        .iter()
                        .filter_map(|(_, a)| a.as_ref().map(|x| x.priority))
                        .max()
                        .unwrap_or(0);
                    let top: Vec<&(MachineId, Option<CausalAnchor>)> = if max_prio > 0 {
                        group
                            .iter()
                            .filter(|(_, a)| {
                                a.as_ref().map_or(0, |x| x.priority) >= max_prio.saturating_sub(10)
                            })
                            .collect()
                    } else {
                        group.iter().collect()
                    };
                    let pick = top[rotation % top.len()];
                    (key, pick.0, pick.1.clone())
                })
                .collect::<Vec<_>>()
        };

        let mut candidates = build_candidates(true);
        if candidates.is_empty() {
            candidates = build_candidates(false);
        }
        if candidates.is_empty() {
            return None;
        }

        // Progressive widening: widen with HierTS or refine existing child via PUCT.
        let parent_n = parent.times_chosen.saturating_add(parent.in_flight).max(1);
        let pw_limit = (stage.pw_k * f64::from(parent_n).powf(stage.pw_alpha)).ceil() as usize;
        let should_widen = parent.children.len() < pw_limit.max(1);

        let arity = if stage.max_arity <= 1 || parent.scene.running.is_empty() {
            1
        } else if stage.max_arity == 2 {
            let compound_pct = if stage.stage == EscalationStage::Stage2Medium {
                35
            } else {
                50
            };
            if rng.range_usize(100) < compound_pct {
                2
            } else {
                1
            }
        } else {
            let draw = rng.range_usize(100);
            if draw < 40 {
                1
            } else if draw < 75 {
                2
            } else {
                3.min(stage.max_arity)
            }
        };

        let mut chosen_actions = Vec::new();
        let mut chosen_timings = Vec::new();
        let mut chosen_spans = Vec::new();
        let mut chosen_kinds = Vec::new();
        let mut span_actions = Vec::new();
        // Prevent duplicate `(FaultFamily, MachineId)` within one compound step
        // while allowing cross-family combinations on the same target (e.g.
        // ClockSkew + Partition on the leader).
        let mut used_family_targets: BTreeSet<(crate::hier_ts::FaultFamily, MachineId)> =
            BTreeSet::new();
        let mut snapped_any = false;
        let mut earliest_fault_at: Option<Timestamp> = None;

        for k_idx in 0..arity {
            let filt: Vec<(DiscreteActionKey, MachineId, Option<CausalAnchor>)> = candidates
                .iter()
                .filter(|(k, m, _)| {
                    !used_family_targets.contains(&(crate::hier_ts::FaultFamily::of(k.kind), *m))
                })
                .cloned()
                .collect();
            if filt.is_empty() {
                break;
            }
            let keys: Vec<DiscreteActionKey> = filt.iter().map(|(k, _, _)| k.clone()).collect();
            let tabu_mults: Vec<f64> = keys
                .iter()
                .map(|k| self.kb.bug_tabu.region_multiplier(parent_key, k))
                .collect();
            let prior_bonuses: Vec<f64> = filt
                .iter()
                .map(|(_, _, anc)| match anc {
                    Some(a) => (((a.priority as f64) - 50.0).clamp(0.0, 70.0) / 70.0) * 0.14 + 0.04,
                    None => 0.0,
                })
                .collect();

            let picked_idx = if should_widen || k_idx > 0 || parent.children.is_empty() {
                // For compound arity >= 2, use Thompson-sampled cross-family
                // synergy instead of deterministic argmax collapse.
                if k_idx > 0 && !chosen_kinds.is_empty() {
                    self.kb
                        .hierts
                        .sample_compound_second(
                            chosen_kinds[0],
                            &keys,
                            &tabu_mults,
                            &prior_bonuses,
                            rng,
                        )
                        .unwrap_or(0)
                } else {
                    self.kb
                        .hierts
                        .sample_action(&keys, &tabu_mults, &prior_bonuses, seq, rng)
                        .unwrap_or(0)
                }
            } else {
                // PUCT over existing expanded children (falling back to HierTS
                // sampling if none of the current filtered keys are expanded).
                let priors = self.kb.hierts.posterior_means(&keys);
                let mut best_i = None;
                let mut best_v = f64::NEG_INFINITY;
                for (i, k) in keys.iter().enumerate() {
                    if let Some(edge) = parent.children.get(k) {
                        let v = (edge.puct_score(parent_n, priors[i], 1.0) + prior_bonuses[i])
                            * tabu_mults[i];
                        if v > best_v {
                            best_v = v;
                            best_i = Some(i);
                        }
                    }
                }
                best_i.unwrap_or_else(|| {
                    self.kb
                        .hierts
                        .sample_action(&keys, &tabu_mults, &prior_bonuses, seq, rng)
                        .unwrap_or(0)
                })
            };

            let (action_key, target, anchor) = filt[picked_idx].clone();
            let in_flight_list = wave_in_flight_timings
                .entry((action_key.kind, action_key.role))
                .or_default();
            let z = self.kb.timing_gp.suggest(
                action_key.kind,
                stage.use_timing_gp,
                in_flight_list,
                near_miss,
                rng,
            );
            in_flight_list.push(z);

            let dur_min = self.fault_duration_min.as_nanos() as u64;
            let dur_max = self.fault_duration_max.as_nanos() as u64;
            let dur_ns = decode_log_duration_ns(z[1], dur_min, dur_max);
            let duration = Duration::from_nanos(dur_ns.max(1));

            let base_at = parent.scene.at;
            let step_ns = self.step_window.as_nanos() as u64;
            let clean_span_ns = baseline
                .horizon_end
                .as_nanos()
                .saturating_sub(base_at.as_nanos())
                .max(step_ns);
            let unanchored_span_ns = if parent.depth == 0 {
                (clean_span_ns * 3 / 4).max(step_ns / 2)
            } else {
                step_ns / 2
            };
            let mut fault_at = if let Some(ref anc) = anchor {
                CausalGraph::place_fault(action_key.kind, anc, z[0], base_at, step_ns)
            } else if let Some(t0) = earliest_fault_at {
                // Align unanchored compound partner around `t0` (`+/- step_ns / 8`)
                // so simultaneous compound faults overlap in time.
                let half = (step_ns / 8).max(1);
                let delta = ((z[0] - 0.5) * 2.0 * half as f64).round() as i64;
                let ns = if delta >= 0 {
                    t0.as_nanos().saturating_add(delta as u64)
                } else {
                    t0.as_nanos().saturating_sub(delta.unsigned_abs())
                };
                Timestamp::from_nanos(ns.max(base_at.as_nanos()))
            } else {
                let off = decode_log_offset_ns(z[0], 0, unanchored_span_ns);
                Timestamp::from_nanos(base_at.as_nanos().saturating_add(off))
            };
            // Pre-fork dead-window snap on clean-spine root.
            if parent.depth == 0 {
                let end_at = Timestamp::from_nanos(fault_at.as_nanos().saturating_add(dur_ns));
                let win_hi =
                    Timestamp::from_nanos(base_at.as_nanos().saturating_add(clean_span_ns));
                if let Some(snapped) = baseline.causal_graph.snap_to_active_window(
                    target,
                    anchor.as_ref().and_then(|a| a.peer),
                    fault_at,
                    end_at,
                    base_at,
                    win_hi,
                ) {
                    if snapped != fault_at {
                        fault_at = snapped;
                        snapped_any = true;
                        self.kb.total_pre_fork_snaps += 1;
                    }
                }
            }

            let id = format!("ct-r{round}-s{slot_id}-{k_idx}");
            if let Some(span) = build_fault_with_connections(
                action_key.kind,
                target,
                &parent.scene.peers,
                &parent.scene.connections,
                parent.scene.min_latency_ns,
                fault_at,
                duration,
                &id,
                rng,
            ) {
                used_family_targets
                    .insert((crate::hier_ts::FaultFamily::of(action_key.kind), target));
                self.kb.hierts.mark_in_flight(&action_key);
                if let Some(p_mut) = self.kb.archive.get_mut(sim_seed, parent_key) {
                    p_mut
                        .children
                        .entry(action_key.clone())
                        .or_default()
                        .in_flight += 1;
                }
                earliest_fault_at =
                    Some(earliest_fault_at.map_or(fault_at, |cur| cur.min(fault_at)));
                span_actions.push((span.start.key.clone(), action_key.clone()));
                chosen_kinds.push(action_key.kind);
                chosen_actions.push(action_key);
                chosen_timings.push(z);
                chosen_spans.push(span);
            }
        }

        if chosen_spans.is_empty() {
            return None;
        }
        let rewind_to = earliest_fault_at
            .map(|t| t.min(parent.scene.at))
            .unwrap_or(parent.scene.at);
        let next_depth = parent.depth + 1;
        // Always run the post-save recovery screen on non-leaf cells (even in
        // Stage 1 Low) and always judge every probe to completion so no late
        // failure is cut off before heal and every healthy child harvests
        // future-only recovery anchors.
        let run_recovery_screen = next_depth < stage.max_depth;
        let judge_at_end = true;

        Some(SlotSpec {
            round,
            slot_id,
            sim_seed,
            emitter: EmitterKind::CausalTree,
            operation: SlotOperation::TreeProbe {
                parent_cell: parent_key,
                program_prefix: parent.program_prefix,
                rewind_to,
                action_keys: chosen_actions,
                timing_coords: chosen_timings,
                spans: chosen_spans,
                fault_kinds: chosen_kinds,
                span_actions,
                step_window: self.step_window,
                run_recovery_screen,
                judge_at_end,
                snapped: snapped_any,
            },
        })
    }
}

/// Deterministic crash-disk mode basis unlocked per curriculum stage.
pub fn crash_modes_for_stage(stage: EscalationStage) -> Vec<CrashDiskMode> {
    let mut modes = vec![
        CrashDiskMode::AllLost,
        CrashDiskMode::Tear4k { keep_upper: false },
        CrashDiskMode::Tear4k { keep_upper: true },
        CrashDiskMode::KeepLastWriteRequest,
    ];
    if stage >= EscalationStage::Stage2Medium {
        modes.extend([
            CrashDiskMode::WriteOrderPrefixPermille { permille: 500 },
            CrashDiskMode::WriteOrderSuffixPermille { permille: 500 },
            CrashDiskMode::PrefixPermille { permille: 500 },
            CrashDiskMode::DropWindowPermille {
                start_permille: 250,
                drop_permille: 250,
            },
        ]);
    }
    modes
}

/// Deterministic per-slot SplitMix64 RNG derived purely from `(seed, round, slot)`.
pub fn slot_rng(campaign_seed: u64, round: usize, slot_id: usize) -> Rng {
    let mut r = Rng::new(
        campaign_seed
            ^ ((round as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15))
            ^ ((slot_id as u64).wrapping_mul(0xbf58_476d_1ce4_e5b9)),
    );
    let _ = r.next_u64();
    r
}

/// Helper to build a minimal dummy `Input` check in tests.
#[allow(dead_code)]
pub(crate) fn delivered_keys(program: &Program) -> BTreeSet<String> {
    program
        .delivered()
        .iter()
        .chain(program.pending().iter())
        .map(|i: &Input| i.key.as_str().to_owned())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{archive::SceneSummary, effort::EffortLevel, symmetry::OrbitPartition};

    fn seeded_planner(effort: EffortLevel) -> CampaignPlanner {
        let mut planner = CampaignPlanner::new(
            42,
            CurriculumConfig {
                max_waves: Some(effort.target_waves()),
                ..CurriculumConfig::default()
            },
            vec![
                EmitterKind::CausalTree,
                EmitterKind::CrashSweep,
                EmitterKind::Plain,
            ],
            Duration::from_secs(6),
            Duration::from_secs(1),
            Duration::from_secs(3),
            Duration::from_millis(100),
            Duration::from_millis(600),
            false,
        );
        let base = CleanSpineBaseline {
            sim_seed: 1,
            ready_at: Timestamp::from_nanos(1_000_000_000),
            horizon_end: Timestamp::from_nanos(7_000_000_000),
            ..Default::default()
        };
        let root = CellRecord {
            key: ResidualCellKey(1),
            sim_seed: 1,
            topology_hash: 1,
            pinned_root: true,
            program_prefix: Program::default(),
            lineage_features: BTreeSet::new(),
            scene: SceneSummary {
                at: Timestamp::from_nanos(1_000_000_000),
                running: vec![MachineId::at(1), MachineId::at(2)],
                peers: vec![MachineId::at(1), MachineId::at(2)],
                connections: Vec::new(),
                min_latency_ns: 1_000_000,
                orbits: OrbitPartition::default(),
                causal_anchors: Vec::new(),
            },
            depth: 0,
            fault_spans: 0,
            arrival_div: 0.0,
            ema_yield: 0.5,
            has_watermark_anomaly: false,
            near_miss_timing: None,
            times_seen: 1,
            times_chosen: 0,
            times_chosen_since_new: 0,
            in_flight: 0,
            children: BTreeMap::new(),
        };
        planner.seed_preflight(base, root);
        planner
    }

    #[test]
    fn low_and_high_effort_emit_identical_first_six_waves() {
        let mut low = seeded_planner(EffortLevel::Low);
        let mut high = seeded_planner(EffortLevel::High);

        for r in 0..EffortLevel::Low.target_waves() {
            let p_low = low.plan_wave();
            let p_high = high.plan_wave();
            assert_eq!(p_low.round, r);
            assert_eq!(p_low.slots.len(), p_high.slots.len());
            let emitters_low: Vec<_> = p_low.slots.iter().map(|s| s.emitter).collect();
            let emitters_high: Vec<_> = p_high.slots.iter().map(|s| s.emitter).collect();
            assert_eq!(emitters_low, emitters_high);

            let empty_outcomes = |plan: &WavePlan| {
                plan.slots
                    .iter()
                    .map(|s| SlotOutcome {
                        round: s.round,
                        slot_id: s.slot_id,
                        sim_seed: s.sim_seed,
                        emitter: s.emitter,
                        parent_cell: Some(ResidualCellKey(1)),
                        action_keys: Vec::new(),
                        timing_coords: Vec::new(),
                        fault_kinds: Vec::new(),
                        span_actions: Vec::new(),
                        decided: true,
                        interaction: FaultInteraction {
                            interacted: true,
                            ..Default::default()
                        },
                        score: CounterfactualScore::default(),
                        child_cell: None,
                        failure: None,
                        primed_baseline: None,
                        previewed_modes: Vec::new(),
                        previewed_count: 0,
                        previewed_epoch_key: None,
                        calibrated_boot_flushes: None,
                        wall_ms: 0.0,
                    })
                    .collect::<Vec<_>>()
            };
            low.commit_wave(empty_outcomes(&p_low), Vec::new());
            high.commit_wave(empty_outcomes(&p_high), Vec::new());
        }
        assert!(low.is_done());
        assert!(!high.is_done());
    }

    #[test]
    fn emitter_parse_rejects_legacy_arms_with_actionable_message() {
        let err = EmitterKind::parse_list("reallocate").unwrap_err();
        assert!(err.contains("causal-tree"), "unexpected err: {err}");
        assert_eq!(
            EmitterKind::parse_list("portfolio").unwrap(),
            vec![
                EmitterKind::CausalTree,
                EmitterKind::CrashSweep,
                EmitterKind::Plain
            ]
        );
    }

    #[test]
    fn disk_only_faults_are_pruned_on_diskless_machines() {
        let cur = CurriculumConfig {
            max_waves: Some(EffortLevel::Low.target_waves()),
            seeds: crate::effort::SeedPoolSpec::Explicit(vec![1]),
            faults: crate::effort::FaultMenuSpec::Explicit(vec![
                FaultKind::DiskLatency,
                FaultKind::DiskEio,
                FaultKind::CrashTear4k,
                FaultKind::Pause,
            ]),
            ..CurriculumConfig::default()
        };
        let mut planner = CampaignPlanner::new(
            1,
            cur,
            vec![EmitterKind::CausalTree],
            Duration::from_secs(5),
            Duration::from_secs(1),
            Duration::from_secs(5),
            Duration::from_millis(100),
            Duration::from_millis(500),
            false,
        );
        // Machine 1 has zero disk activity; Machine 2 has writes.
        let mut base = CleanSpineBaseline {
            sim_seed: 1,
            ready_at: Timestamp::from_nanos(0),
            horizon_end: Timestamp::from_nanos(5_000_000_000),
            ..Default::default()
        };
        base.disk_totals.insert(MachineId::at(1), (0, 0));
        base.disk_totals.insert(MachineId::at(2), (12, 2));
        let mut orbits = OrbitPartition::default();
        orbits.orbits.push(crate::symmetry::Orbit {
            signature: crate::symmetry::MachineSignature {
                tier: "svc".into(),
                state: 0,
                active_fault_count_bucket: 0,
                cut_deg_bucket: 0,
                role: OrbitRole::Primary,
                tx_log2_bucket: 0,
                log_hint: crate::symmetry::LogRoleHint::None,
            },
            members: vec![MachineId::at(1)],
        });
        orbits.roles.insert(MachineId::at(1), OrbitRole::Primary);
        let root = CellRecord {
            key: ResidualCellKey(1),
            sim_seed: 1,
            topology_hash: 1,
            pinned_root: true,
            program_prefix: Program::default(),
            lineage_features: BTreeSet::new(),
            scene: crate::archive::SceneSummary {
                at: Timestamp::from_nanos(1_000_000_000),
                running: vec![MachineId::at(1)],
                peers: vec![MachineId::at(1), MachineId::at(2)],
                orbits,
                ..Default::default()
            },
            depth: 0,
            fault_spans: 0,
            arrival_div: 0.0,
            ema_yield: 0.0,
            has_watermark_anomaly: false,
            near_miss_timing: None,
            times_seen: 1,
            times_chosen: 0,
            times_chosen_since_new: 0,
            in_flight: 0,
            children: BTreeMap::new(),
        };
        planner.seed_preflight(base, root);
        let plan = planner.plan_wave();
        assert!(!plan.slots.is_empty());
        for slot in &plan.slots {
            if let SlotOperation::TreeProbe { fault_kinds, .. } = &slot.operation {
                assert!(
                    fault_kinds.iter().all(|k| !k.is_disk_only()),
                    "disk-only fault selected for diskless machine 1: {fault_kinds:?}"
                );
            }
        }
    }
}
