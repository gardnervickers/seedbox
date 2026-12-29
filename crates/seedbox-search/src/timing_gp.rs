//! Small-budget 2D log-space timing optimization (`timing_gp.rs`).
//!
//! Optimizes `(offset/lead_ns, duration_ns)` in normalized log-space `[0, 1]^2`:
//! - For `n < 4` observations in a pool: deterministic 2D R2 Kronecker QMC
//!   ensuring clean corner/interior coverage of `(early/late) x (short/long)`.
//! - For `n >= 4` (capped at 32 diversity-retained points per `FaultKind`,
//!   falling back to `FaultFamily`): pure-Rust 2D isotropic Matérn-5/2 GP
//!   Thompson Sampling via Cholesky factorization (`< 0.05 ms`, zero external
//!   crates) with González batch local repulsion against in-flight wave slots.
use crate::{faults::FaultKind, hier_ts::FaultFamily, Rng};
use std::{collections::BTreeMap, sync::OnceLock};

/// Maximum retained GP observations per pool (keeps Cholesky <= 32x32).
const MAX_GP_POINTS: usize = 32;
/// Number of Halton candidate points evaluated per Thompson sample.
const CANDIDATE_GRID: usize = 32;
const LENGTHSCALE: f64 = 0.30;
const SIGNAL_VAR: f64 = 0.25;
const NOISE_VAR: f64 = 0.10;
const PRIOR_MEAN: f64 = 0.25;
const REPULSION_SIGMA: f64 = 0.15;

/// One observed 2D timing point in `[0, 1]^2` with its bounded reward `y`.
#[derive(Clone, Copy, Debug)]
struct TimingObs {
    z: [f64; 2],
    y: f64,
}

#[derive(Clone, Debug)]
struct CachedGridPosterior {
    means: [f64; CANDIDATE_GRID],
    /// Lower-triangular Cholesky factor `L_post` (`CANDIDATE_GRID x CANDIDATE_GRID`)
    /// when positive-definite, or `None` if diagonal fallback is needed.
    l_post: Option<Vec<f64>>,
    diag_std: [f64; CANDIDATE_GRID],
}

#[derive(Clone, Debug, Default)]
struct TimingPool {
    obs: Vec<TimingObs>,
    qmc_cursor: usize,
    cached: Option<CachedGridPosterior>,
}

/// Pooled 2D timing optimizer keyed by `FaultKind` with `FaultFamily` fallback.
#[derive(Clone, Debug, Default)]
pub struct TimingGpPool {
    by_kind: BTreeMap<FaultKind, TimingPool>,
    by_family: BTreeMap<FaultFamily, TimingPool>,
}

impl TimingGpPool {
    /// Suggest a normalized 2D timing coordinate `z in [0, 1]^2` for `kind`,
    /// repelling any same-wave `in_flight` coordinates via González's kernel.
    pub fn suggest(
        &mut self,
        kind: FaultKind,
        use_gp: bool,
        in_flight: &[[f64; 2]],
        near_miss_centers: &[[f64; 2]],
        rng: &mut Rng,
    ) -> [f64; 2] {
        let family = FaultFamily::of(kind);
        let pool = self.by_kind.entry(kind).or_default();
        if !use_gp
            || (pool.obs.len() < 4 && self.by_family.get(&family).is_none_or(|f| f.obs.len() < 4))
        {
            let idx = pool.qmc_cursor;
            pool.qmc_cursor = pool.qmc_cursor.saturating_add(1);
            let mut z = r2_quasirandom(idx);
            if !in_flight.is_empty() {
                // Pick the best of 8 consecutive R2 points under batch repulsion.
                let mut best_z = z;
                let mut best_rep = batch_repulsion(z, in_flight);
                for k in 1..8 {
                    let cand = r2_quasirandom(idx + k);
                    let rep = batch_repulsion(cand, in_flight);
                    if rep > best_rep {
                        best_rep = rep;
                        best_z = cand;
                    }
                }
                z = best_z;
            }
            return z;
        }

        let use_kind_pool = pool.obs.len() >= 4;
        if near_miss_centers.is_empty() {
            let target_pool = if use_kind_pool {
                self.by_kind.get_mut(&kind).expect("inserted above")
            } else {
                self.by_family.get_mut(&family).expect("checked >= 4")
            };
            if target_pool.cached.is_none() {
                target_pool.cached = build_cached_grid_posterior(&target_pool.obs);
            }
            if let Some(ref post) = target_pool.cached {
                return sample_from_cached_posterior(post, in_flight, rng);
            }
            return r2_quasirandom(target_pool.obs.len());
        }

        let obs = if use_kind_pool {
            &self.by_kind[&kind].obs
        } else {
            &self.by_family.get(&family).expect("checked >= 4").obs
        };
        gp_thompson_select(obs, in_flight, near_miss_centers, rng)
    }

