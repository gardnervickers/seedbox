//! Discounted 3-level Gaussian conjugate Deep-Hierarchy Thompson Sampling
//! (Hong et al., ICML 2022) + Sherman-Morrison Bayesian Ridge for multi-fault
//! ($k \ge 2$) interaction learning and `ShrinkReport` counterfactual credit.
use crate::{faults::FaultKind, symmetry::OrbitRole, timing_gp::normal_draw, Rng};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// 5 static Level-1 fault families partitioning all 27 [`FaultKind`] variants.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum FaultFamily {
    CrashDisk,
    SuspendCpu,
    Topology,
    NetFault,
    DiskClock,
}

impl FaultFamily {
    pub const ALL: [Self; 5] = [
        Self::CrashDisk,
        Self::SuspendCpu,
        Self::Topology,
        Self::NetFault,
        Self::DiskClock,
    ];

    pub const fn index(self) -> usize {
        match self {
            Self::CrashDisk => 0,
            Self::SuspendCpu => 1,
            Self::Topology => 2,
            Self::NetFault => 3,
            Self::DiskClock => 4,
        }
    }

    pub const fn of(kind: FaultKind) -> Self {
        match kind {
            FaultKind::Crash
            | FaultKind::CrashRecovery
            | FaultKind::CrashPrefix
            | FaultKind::CrashSuffix
            | FaultKind::CrashDropWindow
            | FaultKind::CrashTear4k => Self::CrashDisk,
            FaultKind::Pause
            | FaultKind::Stop
            | FaultKind::FreezeProcess
            | FaultKind::Throttle
            | FaultKind::Preempt
            | FaultKind::PctPreempt => Self::SuspendCpu,
            FaultKind::Partition
            | FaultKind::QuorumSplit
            | FaultKind::BridgePartition
            | FaultKind::ClientMinority
            | FaultKind::AsymPartition => Self::Topology,
            FaultKind::NetShape
            | FaultKind::PeerDelay
            | FaultKind::TcpReset
            | FaultKind::DropConn => Self::NetFault,
            FaultKind::DiskLatency
            | FaultKind::DiskEio
            | FaultKind::DiskCorrupt
            | FaultKind::DiskFlushEio
            | FaultKind::Drift
            | FaultKind::ClockSkew => Self::DiskClock,
        }
    }
}

/// Canonical discrete action key for Level-3 HierTS leaves and PUCT edges.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct DiscreteActionKey {
    pub kind: FaultKind,
    pub role: OrbitRole,
    pub event_class: String,
}

impl DiscreteActionKey {
    pub fn new(kind: FaultKind, role: OrbitRole, event_class: impl Into<String>) -> Self {
        Self {
            kind,
            role,
            event_class: event_class.into(),
        }
    }
}

/// Discounted sufficient statistics + WU-UCT in-flight count for one leaf.
#[derive(Clone, Copy, Debug, Default)]
pub struct LeafStats {
    pub count: f64,
    pub reward_sum: f64,
    pub in_flight: u32,
}

impl LeafStats {
    pub fn empirical_mean(&self, fallback: f64) -> f64 {
        if self.count > 1e-6 {
            self.reward_sum / self.count
        } else {
            fallback
        }
    }
}

const ROOT_MEAN: f64 = 0.50;
const ROOT_VAR: f64 = 0.0625; // 0.25^2
const FAMILY_VAR: f64 = 0.16;
const KIND_VAR: f64 = 0.09;
const LEAF_VAR: f64 = 0.04;
const OBS_VAR: f64 = 0.25;
const DISCOUNT: f64 = 0.92;

/// Number of ridge features: 1 intercept + 19 non-slice FaultKinds + 15 family pairs = 35.
const RIDGE_DIM: usize = 35;
const RIDGE_LAMBDA: f64 = 2.0;

