//! Observational PV translator PC coverage tracking and guidance modes.
use seedbox_driver::driver::MachineId;
use seedbox_machine::machine::{BlockCoverage, CoverageModule};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

/// Which novelty signals guide frontier selection / bandits in `seedbox-search`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Guidance {
    /// Existing baseline: normalized log templates + metrics + wire edges + footprint watermarks.
    #[default]
    LogAndWire,
    /// Pure PV translator basic-block PCs from target service `exec_file` binaries.
    PcOnly,
    /// Log templates + metrics + PV service `exec_file` PCs (no noisy wire edges).
    LogAndPc,
    /// All signals combined: logs + metrics + wire edges + PV service `exec_file` PCs.
    All,
}

impl Guidance {
    pub fn parse(s: &str) -> Result<Self, String> {
        match s.trim().to_ascii_lowercase().as_str() {
            "log+wire" | "baseline" | "default" => Ok(Self::LogAndWire),
            "pc" | "pc-only" => Ok(Self::PcOnly),
            "log+pc" => Ok(Self::LogAndPc),
            "all" => Ok(Self::All),
            other => Err(format!(
                "unknown guidance `{other}` (expected log+wire, pc, log+pc, or all)"
            )),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::LogAndWire => "log+wire",
            Self::PcOnly => "pc",
            Self::LogAndPc => "log+pc",
            Self::All => "all",
        }
    }

    pub fn uses_logs(self) -> bool {
        matches!(self, Self::LogAndWire | Self::LogAndPc | Self::All)
    }

    pub fn uses_wire(self) -> bool {
        matches!(self, Self::LogAndWire | Self::All)
    }

    pub fn uses_pc(self) -> bool {
        matches!(self, Self::PcOnly | Self::LogAndPc | Self::All)
    }
}

/// Summary of one drained coverage batch.
#[derive(Clone, Debug, Default)]
pub struct PcDelta {
    /// Distinct `(module_hash, file_offset)` pairs seen for the first time across
    /// guided target service `exec_file` binaries in this batch.
    pub service_exec_new: usize,
    /// Distinct `(module_hash, file_offset)` pairs seen for the first time across
    /// all machines and modules in this batch.
    pub all_new: usize,
    /// Total distinct guided service `exec_file` blocks in this batch (new or repeat).
    pub service_exec_batch: usize,
    /// Total distinct blocks across all machines/modules in this batch.
    pub all_batch: usize,
    /// Guided service `exec_file` blocks observed in this batch, for novelty scoring.
    pub service_exec_pcs: Vec<(u64, u64)>,
}

/// Per-step telemetry comparing log, wire, and PV PC novelty side by side.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct CoverageStep {
    pub step: usize,
    pub parent_idx: usize,
    pub depth: usize,
    pub sim_ms: u64,
    pub log_new: usize,
    pub wire_new: usize,
    pub pc_service_exec_new: usize,
    pub pc_all_new: usize,
    pub pc_service_exec_batch: usize,
    pub score: f64,
    pub brand_new: usize,
    pub kept: bool,
    pub failed: bool,
}

/// Serializable JSON report written when `--coverage-out` is set.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct CoverageDump {
    pub guidance: String,
    pub cov_machines: Vec<String>,
    pub boot_service_exec_blocks: usize,
    pub boot_all_blocks: usize,
    pub total_service_exec_blocks: usize,
    pub total_all_blocks: usize,
    pub modules: Vec<CoverageModule>,
    /// Per-machine -> module_hash (hex string) -> sorted list of `[file_offset, instr_count]`.
    pub machines: BTreeMap<String, BTreeMap<String, Vec<[u64; 2]>>>,
    /// Union across all service machines (`exec_file` and libs) -> module_hash -> `[[offset, count]]`.
    pub service_union: BTreeMap<String, Vec<[u64; 2]>>,
    pub steps: Vec<CoverageStep>,
}

/// Accumulates observational PC coverage across a run or search campaign.
#[derive(Clone, Debug, Default)]
pub struct CoverageTracker {
    /// When non-empty, only these named machines contribute to guidance (`service_exec_pcs`)
    /// and PC-burst triggers. All machines are still recorded in `per_machine` / `service_union`
    /// so full codecov dumps remain complete.
    target_machines: BTreeSet<String>,
    modules: BTreeMap<u64, CoverageModule>,
    seen_service_exec: BTreeSet<(u64, u64)>,
    seen_all: BTreeSet<(u64, u64)>,
    per_machine: BTreeMap<String, BTreeMap<u64, BTreeMap<u64, u16>>>,
    service_union: BTreeMap<u64, BTreeMap<u64, u16>>,
    pub boot_service_exec_blocks: usize,
    pub boot_all_blocks: usize,
    pub steps: Vec<CoverageStep>,
}

