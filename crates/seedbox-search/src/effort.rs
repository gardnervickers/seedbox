//! LLM-style effort scaling and prefix-consistent progressive-wave curriculum.
//!
//! Named effort presets (`low`, `medium`, `high`, `max`) are defined as exact
//! stopping wave horizons along one canonical wave-indexed curriculum `C(r)`.
//! Every budget parameter (wave width, archive capacity, tree depth, compound
//! fault arity, fault menu, simulation seed count, timing GP, and durability
//! regime) is a pure function of wave index `r`, so `Low ⊂ Medium ⊂ High ⊂ Max`
//! for any fixed seed.
use crate::faults::FaultKind;
use serde::{Deserialize, Serialize};

/// Named LLM-style effort presets for fault-space exploration.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum EffortLevel {
    /// Fast triage: 6 waves (24 trajectories), zero extra baseline rollouts.
    Low,
    /// Balanced campaign: 13 waves (80 trajectories), recovery chains + 2D timing GP.
    #[default]
    Medium,
    /// Deep exploration: 33 waves (240 trajectories), compound k=2 faults + PACE crashes.
    High,
    /// Exhaustive/overnight audit: 73 waves (720 trajectories), depth-6, k=3, write holds.
    Max,
}

impl EffortLevel {
    pub fn parse(spec: &str) -> Result<Self, String> {
        match spec.trim().to_ascii_lowercase().as_str() {
            "low" => Ok(Self::Low),
            "medium" | "med" => Ok(Self::Medium),
            "high" => Ok(Self::High),
            "max" | "xhigh" => Ok(Self::Max),
            other => Err(format!(
                "unknown effort `{other}` (expected low, medium, high, or max)"
            )),
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::Max => "max",
        }
    }

    /// Exact stopping wave horizon along the canonical curriculum `C(r)`.
    pub const fn target_waves(self) -> usize {
        match self {
            Self::Low => 6,
            Self::Medium => 13,
            Self::High => 33,
            Self::Max => 73,
        }
    }

    /// Cumulative trajectories executed through `target_waves()` under the
    /// default wave-width schedule (`4 -> 8 -> 8 -> 12`).
    pub fn expected_probes(self) -> usize {
        (0..self.target_waves())
            .map(|r| WaveStage::for_round(r).wave_width)
            .sum()
    }

    /// Standalone single-arm probe budget corresponding to this effort tier.
    pub const fn standalone_budget(self) -> usize {
        match self {
            Self::Low => 24,
            Self::Medium => 64,
            Self::High => 160,
            Self::Max => 360,
        }
    }
}

/// Discrete escalation stage of the canonical curriculum.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum EscalationStage {
    Stage1Low,
    Stage2Medium,
    Stage3High,
    Stage4Max,
}

impl EscalationStage {
    pub const fn for_round(round: usize) -> Self {
        if round < 6 {
            Self::Stage1Low
        } else if round < 13 {
            Self::Stage2Medium
        } else if round < 33 {
            Self::Stage3High
        } else {
            Self::Stage4Max
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Stage1Low => "stage-1-low",
            Self::Stage2Medium => "stage-2-medium",
            Self::Stage3High => "stage-3-high",
            Self::Stage4Max => "stage-4-max",
        }
    }
}

/// Deterministic algorithmic parameters active at wave index `round`.
#[derive(Clone, Debug, PartialEq)]
pub struct WaveStage {
    pub stage: EscalationStage,
    /// Logical wave width `W_r` (strictly independent of host `--lanes`).
    pub wave_width: usize,
    /// Monotonically non-decreasing residual cell archive capacity `M_r`.
    pub archive_cap: usize,
    /// Maximum fault-tree depth `D_max(r)`.
    pub max_depth: usize,
    /// Progressive widening multiplier `k_pw` and exponent `alpha_pw`.
    pub pw_k: f64,
    pub pw_alpha: f64,
    /// Maximum simultaneous faults injected in one tree step (`1..=3`).
    pub max_arity: usize,
    /// Maximum active simulation seeds in the pool (when `--seeds auto`).
    pub active_seed_count: usize,
    /// Maximum dirty `Flush` epochs targeted by `epoch-crash-sweep`.
    pub max_crash_epochs: usize,
    /// Enable 2D Matérn-5/2 timing GP-TS (vs. R2 QMC warmup in Stage I).
    pub use_timing_gp: bool,
    /// Enable 2-stage JBD2 & WAL I/O double-crashes.
    pub enable_double_crash: bool,
    /// Enable PACE correlated 2-node pre-flush crashes.
    pub enable_pace_crash: bool,
    /// Enable intra-epoch `DiskOp::Write` crash holds for un-fsynced writeback.
    pub enable_write_holds: bool,
    /// Enable near-miss watermark boundary GP refinement.
    pub enable_near_miss_refinement: bool,
    /// Enable 4-point trigger-window characterization on shrunk reproducers.
    pub characterize_window: bool,
}