    /// Record an observed timing point `(z, reward)` into both the `FaultKind`
    /// and `FaultFamily` pools.
    pub fn observe(&mut self, kind: FaultKind, z: [f64; 2], reward: f64) {
        let z = [z[0].clamp(0.0, 1.0), z[1].clamp(0.0, 1.0)];
        let y = reward.clamp(0.0, 1.0);
        let kp = self.by_kind.entry(kind).or_default();
        push_bounded(&mut kp.obs, TimingObs { z, y });
        kp.cached = None;
        let family = FaultFamily::of(kind);
        let fp = self.by_family.entry(family).or_default();
        push_bounded(&mut fp.obs, TimingObs { z, y });
        fp.cached = None;
    }
}

/// Map normalized `z1 in [0, 1]` to a log-spaced offset in `[lo_ns, hi_ns]`.
pub fn decode_log_offset_ns(z1: f64, lo_ns: u64, hi_ns: u64) -> u64 {
    if hi_ns <= lo_ns {
        return lo_ns;
    }
    let span = (hi_ns - lo_ns) as f64;
    let eps = (span / 20.0).clamp(1.0, 1_000_000.0);
    let a = (lo_ns as f64 + eps).ln();
    let b = (hi_ns as f64 + eps).ln();
    let val = (a + z1.clamp(0.0, 1.0) * (b - a)).exp() - eps;
    (val.round() as u64).clamp(lo_ns, hi_ns)
}

/// Map normalized `z2 in [0, 1]` to a log-spaced duration in `[lo_ns, hi_ns]`.
pub fn decode_log_duration_ns(z2: f64, lo_ns: u64, hi_ns: u64) -> u64 {
    if hi_ns <= lo_ns {
        return lo_ns;
    }
    let lo = lo_ns.max(1) as f64;
    let hi = hi_ns.max(lo_ns.max(1)) as f64;
    let val = (lo.ln() + z2.clamp(0.0, 1.0) * (hi.ln() - lo.ln())).exp();
    (val.round() as u64).clamp(lo_ns, hi_ns)
}

/// Deterministic 2D R2 Kronecker low-discrepancy sequence in `[0, 1)^2`.
pub fn r2_quasirandom(index: usize) -> [f64; 2] {
    const PHI2: f64 = 1.324717957244746;
    const A1: f64 = 1.0 / PHI2;
    const A2: f64 = 1.0 / (PHI2 * PHI2);
    let n = (index + 1) as f64;
    let x = (0.5 + n * A1).fract();
    let y = (0.5 + n * A2).fract();
    [x, y]
}

fn halton(mut index: usize, base: usize) -> f64 {
    let mut f = 1.0;
    let mut r = 0.0;
    while index > 0 {
        f /= base as f64;
        r += f * (index % base) as f64;
        index /= base;
    }
    r
}

fn push_bounded(obs: &mut Vec<TimingObs>, item: TimingObs) {
    if obs.len() < MAX_GP_POINTS {
        obs.push(item);
        return;
    }
    // Retain highest-reward points + spatial diversity by replacing the lowest
    // reward observation among the oldest half.
    let half = obs.len() / 2;
    if let Some((idx, _)) = obs[..half]
        .iter()
        .enumerate()
        .min_by(|a, b| a.1.y.total_cmp(&b.1.y))
    {
        obs[idx] = item;
    }
}

fn matern52(a: [f64; 2], b: [f64; 2]) -> f64 {
    let dx = a[0] - b[0];
    let dy = a[1] - b[1];
    let r = (dx * dx + dy * dy).sqrt() / LENGTHSCALE;
    let s = 5.0_f64.sqrt() * r;
    SIGNAL_VAR * (1.0 + s + s * s / 3.0) * (-s).exp()
}

fn batch_repulsion(z: [f64; 2], in_flight: &[[f64; 2]]) -> f64 {
    let denom = 2.0 * REPULSION_SIGMA * REPULSION_SIGMA;
    let mut prod = 1.0;
    for &p in in_flight {
        let dx = z[0] - p[0];
        let dy = z[1] - p[1];
        let d2 = dx * dx + dy * dy;
        prod *= 1.0 - (-d2 / denom).exp();
    }
    prod
}