/// Exact 3-level Gaussian conjugate Deep HierTS + low-rank Bayesian Ridge for
/// multi-fault (`k >= 2`) synergy estimation and bystander explaining-away.
#[derive(Clone, Debug)]
pub struct SharedHierTS {
    leaves: BTreeMap<DiscreteActionKey, LeafStats>,
    /// Inverse precision `V^{-1}` (`RIDGE_DIM x RIDGE_DIM`) for Sherman-Morrison updates.
    v_inv: Vec<f64>,
    /// `X^T y` accumulator (`RIDGE_DIM`).
    xty: [f64; RIDGE_DIM],
    pub total_updates: usize,
}

impl Default for SharedHierTS {
    fn default() -> Self {
        let mut v_inv = vec![0.0; RIDGE_DIM * RIDGE_DIM];
        let inv_l = 1.0 / RIDGE_LAMBDA;
        for i in 0..RIDGE_DIM {
            v_inv[i * RIDGE_DIM + i] = inv_l;
        }
        Self {
            leaves: BTreeMap::new(),
            v_inv,
            xty: [0.0; RIDGE_DIM],
            total_updates: 0,
        }
    }
}

impl SharedHierTS {
    /// Register an in-flight wave slot on `action` (WU-UCT diversification).
    pub fn mark_in_flight(&mut self, action: &DiscreteActionKey) {
        self.leaves.entry(action.clone()).or_default().in_flight += 1;
    }

    /// Release an in-flight wave slot on `action` at wave commit.
    pub fn clear_in_flight(&mut self, action: &DiscreteActionKey) {
        if let Some(leaf) = self.leaves.get_mut(action) {
            leaf.in_flight = leaf.in_flight.saturating_sub(1);
        }
    }

    /// Update one leaf with weight `w` and bounded reward `r in [0, 1]`.
    pub fn update_leaf(&mut self, action: &DiscreteActionKey, weight: f64, reward: f64) {
        let w = weight.clamp(0.0, 2.0);
        let r = reward.clamp(0.0, 1.0);
        let leaf = self.leaves.entry(action.clone()).or_default();
        if leaf.count >= 2.0 {
            leaf.count *= DISCOUNT;
            leaf.reward_sum *= DISCOUNT;
        }
        leaf.count += w;
        leaf.reward_sum += w * r;
        self.total_updates += 1;
    }

    /// Damp accumulated optimism on `action` after hitting an ignored known
    /// signature or saturated repeat bug so hit #1's `+1.0` reward does not
    /// keep pulling future samples back into the same bug basin while keeping
    /// untried sibling kinds in the same family eligible.
    pub fn penalize_avoided(&mut self, action: &DiscreteActionKey, weight: f64) {
        let w = weight.clamp(0.0, 2.0);
        let leaf = self.leaves.entry(action.clone()).or_default();
        leaf.reward_sum *= 0.55;
        leaf.count += w;
        self.total_updates += 1;
    }

    /// Update the 35-dim Bayesian ridge model for a single- or multi-fault step.
    pub fn update_ridge(&mut self, kinds: &[FaultKind], reward: f64) {
        let x = ridge_features(kinds);
        let y = reward.clamp(0.0, 1.0);
        // Sherman-Morrison: V_inv <- V_inv - (V_inv x)(V_inv x)^T / (1 + x^T V_inv x)
        let mut vx = [0.0; RIDGE_DIM];
        for (i, vx_i) in vx.iter_mut().enumerate() {
            let mut s = 0.0;
            let row = i * RIDGE_DIM;
            for (j, &xj) in x.iter().enumerate() {
                if xj != 0.0 {
                    s += self.v_inv[row + j] * xj;
                }
            }
            *vx_i = s;
        }
        let xvx: f64 = x.iter().zip(&vx).map(|(a, b)| a * b).sum();
        let denom = 1.0 + xvx;
        if denom > 1e-9 {
            let inv_d = 1.0 / denom;
            for (i, &vx_i) in vx.iter().enumerate() {
                let vxi = vx_i * inv_d;
                let row = i * RIDGE_DIM;
                for (j, &vx_j) in vx.iter().enumerate() {
                    self.v_inv[row + j] -= vxi * vx_j;
                }
            }
        }
        for (xty_i, &x_i) in self.xty.iter_mut().zip(&x) {
            *xty_i += x_i * y;
        }
    }

