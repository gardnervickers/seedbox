//! Dynamic behavioral orbit symmetry reduction (FlyMC / DistFuzz style).
//!
//! Partitions non-oracle service machines into equivalence orbits from purely
//! observational barrier signals (`WorldView`, `WorldFootprint`,
//! `NetworkPairCountMap`, active partition cuts, and recent normalized log role
//! hints). Recomputing orbits at every tree depth collapses symmetric followers
//! (`n2`, `n3`, `n4`) while preserving asymmetric roles (Primary vs. Replica,
//! isolated vs. healthy, crashed vs. running).
use crate::links;
use seedbox_branch::{Entry, Trace};
use seedbox_driver::driver::{
    MachineId, MachineState, NetworkPairCountMap, WorldFootprint, WorldView,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// High-level behavioral role of a service machine inferred without guest
/// source instrumentation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OrbitRole {
    /// Highest-traffic or log-indicated leader/primary within its service tier.
    Primary,
    /// Running peer exchanging frames with peers or the oracle.
    ActivePeer,
    /// Running peer with negligible recent network traffic.
    Quiet,
    /// Running peer currently cut by one or more active network partitions.
    Isolated,
    /// Paused or frozen machine.
    Paused,
    /// Crashed, stopped, or exited machine.
    Down,
}

impl OrbitRole {
    pub const ALL: [Self; 6] = [
        Self::Primary,
        Self::ActivePeer,
        Self::Quiet,
        Self::Isolated,
        Self::Paused,
        Self::Down,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Primary => "primary",
            Self::ActivePeer => "active_peer",
            Self::Quiet => "quiet",
            Self::Isolated => "isolated",
            Self::Paused => "paused",
            Self::Down => "down",
        }
    }
}

/// Latest normalized role token observed in a machine's recent logs.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum LogRoleHint {
    None,
    Leader,
    Follower,
    Candidate,
}

/// Behavioral equivalence signature `sigma(m)` for one service machine.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct MachineSignature {
    pub tier: String,
    pub state: u8,
    pub active_fault_count_bucket: u8,
    pub cut_deg_bucket: u8,
    pub role: OrbitRole,
    pub tx_log2_bucket: u8,
    pub log_hint: LogRoleHint,
}

/// One equivalence orbit of behaviorally symmetric machines.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Orbit {
    pub signature: MachineSignature,
    pub members: Vec<MachineId>,
}

/// Complete orbit partition of all non-oracle machines at a barrier.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OrbitPartition {
    pub orbits: Vec<Orbit>,
    pub roles: BTreeMap<MachineId, OrbitRole>,
    pub tiers: BTreeMap<MachineId, String>,
}

fn state_code(state: MachineState) -> u8 {
    match state {
        MachineState::Running => 0,
        MachineState::Paused => 1,
        MachineState::Down => 2,
        MachineState::Stopped => 3,
        MachineState::Frozen => 4,
        MachineState::Exited(_) => 5,
        _ => 6,
    }
}

fn log2_bucket(n: u64) -> u8 {
    match n {
        0 => 0,
        1..=3 => 1,
        4..=15 => 2,
        16..=63 => 3,
        64..=255 => 4,
        _ => 5,
    }
}

fn extract_log_role_hints(trace: &Trace, from: usize) -> BTreeMap<MachineId, LogRoleHint> {
    let mut hints = BTreeMap::new();
    for record in trace.since(from) {
        let Some(machine) = record.machine else {
            continue;
        };
        if machine == MachineId::ORACLE {
            continue;
        }
        let Entry::Line { text, .. } = &record.entry else {
            continue;
        };
        let lower = text.to_ascii_lowercase();
        let hint = if lower.contains("became leader")
            || lower.contains("elected leader")
            || lower.contains("role=leader")
            || lower.contains("is leader")
            || lower.contains("role=primary")
            || lower.contains("became primary")
            || lower.contains("active controller")
            || lower.contains("transitioned to leader")
        {
            Some(LogRoleHint::Leader)
        } else if lower.contains("became candidate")
            || lower.contains("starting election")
            || lower.contains("role=candidate")
            || lower.contains("transitioned to candidate")
        {
            Some(LogRoleHint::Candidate)
        } else if lower.contains("became follower")
            || lower.contains("step down")
            || lower.contains("role=follower")
            || lower.contains("role=standby")
            || lower.contains("role=replica")
            || lower.contains("transitioned to follower")
        {
            Some(LogRoleHint::Follower)
        } else {
            None
        };
        if let Some(h) = hint {
            hints.insert(machine, h);
        }
    }
    hints
}