/// Deterministic Marsaglia polar normal draw using only `+`, `*`, `/`, `ln`, `sqrt`.
pub(crate) fn normal_draw(rng: &mut Rng) -> f64 {
    loop {
        let u = (rng.next_u64() as f64 / (u64::MAX as f64 + 1.0)) * 2.0 - 1.0;
        let v = (rng.next_u64() as f64 / (u64::MAX as f64 + 1.0)) * 2.0 - 1.0;
        let s = u * u + v * v;
        if s > 1e-12 && s < 1.0 {
            return u * (-2.0 * s.ln() / s).sqrt();
        }
    }
}

/// Cholesky decomposition `L * L^T = A` for symmetric positive-definite `n x n`.
fn cholesky(a: &[f64], n: usize) -> Option<Vec<f64>> {
    let mut l = vec![0.0; n * n];
    for i in 0..n {
        for j in 0..=i {
            let mut sum = a[i * n + j];
            for k in 0..j {
                sum -= l[i * n + k] * l[j * n + k];
            }
            if i == j {
                if sum <= 1e-12 {
                    return None;
                }
                l[i * n + j] = sum.sqrt();
            } else {
                l[i * n + j] = sum / l[j * n + j];
            }
        }
    }
    Some(l)
}

fn solve_lower(l: &[f64], n: usize, b: &[f64]) -> Vec<f64> {
    let mut x = vec![0.0; n];
    for i in 0..n {
        let mut sum = b[i];
        for k in 0..i {
            sum -= l[i * n + k] * x[k];
        }
        x[i] = sum / l[i * n + i];
    }
    x
}

fn solve_upper_t(l: &[f64], n: usize, b: &[f64]) -> Vec<f64> {
    let mut x = vec![0.0; n];
    for i in (0..n).rev() {
        let mut sum = b[i];
        for k in (i + 1)..n {
            sum -= l[k * n + i] * x[k];
        }
        x[i] = sum / l[i * n + i];
    }
    x
}

struct HaltonPriorCache {
    points: [[f64; 2]; CANDIDATE_GRID],
    /// Precomputed `CANDIDATE_GRID x CANDIDATE_GRID` prior kernel matrix `K_{**}`.
    k_grid: [f64; CANDIDATE_GRID * CANDIDATE_GRID],
}

fn halton_prior_cache() -> &'static HaltonPriorCache {
    static CACHE: OnceLock<HaltonPriorCache> = OnceLock::new();
    CACHE.get_or_init(|| {
        let mut points = [[0.0; 2]; CANDIDATE_GRID];
        for (i, slot) in points.iter_mut().enumerate() {
            *slot = [halton(i + 1, 2), halton(i + 1, 3)];
        }
        let mut k_grid = [0.0; CANDIDATE_GRID * CANDIDATE_GRID];
        for a in 0..CANDIDATE_GRID {
            k_grid[a * CANDIDATE_GRID + a] = SIGNAL_VAR;
            for b in 0..a {
                let k = matern52(points[a], points[b]);
                k_grid[a * CANDIDATE_GRID + b] = k;
                k_grid[b * CANDIDATE_GRID + a] = k;
            }
        }
        HaltonPriorCache { points, k_grid }
    })
}

fn solve_lower_into(l: &[f64], n: usize, b: &[f64], out: &mut [f64]) {
    for i in 0..n {
        let mut sum = b[i];
        let row = i * n;
        for k in 0..i {
            sum -= l[row + k] * out[k];
        }
        out[i] = sum / l[row + i];
    }
}