    /// Apply counterfactual credit correction from a wave-committed
    /// `ShrinkReport`: remove bystander credit from pruned spans.
    pub fn apply_shrink_counterfactual(
        &mut self,
        pruned_bystanders: &[DiscreteActionKey],
        per_fault_credit: f64,
    ) {
        for action in pruned_bystanders {
            if let Some(leaf) = self.leaves.get_mut(action) {
                leaf.reward_sum = (leaf.reward_sum - per_fault_credit).max(0.0);
            }
        }
    }

    /// Posterior point estimate of pairwise family synergy `psi_{g1, g2}`.
    pub fn family_pair_synergy(&self, a: FaultKind, b: FaultKind) -> f64 {
        let idx = family_pair_index(FaultFamily::of(a), FaultFamily::of(b));
        let mut w = 0.0;
        let row = idx * RIDGE_DIM;
        for j in 0..RIDGE_DIM {
            w += self.v_inv[row + j] * self.xty[j];
        }
        w.clamp(-0.35, 0.35)
    }

    /// Exact closed-form bottom-up / top-down Gaussian posterior mean for
    /// `candidates`, used as a normalized PUCT prior `P_HierTS(a | c)`.
    pub fn posterior_means(&self, candidates: &[DiscreteActionKey]) -> Vec<f64> {
        let (root_prec, root_eta, fam_stats, kind_stats, leaf_stats) = self.bottom_up(candidates);
        let root_post_mean = (ROOT_MEAN / ROOT_VAR + root_eta) / (1.0 / ROOT_VAR + root_prec);
        let mut fam_mean = [root_post_mean; 5];
        for fam in FaultFamily::ALL {
            let fi = fam.index();
            let (fp, fe) = fam_stats[fi];
            let tau = 1.0 / FAMILY_VAR;
            fam_mean[fi] = (tau * root_post_mean + fe) / (tau + fp);
        }
        let mut out = Vec::with_capacity(candidates.len());
        for cand in candidates {
            let fi = FaultFamily::of(cand.kind).index();
            let (kp, ke) = kind_stats.get(&cand.kind).copied().unwrap_or((0.0, 0.0));
            let k_tau = 1.0 / KIND_VAR;
            let k_mean = (k_tau * fam_mean[fi] + ke) / (k_tau + kp);
            let (lp, le) = leaf_stats.get(cand).copied().unwrap_or((0.0, 0.0));
            let l_tau = 1.0 / LEAF_VAR;
            let l_mean = (l_tau * k_mean + le) / (l_tau + lp);
            out.push(l_mean.clamp(0.01, 1.0));
        }
        out
    }