impl CoverageTracker {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_targets(targets: &[String]) -> Self {
        let mut tracker = Self::default();
        for name in targets {
            let trimmed = name.trim();
            if !trimmed.is_empty() {
                tracker.target_machines.insert(trimmed.to_owned());
            }
        }
        tracker
    }

    fn is_guided_machine(&self, label: &str) -> bool {
        if label == "oracle" {
            return false;
        }
        self.target_machines.is_empty() || self.target_machines.contains(label)
    }

    pub fn unique_service_exec(&self) -> usize {
        self.seen_service_exec.len()
    }

    pub fn unique_all(&self) -> usize {
        self.seen_all.len()
    }

    pub fn seen_service_exec_snapshot(&self) -> BTreeSet<(u64, u64)> {
        self.seen_service_exec.clone()
    }

    pub fn mark_boot_complete(&mut self) {
        self.boot_service_exec_blocks = self.seen_service_exec.len();
        self.boot_all_blocks = self.seen_all.len();
    }

    /// Record drained coverage into codecov maps AND update guided novelty tracking.
    pub fn observe(&mut self, drained: Vec<(MachineId, Option<String>, BlockCoverage)>) -> PcDelta {
        let mut batch_service_exec = BTreeSet::new();
        let mut batch_all = BTreeSet::new();
        let mut service_exec_new = 0usize;
        let mut all_new = 0usize;

        for (id, name, cov) in drained {
            let label = name.unwrap_or_else(|| format!("machine-{}", id.index()));
            let is_service = label != "oracle";
            let is_guided = self.is_guided_machine(&label);
            for m in cov.modules {
                self.modules.entry(m.hash).or_insert(m);
            }
            let machine_map = self.per_machine.entry(label).or_default();
            for b in cov.blocks {
                let key = (b.module_hash, b.file_offset);
                machine_map
                    .entry(b.module_hash)
                    .or_default()
                    .entry(b.file_offset)
                    .or_insert(b.count);
                if batch_all.insert(key) && self.seen_all.insert(key) {
                    all_new += 1;
                }
                if is_service {
                    self.service_union
                        .entry(b.module_hash)
                        .or_default()
                        .entry(b.file_offset)
                        .or_insert(b.count);
                }
                if is_guided
                    && (b.flags & 1) != 0
                    && batch_service_exec.insert(key)
                    && self.seen_service_exec.insert(key)
                {
                    service_exec_new += 1;
                }
            }
        }

        PcDelta {
            service_exec_new,
            all_new,
            service_exec_batch: batch_service_exec.len(),
            all_batch: batch_all.len(),
            service_exec_pcs: batch_service_exec.into_iter().collect(),
        }
    }

    /// Record drained coverage from a throwaway judge/screen window into the
    /// codecov dump maps WITHOUT mutating `seen_service_exec` ahead of `Novelty`.
    /// Returns how many distinct guided `service_exec` blocks in this batch are
    /// not yet present in `seen_service_exec` (useful for bandit rewards).
    pub fn observe_passive(
        &mut self,
        drained: Vec<(MachineId, Option<String>, BlockCoverage)>,
    ) -> usize {
        let mut passive_new = BTreeSet::new();
        for (id, name, cov) in drained {
            let label = name.unwrap_or_else(|| format!("machine-{}", id.index()));
            let is_service = label != "oracle";
            let is_guided = self.is_guided_machine(&label);
            for m in cov.modules {
                self.modules.entry(m.hash).or_insert(m);
            }
            let machine_map = self.per_machine.entry(label).or_default();
            for b in cov.blocks {
                let key = (b.module_hash, b.file_offset);
                self.seen_all.insert(key);
                machine_map
                    .entry(b.module_hash)
                    .or_default()
                    .entry(b.file_offset)
                    .or_insert(b.count);
                if is_service {
                    self.service_union
                        .entry(b.module_hash)
                        .or_default()
                        .entry(b.file_offset)
                        .or_insert(b.count);
                }
                if is_guided && (b.flags & 1) != 0 && !self.seen_service_exec.contains(&key) {
                    passive_new.insert(key);
                }
            }
        }
        passive_new.len()
    }