fn build_cached_grid_posterior(obs: &[TimingObs]) -> Option<CachedGridPosterior> {
    let n = obs.len();
    let mut k_mat = vec![0.0; n * n];
    for i in 0..n {
        k_mat[i * n + i] = SIGNAL_VAR + NOISE_VAR + 1e-6;
        for j in 0..i {
            let k = matern52(obs[i].z, obs[j].z);
            k_mat[i * n + j] = k;
            k_mat[j * n + i] = k;
        }
    }
    let l = cholesky(&k_mat, n)?;
    let y_centered: Vec<f64> = obs.iter().map(|o| o.y - PRIOR_MEAN).collect();
    let tmp = solve_lower(&l, n, &y_centered);
    let alpha = solve_upper_t(&l, n, &tmp);

    let cache = halton_prior_cache();
    let m = CANDIDATE_GRID;
    let mut means = [0.0; CANDIDATE_GRID];
    let mut v_mat = vec![0.0; m * n];
    let mut k_star = vec![0.0; n];
    for (idx, &cand) in cache.points.iter().enumerate() {
        for (i, o) in obs.iter().enumerate() {
            k_star[i] = matern52(cand, o.z);
        }
        means[idx] = PRIOR_MEAN + k_star.iter().zip(&alpha).map(|(k, a)| k * a).sum::<f64>();
        solve_lower_into(&l, n, &k_star, &mut v_mat[idx * n..(idx + 1) * n]);
    }

    let mut post_cov = vec![0.0; m * m];
    let mut diag_std = [0.0; CANDIDATE_GRID];
    for a in 0..m {
        let va = &v_mat[a * n..(a + 1) * n];
        for b in 0..=a {
            let vb = &v_mat[b * n..(b + 1) * n];
            let dot: f64 = va.iter().zip(vb).map(|(x, y)| x * y).sum();
            let c = cache.k_grid[a * m + b] - dot;
            post_cov[a * m + b] = c;
            post_cov[b * m + a] = c;
        }
        let diag = post_cov[a * m + a].max(0.0) + 1e-5;
        post_cov[a * m + a] = diag;
        diag_std[a] = diag.sqrt();
    }
    let l_post = cholesky(&post_cov, m);
    Some(CachedGridPosterior {
        means,
        l_post,
        diag_std,
    })
}

fn sample_from_cached_posterior(
    post: &CachedGridPosterior,
    in_flight: &[[f64; 2]],
    rng: &mut Rng,
) -> [f64; 2] {
    let cache = halton_prior_cache();
    let m = CANDIDATE_GRID;
    let mut eps = [0.0; CANDIDATE_GRID];
    for e in &mut eps {
        *e = normal_draw(rng);
    }
    let mut best_z = cache.points[0];
    let mut best_score = f64::NEG_INFINITY;
    for a in 0..m {
        let sample = if let Some(ref l_post) = post.l_post {
            let mut draw = post.means[a];
            let row = a * m;
            for b in 0..=a {
                draw += l_post[row + b] * eps[b];
            }
            draw.max(0.0)
        } else {
            (post.means[a] + post.diag_std[a] * eps[a]).max(0.0)
        };
        let cand = cache.points[a];
        let rep = if in_flight.is_empty() {
            1.0
        } else {
            batch_repulsion(cand, in_flight).max(0.05)
        };
        let score = sample * rep;
        if score > best_score {
            best_score = score;
            best_z = cand;
        }
    }
    best_z
}