impl OrbitPartition {
    /// Compute behavioral orbits from committed barrier observations.
    pub fn compute(
        view: &WorldView,
        footprint: Option<&WorldFootprint>,
        pair_counts: &NetworkPairCountMap,
        prev_pair_counts: Option<&NetworkPairCountMap>,
        active_cuts: &BTreeSet<(MachineId, MachineId)>,
        trace: &Trace,
        trace_from: usize,
    ) -> Self {
        let log_hints = extract_log_role_hints(trace, trace_from);
        let mut tx_delta: BTreeMap<MachineId, u64> = BTreeMap::new();
        let mut peer_tx_delta: BTreeMap<MachineId, u64> = BTreeMap::new();
        for (&(from, to), counts) in pair_counts {
            let prev = prev_pair_counts
                .and_then(|p| p.get(&(from, to)))
                .map_or(0, |c| c.delivered);
            let delta = counts.delivered.saturating_sub(prev);
            *tx_delta.entry(from).or_default() += delta;
            if to != MachineId::ORACLE && from != MachineId::ORACLE {
                *peer_tx_delta.entry(from).or_default() += delta;
            }
        }
        // Fallback to footprint sent totals when pair deltas are all zero (e.g.
        // freshly booted cluster before first step).
        if tx_delta.values().all(|&v| v == 0) {
            if let Some(fp) = footprint {
                for m in &view.machines {
                    if let Some(&sent) = fp.per_machine_sent.get(m.id.index()) {
                        tx_delta.insert(m.id, sent);
                    }
                }
            }
        }

        // Determine per-tier primary candidate: explicit Leader log hint first,
        // otherwise unique strictly highest peer-tx machine in that tier (if
        // at least 2x the median / strictly greater than peers).
        let mut tier_members: BTreeMap<String, Vec<MachineId>> = BTreeMap::new();
        let mut tiers: BTreeMap<MachineId, String> = BTreeMap::new();
        for m in &view.machines {
            if m.id == MachineId::ORACLE {
                continue;
            }
            let name = m.name.as_deref().unwrap_or("?");
            let tier = links::service_kind(name).to_owned();
            tiers.insert(m.id, tier.clone());
            tier_members.entry(tier).or_default().push(m.id);
        }

        let mut tier_primaries: BTreeSet<MachineId> = BTreeSet::new();
        for members in tier_members.values() {
            let hinted: Vec<MachineId> = members
                .iter()
                .copied()
                .filter(|m| log_hints.get(m) == Some(&LogRoleHint::Leader))
                .collect();
            if !hinted.is_empty() {
                tier_primaries.extend(hinted);
                continue;
            }
            if members.len() >= 2 {
                let mut scored: Vec<(u64, MachineId)> = members
                    .iter()
                    .copied()
                    .map(|m| (peer_tx_delta.get(&m).copied().unwrap_or(0), m))
                    .collect();
                scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
                if scored[0].0 >= 4 && scored[0].0 > scored[1].0.saturating_mul(3) / 2 {
                    tier_primaries.insert(scored[0].1);
                }
            }
        }

        let mut cut_deg: BTreeMap<MachineId, u64> = BTreeMap::new();
        for &(a, b) in active_cuts {
            *cut_deg.entry(a).or_default() += 1;
            *cut_deg.entry(b).or_default() += 1;
        }

        let active_handles_bucket = log2_bucket(view.handles.len() as u64);
        let mut groups: BTreeMap<MachineSignature, Vec<MachineId>> = BTreeMap::new();
        let mut roles: BTreeMap<MachineId, OrbitRole> = BTreeMap::new();

        for m in &view.machines {
            if m.id == MachineId::ORACLE {
                continue;
            }
            let tier = tiers
                .get(&m.id)
                .cloned()
                .unwrap_or_else(|| m.name.clone().unwrap_or_else(|| "?".into()));
            let cuts = cut_deg.get(&m.id).copied().unwrap_or(0);
            let tx = tx_delta.get(&m.id).copied().unwrap_or(0);
            let log_hint = log_hints.get(&m.id).copied().unwrap_or(LogRoleHint::None);
            let role = match m.state {
                MachineState::Down | MachineState::Stopped | MachineState::Exited(_) => {
                    OrbitRole::Down
                }
                MachineState::Paused | MachineState::Frozen => OrbitRole::Paused,
                MachineState::Running if cuts > 0 => OrbitRole::Isolated,
                MachineState::Running if tier_primaries.contains(&m.id) => OrbitRole::Primary,
                MachineState::Running if tx > 0 => OrbitRole::ActivePeer,
                _ => OrbitRole::Quiet,
            };
            roles.insert(m.id, role);
            let sig = MachineSignature {
                tier,
                state: state_code(m.state),
                active_fault_count_bucket: active_handles_bucket,
                cut_deg_bucket: log2_bucket(cuts),
                role,
                tx_log2_bucket: log2_bucket(tx),
                log_hint,
            };
            groups.entry(sig).or_default().push(m.id);
        }

        let orbits = groups
            .into_iter()
            .map(|(signature, members)| Orbit { signature, members })
            .collect();
        Self {
            orbits,
            roles,
            tiers,
        }
    }