    /// Sample one feasible action via exact top-down ancestral HierTS, weighted
    /// by per-candidate `tabu_multipliers` (`<= 1.0`), mild additive
    /// `prior_bonuses` (e.g. causal anchor priority), and a stratified
    /// least-observed Level-1 family exploration guard.
    pub fn sample_action(
        &self,
        candidates: &[DiscreteActionKey],
        tabu_multipliers: &[f64],
        prior_bonuses: &[f64],
        global_slot_seq: usize,
        rng: &mut Rng,
    ) -> Option<usize> {
        if candidates.is_empty() {
            return None;
        }
        let (root_prec, root_eta, fam_stats, kind_stats, leaf_stats) = self.bottom_up(candidates);

        // Stratified family sweep: across the first `fams.len()` slots (and
        // every 5th slot thereafter), steer toward the least-observed feasible
        // Level-1 family (including in-flight slots) so every fault family is
        // exercised immediately without random collisions.
        let mut fams: Vec<FaultFamily> =
            candidates.iter().map(|c| FaultFamily::of(c.kind)).collect();
        fams.sort();
        fams.dedup();
        let forced_family = if !fams.is_empty()
            && (global_slot_seq < fams.len() || global_slot_seq.is_multiple_of(5))
        {
            let rot = global_slot_seq % fams.len();
            let mut best_fam = fams[rot];
            let mut best_prec = f64::INFINITY;
            for offset in 0..fams.len() {
                let fam = fams[(rot + offset) % fams.len()];
                let prec = fam_stats[fam.index()].0;
                if prec + 1e-9 < best_prec {
                    best_prec = prec;
                    best_fam = fam;
                }
            }
            Some(best_fam)
        } else {
            None
        };

        let root_tau = 1.0 / ROOT_VAR;
        let root_var = 1.0 / (root_tau + root_prec);
        let root_mean = (root_tau * ROOT_MEAN + root_eta) * root_var;
        let mu_root = root_mean + root_var.sqrt() * normal_draw(rng);

        let mut mu_fam = [mu_root; 5];
        for fam in FaultFamily::ALL {
            let fi = fam.index();
            let (fp, fe) = fam_stats[fi];
            let tau = 1.0 / FAMILY_VAR;
            let var = 1.0 / (tau + fp);
            let mean = (tau * mu_root + fe) * var;
            mu_fam[fi] = mean + var.sqrt() * normal_draw(rng);
        }

        let mut mu_kind: BTreeMap<FaultKind, f64> = BTreeMap::new();
        for cand in candidates {
            if mu_kind.contains_key(&cand.kind) {
                continue;
            }
            let fi = FaultFamily::of(cand.kind).index();
            let (kp, ke) = kind_stats.get(&cand.kind).copied().unwrap_or((0.0, 0.0));
            let tau = 1.0 / KIND_VAR;
            let var = 1.0 / (tau + kp);
            let mean = (tau * mu_fam[fi] + ke) * var;
            mu_kind.insert(cand.kind, mean + var.sqrt() * normal_draw(rng));
        }

        let mut best_idx = None;
        let mut best_val = f64::NEG_INFINITY;
        for (idx, cand) in candidates.iter().enumerate() {
            if let Some(ff) = forced_family {
                if FaultFamily::of(cand.kind) != ff {
                    continue;
                }
            }
            let k_sample = mu_kind[&cand.kind];
            let (lp, le) = leaf_stats.get(cand).copied().unwrap_or((0.0, 0.0));
            let tau = 1.0 / LEAF_VAR;
            let var = 1.0 / (tau + lp);
            let mean = (tau * k_sample + le) * var;
            let draw = mean + var.sqrt() * normal_draw(rng);
            let bonus = prior_bonuses.get(idx).copied().unwrap_or(0.0);
            let mult = tabu_multipliers.get(idx).copied().unwrap_or(1.0);
            let scored = (draw + bonus) * mult;
            if scored > best_val {
                best_val = scored;
                best_idx = Some(idx);
            }
        }
        best_idx.or(Some(0))
    }