fn gp_thompson_select(
    obs: &[TimingObs],
    in_flight: &[[f64; 2]],
    near_miss_centers: &[[f64; 2]],
    rng: &mut Rng,
) -> [f64; 2] {
    let n = obs.len();
    let mut k_mat = vec![0.0; n * n];
    for i in 0..n {
        k_mat[i * n + i] = SIGNAL_VAR + NOISE_VAR + 1e-6;
        for j in 0..i {
            let k = matern52(obs[i].z, obs[j].z);
            k_mat[i * n + j] = k;
            k_mat[j * n + i] = k;
        }
    }
    let Some(l) = cholesky(&k_mat, n) else {
        return r2_quasirandom(n);
    };
    let y_centered: Vec<f64> = obs.iter().map(|o| o.y - PRIOR_MEAN).collect();
    let tmp = solve_lower(&l, n, &y_centered);
    let alpha = solve_upper_t(&l, n, &tmp);

    // Build deterministic candidate set: 32 cached Halton points + local
    // perturbations around near-miss watermark centers (Stage IV).
    let cache = halton_prior_cache();
    let extra = near_miss_centers.len().min(4);
    let mut candidates = Vec::with_capacity(CANDIDATE_GRID + extra);
    candidates.extend_from_slice(&cache.points);
    for &center in near_miss_centers.iter().take(4) {
        let j1 = normal_draw(rng) * 0.08;
        let j2 = normal_draw(rng) * 0.08;
        candidates.push([
            (center[0] + j1).clamp(0.0, 1.0),
            (center[1] + j2).clamp(0.0, 1.0),
        ]);
    }

    let m = candidates.len();
    let mut means = Vec::with_capacity(m);
    let mut v_mat = vec![0.0; m * n];
    let mut k_star = vec![0.0; n];
    for (idx, &cand) in candidates.iter().enumerate() {
        for (i, o) in obs.iter().enumerate() {
            k_star[i] = matern52(cand, o.z);
        }
        let mean = PRIOR_MEAN + k_star.iter().zip(&alpha).map(|(k, a)| k * a).sum::<f64>();
        means.push(mean);
        solve_lower_into(&l, n, &k_star, &mut v_mat[idx * n..(idx + 1) * n]);
    }

    // Exact joint posterior covariance `Sigma_* = K_{**} - V^T V` so correlated
    // candidates do not get independent extreme-value lottery tickets.
    let mut post_cov = vec![0.0; m * m];
    for a in 0..m {
        let va = &v_mat[a * n..(a + 1) * n];
        for b in 0..=a {
            let vb = &v_mat[b * n..(b + 1) * n];
            let dot: f64 = va.iter().zip(vb).map(|(x, y)| x * y).sum();
            let k_ab = if a < CANDIDATE_GRID && b < CANDIDATE_GRID {
                cache.k_grid[a * CANDIDATE_GRID + b]
            } else {
                matern52(candidates[a], candidates[b])
            };
            let c = k_ab - dot;
            post_cov[a * m + b] = c;
            post_cov[b * m + a] = c;
        }
        post_cov[a * m + a] = post_cov[a * m + a].max(0.0) + 1e-5;
    }

    let eps: Vec<f64> = (0..m).map(|_| normal_draw(rng)).collect();
    let samples: Vec<f64> = if let Some(l_post) = cholesky(&post_cov, m) {
        (0..m)
            .map(|a| {
                let mut draw = means[a];
                for b in 0..=a {
                    draw += l_post[a * m + b] * eps[b];
                }
                draw.max(0.0)
            })
            .collect()
    } else {
        (0..m)
            .map(|a| (means[a] + post_cov[a * m + a].sqrt() * eps[a]).max(0.0))
            .collect()
    };

    let mut best_z = candidates[0];
    let mut best_score = f64::NEG_INFINITY;
    for (idx, &cand) in candidates.iter().enumerate() {
        let rep = if in_flight.is_empty() {
            1.0
        } else {
            batch_repulsion(cand, in_flight).max(0.05)
        };
        let score = samples[idx] * rep;
        if score > best_score {
            best_score = score;
            best_z = cand;
        }
    }
    best_z
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gp_concentrates_near_high_reward_timing_region_and_repels_in_flight() {
        let mut pool = TimingGpPool::default();
        for _ in 0..8 {
            pool.observe(FaultKind::Partition, [0.85, 0.80], 0.95);
            pool.observe(FaultKind::Partition, [0.15, 0.20], 0.05);
        }
        let mut rng = Rng::new(7);
        let mut near_high = 0;
        let mut near_bad = 0;
        for _ in 0..20 {
            let z = pool.suggest(FaultKind::Partition, true, &[], &[], &mut rng);
            if z[0] > 0.5 && z[1] > 0.5 {
                near_high += 1;
            }
            if z[0] < 0.5 && z[1] < 0.5 {
                near_bad += 1;
            }
        }
        assert!(
            near_high >= 11 && near_bad <= 2,
            "expected GP to favor high-reward quadrant and avoid bad quadrant: high={near_high}/20 bad={near_bad}/20"
        );

        // Once the remaining two quadrants also observe low reward, exploitation concentrates tightly.
        for _ in 0..4 {
            pool.observe(FaultKind::Partition, [0.15, 0.85], 0.05);
            pool.observe(FaultKind::Partition, [0.85, 0.15], 0.05);
        }
        let mut concentrated = 0;
        for _ in 0..20 {
            let z = pool.suggest(FaultKind::Partition, true, &[], &[], &mut rng);
            if z[0] > 0.5 && z[1] > 0.5 {
                concentrated += 1;
            }
        }
        assert!(
            concentrated >= 15,
            "expected tight concentration once all quadrants sampled: {concentrated}/20"
        );

        // Repulsion pushes a second concurrent slot away from [0.85, 0.80].
        let repelled = pool.suggest(FaultKind::Partition, true, &[[0.85, 0.80]], &[], &mut rng);
        let dist = ((repelled[0] - 0.85).powi(2) + (repelled[1] - 0.80).powi(2)).sqrt();
        assert!(dist > 0.05, "expected batch repulsion, dist={dist}");
    }

    #[test]
    fn log_decoders_stay_within_bounds() {
        assert_eq!(
            decode_log_offset_ns(0.0, 10_000_000, 500_000_000),
            10_000_000
        );
        assert_eq!(
            decode_log_offset_ns(1.0, 10_000_000, 500_000_000),
            500_000_000
        );
        let mid = decode_log_duration_ns(0.5, 100_000_000, 1_600_000_000);
        assert!(
            mid > 350_000_000 && mid < 450_000_000,
            "geometric midpoint ~400ms, got {mid}"
        );
    }
}