impl WaveStage {
    /// Deterministic stage parameters for wave index `round` (`0`-based).
    pub fn for_round(round: usize) -> Self {
        match EscalationStage::for_round(round) {
            EscalationStage::Stage1Low => Self {
                stage: EscalationStage::Stage1Low,
                wave_width: 4,
                archive_cap: 12,
                max_depth: 3,
                pw_k: 1.5,
                pw_alpha: 0.50,
                max_arity: 1,
                active_seed_count: 1,
                max_crash_epochs: 3,
                use_timing_gp: false,
                enable_double_crash: false,
                enable_pace_crash: false,
                enable_write_holds: false,
                enable_near_miss_refinement: false,
                characterize_window: false,
            },
            EscalationStage::Stage2Medium => Self {
                stage: EscalationStage::Stage2Medium,
                wave_width: 8,
                archive_cap: 20,
                max_depth: 3,
                pw_k: 2.0,
                pw_alpha: 0.50,
                max_arity: 2,
                active_seed_count: 2,
                max_crash_epochs: 6,
                use_timing_gp: true,
                enable_double_crash: true,
                enable_pace_crash: false,
                enable_write_holds: false,
                enable_near_miss_refinement: false,
                characterize_window: false,
            },
            EscalationStage::Stage3High => Self {
                stage: EscalationStage::Stage3High,
                wave_width: 8,
                archive_cap: 32,
                max_depth: 4,
                pw_k: 2.4,
                pw_alpha: 0.55,
                max_arity: 2,
                active_seed_count: 3,
                max_crash_epochs: 12,
                use_timing_gp: true,
                enable_double_crash: true,
                enable_pace_crash: true,
                enable_write_holds: false,
                enable_near_miss_refinement: false,
                characterize_window: false,
            },
            EscalationStage::Stage4Max => Self {
                stage: EscalationStage::Stage4Max,
                wave_width: 12,
                archive_cap: 64,
                max_depth: 6,
                pw_k: 3.0,
                pw_alpha: 0.60,
                max_arity: 3,
                active_seed_count: 4,
                max_crash_epochs: 24,
                use_timing_gp: true,
                enable_double_crash: true,
                enable_pace_crash: true,
                enable_write_holds: true,
                enable_near_miss_refinement: true,
                characterize_window: true,
            },
        }
    }

    /// Progressive zero-EIO fault menu for `--faults auto`.
    ///
    /// `DiskEio`, `DiskFlushEio`, and `DiskCorrupt` remain opt-in via
    /// `--faults disk|all` across all tiers (including `Max`) so default
    /// campaigns never burn budget on expected EIO fail-stops while
    /// `epoch-crash-sweep` covers torn writes and reordered power loss.
    pub fn auto_fault_menu(&self) -> Vec<FaultKind> {
        let mut kinds = vec![
            FaultKind::Crash,
            FaultKind::Pause,
            FaultKind::Partition,
            FaultKind::AsymPartition,
            FaultKind::BridgePartition,
            FaultKind::DropConn,
            FaultKind::TcpReset,
            FaultKind::PeerDelay,
            FaultKind::NetShape,
            FaultKind::DiskLatency,
            FaultKind::PctPreempt,
        ];
        if self.stage >= EscalationStage::Stage2Medium {
            kinds.extend([
                FaultKind::CrashRecovery,
                FaultKind::ClockSkew,
                FaultKind::QuorumSplit,
                FaultKind::ClientMinority,
            ]);
        }
        if self.stage >= EscalationStage::Stage3High {
            kinds.extend([FaultKind::Throttle, FaultKind::Drift, FaultKind::Stop]);
        }
        if self.stage >= EscalationStage::Stage4Max {
            kinds.push(FaultKind::FreezeProcess);
        }
        kinds
    }
}

/// How `--faults` was configured for a campaign.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FaultMenuSpec {
    /// Escalate deterministically along `WaveStage::auto_fault_menu`.
    Auto,
    /// Fixed user-specified fault menu across all waves.
    Explicit(Vec<FaultKind>),
}

impl FaultMenuSpec {
    pub fn resolve(&self, stage: &WaveStage) -> Vec<FaultKind> {
        match self {
            Self::Auto => stage.auto_fault_menu(),
            Self::Explicit(kinds) => kinds.clone(),
        }
    }
}

/// How `--seeds` was configured for a campaign.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SeedPoolSpec {
    /// Escalate deterministically from `[base_seed]` up to `[base_seed..base_seed+4]`.
    Auto { base_seed: u64 },
    /// Explicit seed list (all available, introduced monotonically by wave stage).
    Explicit(Vec<u64>),
}

impl SeedPoolSpec {
    pub fn active_seeds(&self, stage: &WaveStage) -> Vec<u64> {
        match self {
            Self::Auto { base_seed } => (0..stage.active_seed_count as u64)
                .map(|off| base_seed.wrapping_add(off))
                .collect(),
            Self::Explicit(seeds) => {
                if seeds.is_empty() {
                    return vec![1];
                }
                let take = stage.active_seed_count.min(seeds.len()).max(1);
                seeds[..take].to_vec()
            }
        }
    }