    /// Record drained coverage and return `(MachineId, new_exec_blocks)` for each
    /// guided service machine that crossed `threshold` newly compiled blocks.
    pub fn observe_bursts(
        &mut self,
        drained: Vec<(MachineId, Option<String>, BlockCoverage)>,
        threshold: usize,
    ) -> Vec<(MachineId, usize)> {
        let mut bursts = Vec::new();
        for (id, name, cov) in drained {
            let label = name.unwrap_or_else(|| format!("machine-{}", id.index()));
            let is_service = label != "oracle";
            let is_guided = self.is_guided_machine(&label);
            for m in cov.modules {
                self.modules.entry(m.hash).or_insert(m);
            }
            let machine_map = self.per_machine.entry(label).or_default();
            let mut new_for_machine = 0usize;
            for b in cov.blocks {
                let key = (b.module_hash, b.file_offset);
                self.seen_all.insert(key);
                machine_map
                    .entry(b.module_hash)
                    .or_default()
                    .entry(b.file_offset)
                    .or_insert(b.count);
                if is_service {
                    self.service_union
                        .entry(b.module_hash)
                        .or_default()
                        .entry(b.file_offset)
                        .or_insert(b.count);
                }
                if is_guided && (b.flags & 1) != 0 && self.seen_service_exec.insert(key) {
                    new_for_machine += 1;
                }
            }
            if threshold > 0 && new_for_machine >= threshold {
                bursts.push((id, new_for_machine));
            }
        }
        bursts
    }

    /// Count per-machine `exec_file` blocks NOT in `baseline` (used in `chain` Stage 1
    /// to detect post-Fault-1 recovery bursts without mutating global Stage-0 state).
    pub fn recovery_bursts(
        &mut self,
        drained: Vec<(MachineId, Option<String>, BlockCoverage)>,
        baseline: &BTreeSet<(u64, u64)>,
        seen_in_root: &mut BTreeSet<(u64, u64)>,
        threshold: usize,
    ) -> Vec<(MachineId, usize)> {
        let mut bursts = Vec::new();
        for (id, name, cov) in drained {
            let label = name.unwrap_or_else(|| format!("machine-{}", id.index()));
            let is_service = label != "oracle";
            let is_guided = self.is_guided_machine(&label);
            for m in cov.modules {
                self.modules.entry(m.hash).or_insert(m);
            }
            let machine_map = self.per_machine.entry(label).or_default();
            let mut new_recovery = 0usize;
            for b in cov.blocks {
                let key = (b.module_hash, b.file_offset);
                self.seen_all.insert(key);
                machine_map
                    .entry(b.module_hash)
                    .or_default()
                    .entry(b.file_offset)
                    .or_insert(b.count);
                if is_service {
                    self.service_union
                        .entry(b.module_hash)
                        .or_default()
                        .entry(b.file_offset)
                        .or_insert(b.count);
                }
                if is_guided
                    && (b.flags & 1) != 0
                    && !baseline.contains(&key)
                    && seen_in_root.insert(key)
                {
                    new_recovery += 1;
                }
            }
            if threshold > 0 && new_recovery >= threshold {
                bursts.push((id, new_recovery));
            }
        }
        bursts
    }

    pub fn dump(&self, guidance: Guidance) -> CoverageDump {
        let modules = self.modules.values().cloned().collect();
        let machines = self
            .per_machine
            .iter()
            .map(|(mname, mods)| {
                let mod_map = mods
                    .iter()
                    .map(|(&hash, offs)| {
                        let pairs = offs
                            .iter()
                            .map(|(&off, &cnt)| [off, u64::from(cnt)])
                            .collect();
                        (format!("{hash:016x}"), pairs)
                    })
                    .collect();
                (mname.clone(), mod_map)
            })
            .collect();
        let service_union = self
            .service_union
            .iter()
            .map(|(&hash, offs)| {
                let pairs = offs
                    .iter()
                    .map(|(&off, &cnt)| [off, u64::from(cnt)])
                    .collect();
                (format!("{hash:016x}"), pairs)
            })
            .collect();
        CoverageDump {
            guidance: guidance.as_str().to_owned(),
            cov_machines: self.target_machines.iter().cloned().collect(),
            boot_service_exec_blocks: self.boot_service_exec_blocks,
            boot_all_blocks: self.boot_all_blocks,
            total_service_exec_blocks: self.seen_service_exec.len(),
            total_all_blocks: self.seen_all.len(),
            modules,
            machines,
            service_union,
            steps: self.steps.clone(),
        }
    }