    /// Sample the secondary (`k_idx > 0`) fault in a compound step via exact
    /// ancestral HierTS + Bayesian Ridge pairwise family synergy + a mild
    /// cross-family diversity bonus, avoiding deterministic argmax collapse.
    pub fn sample_compound_second(
        &self,
        first_kind: FaultKind,
        candidates: &[DiscreteActionKey],
        tabu_multipliers: &[f64],
        prior_bonuses: &[f64],
        rng: &mut Rng,
    ) -> Option<usize> {
        if candidates.is_empty() {
            return None;
        }
        let first_fam = FaultFamily::of(first_kind);
        let (root_prec, root_eta, fam_stats, kind_stats, leaf_stats) = self.bottom_up(candidates);
        let root_tau = 1.0 / ROOT_VAR;
        let root_var = 1.0 / (root_tau + root_prec);
        let root_mean = (root_tau * ROOT_MEAN + root_eta) * root_var;
        let mu_root = root_mean + root_var.sqrt() * normal_draw(rng);

        let mut mu_fam = [mu_root; 5];
        for fam in FaultFamily::ALL {
            let fi = fam.index();
            let (fp, fe) = fam_stats[fi];
            let tau = 1.0 / FAMILY_VAR;
            let var = 1.0 / (tau + fp);
            let mean = (tau * mu_root + fe) * var;
            mu_fam[fi] = mean + var.sqrt() * normal_draw(rng);
        }

        let mut mu_kind: BTreeMap<FaultKind, f64> = BTreeMap::new();
        for cand in candidates {
            if mu_kind.contains_key(&cand.kind) {
                continue;
            }
            let fi = FaultFamily::of(cand.kind).index();
            let (kp, ke) = kind_stats.get(&cand.kind).copied().unwrap_or((0.0, 0.0));
            let tau = 1.0 / KIND_VAR;
            let var = 1.0 / (tau + kp);
            let mean = (tau * mu_fam[fi] + ke) * var;
            mu_kind.insert(cand.kind, mean + var.sqrt() * normal_draw(rng));
        }

        let mut best_idx = None;
        let mut best_val = f64::NEG_INFINITY;
        for (idx, cand) in candidates.iter().enumerate() {
            let k_sample = mu_kind[&cand.kind];
            let (lp, le) = leaf_stats.get(cand).copied().unwrap_or((0.0, 0.0));
            let tau = 1.0 / LEAF_VAR;
            let var = 1.0 / (tau + lp);
            let mean = (tau * k_sample + le) * var;
            let draw = mean + var.sqrt() * normal_draw(rng);
            let syn = self.family_pair_synergy(first_kind, cand.kind);
            let cross_fam_bonus = if FaultFamily::of(cand.kind) != first_fam {
                0.08
            } else {
                0.0
            };
            let bonus = prior_bonuses.get(idx).copied().unwrap_or(0.0);
            let mult = tabu_multipliers.get(idx).copied().unwrap_or(1.0);
            let scored = (draw + syn + cross_fam_bonus + bonus) * mult;
            if scored > best_val {
                best_val = scored;
                best_idx = Some(idx);
            }
        }
        best_idx.or(Some(0))
    }

    #[allow(clippy::type_complexity)]
    fn bottom_up(
        &self,
        candidates: &[DiscreteActionKey],
    ) -> (
        f64,
        f64,
        [(f64, f64); 5],
        BTreeMap<FaultKind, (f64, f64)>,
        BTreeMap<DiscreteActionKey, (f64, f64)>,
    ) {
        let mut leaf_stats: BTreeMap<DiscreteActionKey, (f64, f64)> = BTreeMap::new();
        let mut kind_stats: BTreeMap<FaultKind, (f64, f64)> = BTreeMap::new();
        let mut fam_stats = [(0.0f64, 0.0f64); 5];

        // Include every observed leaf in the tree (not just current candidates)
        // so sibling knowledge transfers across cells and waves.
        for (key, st) in &self.leaves {
            let eff_n = st.count + f64::from(st.in_flight);
            if eff_n <= 0.0 {
                continue;
            }
            let emp = st.empirical_mean(ROOT_MEAN);
            let eff_s = st.reward_sum + emp * f64::from(st.in_flight);
            let lp = eff_n / OBS_VAR;
            let le = eff_s / OBS_VAR;
            leaf_stats.insert(key.clone(), (lp, le));

            let (mp, me) = pass_up(lp, le, LEAF_VAR);
            let k_entry = kind_stats.entry(key.kind).or_default();
            k_entry.0 += mp;
            k_entry.1 += me;
        }
        // Ensure every candidate has an entry (0, 0) if unobserved.
        for cand in candidates {
            leaf_stats.entry(cand.clone()).or_default();
        }
        for (&kind, &(kp, ke)) in &kind_stats {
            let (mp, me) = pass_up(kp, ke, KIND_VAR);
            let fi = FaultFamily::of(kind).index();
            fam_stats[fi].0 += mp;
            fam_stats[fi].1 += me;
        }
        let mut root_prec = 0.0;
        let mut root_eta = 0.0;
        for &(fp, fe) in &fam_stats {
            let (mp, me) = pass_up(fp, fe, FAMILY_VAR);
            root_prec += mp;
            root_eta += me;
        }
        (root_prec, root_eta, fam_stats, kind_stats, leaf_stats)
    }
}