    pub fn role_of(&self, machine: MachineId) -> OrbitRole {
        self.roles
            .get(&machine)
            .copied()
            .unwrap_or(OrbitRole::Quiet)
    }

    pub fn tier_of(&self, machine: MachineId) -> &str {
        self.tiers.get(&machine).map_or("?", String::as_str)
    }

    /// Canonical unary representatives (one running machine per orbit), rotated
    /// deterministically by `rotation` so lowest-ID tie-breakers are exercised
    /// across slots without duplicating work inside one slot.
    pub fn unary_representatives(&self, running: &[MachineId], rotation: usize) -> Vec<MachineId> {
        let mut reps = Vec::new();
        for orbit in &self.orbits {
            let live: Vec<MachineId> = orbit
                .members
                .iter()
                .copied()
                .filter(|m| running.contains(m))
                .collect();
            if !live.is_empty() {
                reps.push(live[rotation % live.len()]);
            }
        }
        reps
    }

    /// Pick a running machine matching `role`, rotating deterministically.
    pub fn pick_for_role(
        &self,
        role: OrbitRole,
        running: &[MachineId],
        rotation: usize,
    ) -> Option<MachineId> {
        let matching: Vec<MachineId> = running
            .iter()
            .copied()
            .filter(|&m| self.role_of(m) == role)
            .collect();
        if matching.is_empty() {
            None
        } else {
            Some(matching[rotation % matching.len()])
        }
    }

    /// Canonical ordered directed pairs `(src, dst)` across orbits (plus
    /// intra-orbit pair when an orbit has >= 2 live members).
    pub fn binary_representatives(
        &self,
        running: &[MachineId],
        rotation: usize,
    ) -> Vec<(MachineId, MachineId)> {
        let live_orbits: Vec<Vec<MachineId>> = self
            .orbits
            .iter()
            .map(|o| {
                o.members
                    .iter()
                    .copied()
                    .filter(|m| running.contains(m))
                    .collect::<Vec<_>>()
            })
            .filter(|v| !v.is_empty())
            .collect();
        let mut pairs = Vec::new();
        for (i, oi) in live_orbits.iter().enumerate() {
            for (j, oj) in live_orbits.iter().enumerate() {
                if i == j {
                    if oi.len() >= 2 {
                        let a = oi[rotation % oi.len()];
                        let b = oi[(rotation + 1) % oi.len()];
                        pairs.push((a, b));
                    }
                } else {
                    let a = oi[rotation % oi.len()];
                    let b = oj[rotation % oj.len()];
                    pairs.push((a, b));
                }
            }
        }
        pairs
    }