    pub fn write_json(&self, path: &Path, guidance: Guidance) -> Result<(), String> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)
                    .map_err(|e| format!("create coverage output dir {}: {e}", parent.display()))?;
            }
        }
        let json = serde_json::to_vec_pretty(&self.dump(guidance))
            .map_err(|e| format!("serialize coverage dump: {e}"))?;
        std::fs::write(path, json)
            .map_err(|e| format!("write coverage dump {}: {e}", path.display()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use seedbox_machine::machine::CoverageBlock;

    fn blk(module_hash: u64, file_offset: u64, exec: bool) -> CoverageBlock {
        CoverageBlock {
            module_hash,
            file_offset,
            flags: u32::from(exec),
            count: 4,
        }
    }

    #[test]
    fn target_machines_filters_guidance_while_retaining_full_dump() {
        let mut tracker = CoverageTracker::with_targets(&["n1".into(), "n2".into()]);
        let delta = tracker.observe(vec![
            (
                MachineId::ORACLE,
                Some("n1".into()),
                BlockCoverage {
                    modules: vec![CoverageModule {
                        hash: 0x11,
                        name: "jepsen-node".into(),
                        exec_file: true,
                        ..Default::default()
                    }],
                    blocks: vec![blk(0x11, 0x100, true), blk(0x11, 0x120, false)],
                },
            ),
            (
                MachineId::ORACLE,
                Some("s3-a".into()),
                BlockCoverage {
                    modules: vec![CoverageModule {
                        hash: 0x22,
                        name: "rustfs".into(),
                        exec_file: true,
                        ..Default::default()
                    }],
                    blocks: vec![blk(0x22, 0x200, true), blk(0x22, 0x240, true)],
                },
            ),
        ]);
        // Only n1's exec block enters guidance, ignoring s3-a (rustfs) and non-exec libs.
        assert_eq!(delta.service_exec_new, 1);
        assert_eq!(delta.service_exec_pcs, vec![(0x11, 0x100)]);
        // Full dump still retains s3-a for codecov reporting.
        let dump = tracker.dump(Guidance::PcOnly);
        assert!(dump.machines.contains_key("s3-a"));
        assert!(dump.service_union.contains_key("0000000000000022"));
    }

    #[test]
    fn passive_observation_does_not_steal_novelty_from_guided_steps() {
        let mut tracker = CoverageTracker::new();
        tracker.observe_passive(vec![(
            MachineId::ORACLE,
            Some("n1".into()),
            BlockCoverage {
                modules: vec![],
                blocks: vec![blk(0x11, 0x500, true)],
            },
        )]);
        assert_eq!(tracker.unique_service_exec(), 0);
        let delta = tracker.observe(vec![(
            MachineId::ORACLE,
            Some("n1".into()),
            BlockCoverage {
                modules: vec![],
                blocks: vec![blk(0x11, 0x500, true)],
            },
        )]);
        assert_eq!(delta.service_exec_new, 1);
    }

    #[test]
    fn recovery_bursts_only_count_blocks_outside_stage0_baseline() {
        let mut tracker = CoverageTracker::with_targets(&["n1".into()]);
        let _ = tracker.observe(vec![(
            MachineId::ORACLE,
            Some("n1".into()),
            BlockCoverage {
                modules: vec![],
                blocks: vec![blk(0x11, 0x100, true)],
            },
        )]);
        let baseline = tracker.seen_service_exec_snapshot();
        let mut root_seen = BTreeSet::new();
        let bursts = tracker.recovery_bursts(
            vec![(
                MachineId::ORACLE,
                Some("n1".into()),
                BlockCoverage {
                    modules: vec![],
                    blocks: vec![
                        blk(0x11, 0x100, true), // boot block: ignored
                        blk(0x11, 0x200, true), // recovery block 1
                        blk(0x11, 0x204, true), // recovery block 2
                    ],
                },
            )],
            &baseline,
            &mut root_seen,
            2,
        );
        assert_eq!(bursts, vec![(MachineId::ORACLE, 2)]);
    }
}