fn pass_up(prec: f64, eta: f64, edge_var: f64) -> (f64, f64) {
    if prec <= 0.0 {
        return (0.0, 0.0);
    }
    let denom = 1.0 + edge_var * prec;
    (prec / denom, eta / denom)
}

fn ridge_kind_slot(kind: FaultKind) -> Option<usize> {
    let idx = match kind {
        FaultKind::Crash => 0,
        FaultKind::CrashRecovery => 1,
        FaultKind::Pause => 2,
        FaultKind::Partition => 3,
        FaultKind::QuorumSplit => 4,
        FaultKind::BridgePartition => 5,
        FaultKind::ClientMinority => 6,
        FaultKind::AsymPartition => 7,
        FaultKind::NetShape => 8,
        FaultKind::PeerDelay => 9,
        FaultKind::TcpReset => 10,
        FaultKind::DropConn => 11,
        FaultKind::Stop => 12,
        FaultKind::Throttle => 13,
        FaultKind::Drift => 14,
        FaultKind::ClockSkew => 15,
        FaultKind::FreezeProcess => 16,
        FaultKind::DiskLatency => 17,
        FaultKind::PctPreempt | FaultKind::Preempt => 18,
        _ => return None,
    };
    Some(1 + idx)
}

fn family_pair_index(a: FaultFamily, b: FaultFamily) -> usize {
    let (lo, hi) = if a.index() <= b.index() {
        (a.index(), b.index())
    } else {
        (b.index(), a.index())
    };
    // Triangular index over 5 families: 0..15, placed at offset 20..35.
    let tri = lo * 5 - (lo * (lo.saturating_sub(1))) / 2 + (hi - lo);
    20 + tri
}