    pub fn primary_seed(&self) -> u64 {
        match self {
            Self::Auto { base_seed } => *base_seed,
            Self::Explicit(seeds) => seeds.first().copied().unwrap_or(1),
        }
    }
}

/// Static curriculum overrides chosen by the caller before Wave 0.
#[derive(Clone, Debug)]
pub struct CurriculumConfig {
    /// Optional fixed logical wave width overriding stage `W_r` (`--wave-size`).
    pub fixed_wave_size: Option<usize>,
    /// Maximum waves to execute (`None` = unbounded until wall-time budget).
    pub max_waves: Option<usize>,
    /// Fault menu specification (`Auto` or explicit list).
    pub faults: FaultMenuSpec,
    /// Simulation seed pool specification.
    pub seeds: SeedPoolSpec,
    /// Optional explicit cap on simultaneous faults per step.
    pub max_faults_per_step_cap: Option<usize>,
}

impl Default for CurriculumConfig {
    fn default() -> Self {
        Self {
            fixed_wave_size: None,
            max_waves: Some(EffortLevel::Medium.target_waves()),
            faults: FaultMenuSpec::Auto,
            seeds: SeedPoolSpec::Auto { base_seed: 1 },
            max_faults_per_step_cap: None,
        }
    }
}

impl CurriculumConfig {
    pub fn stage_for_round(&self, round: usize) -> WaveStage {
        let mut stage = WaveStage::for_round(round);
        if let Some(w) = self.fixed_wave_size {
            stage.wave_width = w.max(1);
        }
        if let Some(cap) = self.max_faults_per_step_cap {
            stage.max_arity = stage.max_arity.min(cap.max(1));
        }
        stage
    }
}

/// Estimate campaign wall time from preflight's `clean_wall_ms` for display on
/// `stderr` only. Never enters any search decision.
pub fn estimate_campaign_wall_ms(
    clean_wall_ms: f64,
    target_waves: usize,
    fixed_wave_size: Option<usize>,
    lanes: usize,
) -> f64 {
    let lanes = lanes.max(1);
    let mut total = clean_wall_ms;
    for r in 0..target_waves {
        let stage = WaveStage::for_round(r);
        let w = fixed_wave_size.unwrap_or(stage.wave_width).max(1);
        let batches = w.div_ceil(lanes) as f64;
        // Deeper stages advance longer windows/judging, approximated cleanly.
        let alpha = match stage.stage {
            EscalationStage::Stage1Low => 0.45,
            EscalationStage::Stage2Medium => 0.55,
            EscalationStage::Stage3High => 0.65,
            EscalationStage::Stage4Max => 0.75,
        };
        total += batches * alpha * clean_wall_ms;
    }
    total
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn effort_levels_are_strict_prefix_horizons_with_expected_probe_counts() {
        assert_eq!(EffortLevel::Low.target_waves(), 6);
        assert_eq!(EffortLevel::Medium.target_waves(), 13);
        assert_eq!(EffortLevel::High.target_waves(), 33);
        assert_eq!(EffortLevel::Max.target_waves(), 73);

        assert_eq!(EffortLevel::Low.expected_probes(), 24);
        assert_eq!(EffortLevel::Medium.expected_probes(), 80);
        assert_eq!(EffortLevel::High.expected_probes(), 240);
        assert_eq!(EffortLevel::Max.expected_probes(), 720);
    }

    #[test]
    fn curriculum_parameters_are_monotonically_non_decreasing() {
        let mut prev = WaveStage::for_round(0);
        for r in 1..80 {
            let cur = WaveStage::for_round(r);
            assert!(cur.wave_width >= prev.wave_width);
            assert!(cur.archive_cap >= prev.archive_cap);
            assert!(cur.max_depth >= prev.max_depth);
            assert!(cur.max_arity >= prev.max_arity);
            assert!(cur.active_seed_count >= prev.active_seed_count);
            assert!(cur.auto_fault_menu().len() >= prev.auto_fault_menu().len());
            // Default auto menus never include EIO/corrupt.
            assert!(!cur.auto_fault_menu().contains(&FaultKind::DiskEio));
            assert!(!cur.auto_fault_menu().contains(&FaultKind::DiskFlushEio));
            assert!(!cur.auto_fault_menu().contains(&FaultKind::DiskCorrupt));
            prev = cur;
        }
    }

    #[test]
    fn effort_parsing_accepts_canonical_names_and_rejects_unknown() {
        assert_eq!(EffortLevel::parse("low"), Ok(EffortLevel::Low));
        assert_eq!(EffortLevel::parse("medium"), Ok(EffortLevel::Medium));
        assert_eq!(EffortLevel::parse("high"), Ok(EffortLevel::High));
        assert_eq!(EffortLevel::parse("max"), Ok(EffortLevel::Max));
        assert!(EffortLevel::parse("turbo").is_err());
    }
}