    /// Canonical ternary triples `(left, bridge, right)` for `BridgePartition`.
    pub fn ternary_representatives(
        &self,
        running: &[MachineId],
        rotation: usize,
    ) -> Vec<(MachineId, MachineId, MachineId)> {
        let live_orbits: Vec<Vec<MachineId>> = self
            .orbits
            .iter()
            .map(|o| {
                o.members
                    .iter()
                    .copied()
                    .filter(|m| running.contains(m))
                    .collect::<Vec<_>>()
            })
            .filter(|v| !v.is_empty())
            .collect();
        let mut out = Vec::new();
        for (bi, bo) in live_orbits.iter().enumerate() {
            let bridge = bo[rotation % bo.len()];
            for li in 0..live_orbits.len() {
                for ri in li..live_orbits.len() {
                    let pick = |idx: usize, skip: &[MachineId]| -> Option<MachineId> {
                        let candidates: Vec<MachineId> = live_orbits[idx]
                            .iter()
                            .copied()
                            .filter(|m| !skip.contains(m))
                            .collect();
                        if candidates.is_empty() {
                            None
                        } else {
                            Some(candidates[rotation % candidates.len()])
                        }
                    };
                    let Some(left) = pick(li, &[bridge]) else {
                        continue;
                    };
                    let Some(right) = pick(ri, &[bridge, left]) else {
                        continue;
                    };
                    out.push((left, bridge, right));
                }
            }
            let _ = bi;
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use seedbox_driver::driver::{MachineView, NetworkPairCounts};

    fn view_of(names: &[(&str, MachineState)]) -> WorldView {
        let mut machines = vec![MachineView {
            id: MachineId::ORACLE,
            name: Some("oracle".into()),
            state: MachineState::Running,
        }];
        for (i, &(name, state)) in names.iter().enumerate() {
            machines.push(MachineView {
                id: MachineId::at(i + 1),
                name: Some(name.into()),
                state,
            });
        }
        WorldView {
            machines,
            handles: Vec::new(),
        }
    }

    #[test]
    fn five_node_raft_collapses_four_symmetric_followers_to_two_orbits() {
        let view = view_of(&[
            ("n1", MachineState::Running),
            ("n2", MachineState::Running),
            ("n3", MachineState::Running),
            ("n4", MachineState::Running),
            ("n5", MachineState::Running),
        ]);
        let mut pairs = NetworkPairCountMap::new();
        // n1 (Primary) sends 20 frames to each follower; followers reply 5 each.
        for peer in 2..=5 {
            pairs.insert(
                (MachineId::at(1), MachineId::at(peer)),
                NetworkPairCounts {
                    delivered: 20,
                    ..Default::default()
                },
            );
            pairs.insert(
                (MachineId::at(peer), MachineId::at(1)),
                NetworkPairCounts {
                    delivered: 5,
                    ..Default::default()
                },
            );
        }
        let partition = OrbitPartition::compute(
            &view,
            None,
            &pairs,
            None,
            &BTreeSet::new(),
            &Trace::default(),
            0,
        );
        assert_eq!(partition.orbits.len(), 2);
        assert_eq!(partition.role_of(MachineId::at(1)), OrbitRole::Primary);
        for peer in 2..=5 {
            assert_eq!(
                partition.role_of(MachineId::at(peer)),
                OrbitRole::ActivePeer
            );
        }
        let running: Vec<MachineId> = (1..=5).map(MachineId::at).collect();
        // Unary: 5 -> 2 (2.5x reduction)
        assert_eq!(partition.unary_representatives(&running, 0).len(), 2);
        // Binary: 20 -> 3 (6.7x reduction: Primary->Peer, Peer->Primary, Peer->Peer)
        assert_eq!(partition.binary_representatives(&running, 0).len(), 3);
        // Ternary: 30 -> 3 (10x reduction)
        assert_eq!(partition.ternary_representatives(&running, 0).len(), 3);
    }

    #[test]
    fn crashed_follower_splits_into_singleton_orbit() {
        let view = view_of(&[
            ("n1", MachineState::Running),
            ("n2", MachineState::Down),
            ("n3", MachineState::Running),
            ("n4", MachineState::Running),
        ]);
        let partition = OrbitPartition::compute(
            &view,
            None,
            &NetworkPairCountMap::new(),
            None,
            &BTreeSet::new(),
            &Trace::default(),
            0,
        );
        assert_eq!(partition.role_of(MachineId::at(2)), OrbitRole::Down);
        assert_eq!(partition.orbits.len(), 2);
    }
}