fn ridge_features(kinds: &[FaultKind]) -> [f64; RIDGE_DIM] {
    let mut x = [0.0; RIDGE_DIM];
    x[0] = 1.0;
    for &k in kinds {
        if let Some(slot) = ridge_kind_slot(k) {
            x[slot] = 1.0;
        }
    }
    for i in 0..kinds.len() {
        for j in (i + 1)..kinds.len() {
            x[family_pair_index(FaultFamily::of(kinds[i]), FaultFamily::of(kinds[j]))] = 1.0;
        }
    }
    x
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hierts_transfers_family_signal_to_untried_sibling_on_pull_two() {
        let mut ts = SharedHierTS::default();
        let crash_primary = DiscreteActionKey::new(FaultKind::Crash, OrbitRole::Primary, "ev");
        let crash_rec_peer =
            DiscreteActionKey::new(FaultKind::CrashRecovery, OrbitRole::ActivePeer, "ev");
        let drift_peer = DiscreteActionKey::new(FaultKind::Drift, OrbitRole::ActivePeer, "ev");

        // Strong positive signal on Crash (CrashDisk family), zero on ClockSkew (DiskClock family).
        for _ in 0..3 {
            ts.update_leaf(&crash_primary, 1.0, 1.0);
            ts.update_leaf(
                &DiscreteActionKey::new(FaultKind::ClockSkew, OrbitRole::Primary, "ev"),
                1.0,
                0.0,
            );
        }
        let means = ts.posterior_means(&[crash_rec_peer, drift_peer]);
        assert!(
            means[0] > means[1] + 0.1,
            "untried CrashDisk sibling ({:.3}) must outrank untried DiskClock sibling ({:.3})",
            means[0],
            means[1]
        );
    }

    #[test]
    fn ridge_learns_pairwise_synergy_and_shrink_counterfactual_removes_bystander() {
        let mut ts = SharedHierTS::default();
        for _ in 0..6 {
            ts.update_ridge(&[FaultKind::ClockSkew, FaultKind::ClientMinority], 1.0);
            ts.update_ridge(&[FaultKind::ClockSkew], 0.1);
            ts.update_ridge(&[FaultKind::ClientMinority], 0.1);
        }
        let syn = ts.family_pair_synergy(FaultKind::ClockSkew, FaultKind::ClientMinority);
        assert!(
            syn > 0.05,
            "expected positive DiskClock+Topology synergy, got {syn}"
        );

        let bystander = DiscreteActionKey::new(FaultKind::Throttle, OrbitRole::Quiet, "ev");
        ts.update_leaf(&bystander, 1.0, 0.8);
        let before = ts.posterior_means(std::slice::from_ref(&bystander))[0];
        ts.apply_shrink_counterfactual(std::slice::from_ref(&bystander), 0.8);
        let after = ts.posterior_means(std::slice::from_ref(&bystander))[0];
        assert!(after < before);
    }

    #[test]
    fn compound_second_samples_diverse_cross_family_partners() {
        let mut ts = SharedHierTS::default();
        let cands = vec![
            DiscreteActionKey::new(FaultKind::Crash, OrbitRole::Primary, "scene:orbit"),
            DiscreteActionKey::new(FaultKind::Partition, OrbitRole::Primary, "scene:orbit"),
            DiscreteActionKey::new(FaultKind::ClockSkew, OrbitRole::Primary, "scene:orbit"),
            DiscreteActionKey::new(FaultKind::Pause, OrbitRole::Primary, "scene:orbit"),
        ];
        // Even after Crash receives one high reward, sample_compound_second
        // must still explore cross-family partners instead of collapsing to 0.
        ts.update_leaf(&cands[0], 1.0, 1.0);
        let mut rng = Rng::new(7);
        let mut picked = std::collections::BTreeSet::new();
        for _ in 0..40 {
            let idx = ts
                .sample_compound_second(FaultKind::Crash, &cands, &[1.0; 4], &[], &mut rng)
                .unwrap();
            picked.insert(idx);
        }
        assert!(
            picked.len() >= 3,
            "expected compound sampling to explore >=3 distinct partners, got {picked:?}"
        );
    }

    #[test]
    fn initial_slots_stratify_across_all_feasible_fault_families() {
        let mut ts = SharedHierTS::default();
        let cands = vec![
            DiscreteActionKey::new(FaultKind::Crash, OrbitRole::Primary, "scene:orbit"),
            DiscreteActionKey::new(FaultKind::Pause, OrbitRole::Primary, "scene:orbit"),
            DiscreteActionKey::new(FaultKind::Partition, OrbitRole::Primary, "scene:orbit"),
            DiscreteActionKey::new(FaultKind::PeerDelay, OrbitRole::Primary, "scene:orbit"),
            DiscreteActionKey::new(FaultKind::ClockSkew, OrbitRole::Primary, "scene:orbit"),
        ];
        let mut rng = Rng::new(42);
        let mut families_hit = std::collections::BTreeSet::new();
        for seq in 0..5 {
            let idx = ts
                .sample_action(&cands, &[1.0; 5], &[0.0; 5], seq, &mut rng)
                .unwrap();
            ts.mark_in_flight(&cands[idx]);
            families_hit.insert(FaultFamily::of(cands[idx].kind));
        }
        assert_eq!(
            families_hit.len(),
            5,
            "first 5 in-flight slots must cover all 5 active families: {families_hit:?}"
        );
    }
}
