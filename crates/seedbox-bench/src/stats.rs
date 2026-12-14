//! The fixed-N rule (DESIGN §6): ABBA block datum, a t interval on the log
//! scale, four verdicts, and the in-session A/A validity check.
use serde::Serialize;

/// Two-sided 97.5 % quantile of Student's t for `df` degrees of freedom.
pub fn t975(df: usize) -> f64 {
    const TABLE: [f64; 30] = [
        12.706, 4.303, 3.182, 2.776, 2.571, 2.447, 2.365, 2.306, 2.262, 2.228, 2.201, 2.179, 2.160,
        2.145, 2.131, 2.120, 2.110, 2.101, 2.093, 2.086, 2.080, 2.074, 2.069, 2.064, 2.060, 2.056,
        2.052, 2.048, 2.045, 2.042,
    ];
    match df {
        0 => f64::INFINITY,
        1..=30 => TABLE[df - 1],
        _ => 1.96 + 2.4 / df as f64,
    }
}

/// One block's datum: the mean log ratio of its two B/A pairs. For an A/A
/// block the second label's launches stand in for B.
pub fn block_datum(a1: f64, b1: f64, a2: f64, b2: f64) -> f64 {
    0.5 * ((b1 / a1).ln() + (b2 / a2).ln())
}

/// A t interval over block data, kept on the log scale and reported as
/// percent change of B against A.
#[derive(Clone, Debug, Serialize, PartialEq)]
pub struct Interval {
    pub blocks: usize,
    pub mean_pct: f64,
    pub median_pct: f64,
    pub lo_pct: f64,
    pub hi_pct: f64,
    /// SD of the block data, as a percentage (log scale × 100).
    pub sd_pct: f64,
}

fn pct(log: f64) -> f64 {
    100.0 * (log.exp() - 1.0)
}

impl Interval {
    /// None with fewer than two blocks: no interval exists.
    pub fn of(data: &[f64]) -> Option<Self> {
        let n = data.len();
        if n < 2 {
            return None;
        }
        let mean = data.iter().sum::<f64>() / n as f64;
        let var = data.iter().map(|d| (d - mean).powi(2)).sum::<f64>() / (n - 1) as f64;
        let half = t975(n - 1) * var.sqrt() / (n as f64).sqrt();
        let mut sorted = data.to_vec();
        sorted.sort_by(f64::total_cmp);
        let median = if n % 2 == 1 {
            sorted[n / 2]
        } else {
            0.5 * (sorted[n / 2 - 1] + sorted[n / 2])
        };
        Some(Self {
            blocks: n,
            mean_pct: pct(mean),
            median_pct: pct(median),
            lo_pct: pct(mean - half),
            hi_pct: pct(mean + half),
            sd_pct: 100.0 * var.sqrt(),
        })
    }
    fn inside(&self, margin: f64) -> bool {
        self.lo_pct > -margin && self.hi_pct < margin
    }
    fn overlaps(&self, other: &Interval) -> bool {
        self.lo_pct <= other.hi_pct && other.lo_pct <= self.hi_pct
    }
}

#[derive(Clone, Copy, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Verdict {
    Equivalent,
    Benefit,
    Harm,
    Inconclusive,
}

/// Rule 4, then rule 6 when an A/A interval was measured: equivalence first;
/// a direction only when the interval excludes zero and the session's own
/// A/A interval includes zero without overlapping it. Returns the verdict and
/// why, in words for the report.
pub fn verdict(ab: Option<&Interval>, aa: Option<&Interval>, margin: f64) -> (Verdict, String) {
    let Some(ab) = ab else {
        return (
            Verdict::Inconclusive,
            "fewer than two valid A/B blocks".into(),
        );
    };
    let raw = if ab.inside(margin) {
        Verdict::Equivalent
    } else if ab.hi_pct < 0.0 {
        Verdict::Benefit
    } else if ab.lo_pct > 0.0 {
        Verdict::Harm
    } else {
        return (
            Verdict::Inconclusive,
            format!("interval spans 0 and leaves ±{margin}%"),
        );
    };
    let Some(aa) = aa else {
        return (raw, "no A/A blocks: quiet-host rule".into());
    };
    match raw {
        Verdict::Equivalent if aa.inside(margin / 2.0) => (raw, "A/A inside ±m/2".into()),
        Verdict::Equivalent => (
            Verdict::Inconclusive,
            format!(
                "A/B inside ±{margin}% but A/A not inside ±{}%",
                margin / 2.0
            ),
        ),
        _ if aa.lo_pct <= 0.0 && aa.hi_pct >= 0.0 && !aa.overlaps(ab) => {
            (raw, "A/A includes 0 and does not overlap A/B".into())
        }
        _ => (
            Verdict::Inconclusive,
            "A/A excludes 0 or overlaps the A/B interval: session bias could explain it".into(),
        ),
    }
}

/// Planning (rule 5): the half-width a session of `blocks` blocks should give
/// at a block SD of `sd_pct`, in percent.
pub fn planned_half_width(sd_pct: f64, blocks: usize) -> f64 {
    t975(blocks.saturating_sub(1)) * sd_pct / (blocks as f64).sqrt()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn interval(lo: f64, hi: f64) -> Interval {
        Interval {
            blocks: 8,
            mean_pct: (lo + hi) / 2.0,
            median_pct: (lo + hi) / 2.0,
            lo_pct: lo,
            hi_pct: hi,
            sd_pct: 1.0,
        }
    }

    #[test]
    fn block_datum_is_the_mean_log_ratio() {
        let d = block_datum(100.0, 110.0, 200.0, 220.0);
        assert!((d - 1.1f64.ln()).abs() < 1e-12);
        assert_eq!(block_datum(5.0, 5.0, 7.0, 7.0), 0.0);
    }

    #[test]
    fn interval_matches_a_hand_computed_t_interval() {
        // Data 0.01, 0.02, 0.03: mean 0.02, sd 0.01, t(2) = 4.303.
        let i = Interval::of(&[0.01, 0.03, 0.02]).unwrap();
        let half = 4.303 * 0.01 / 3f64.sqrt();
        assert!((i.lo_pct - pct(0.02 - half)).abs() < 1e-9);
        assert!((i.hi_pct - pct(0.02 + half)).abs() < 1e-9);
        assert!((i.median_pct - pct(0.02)).abs() < 1e-9);
        assert!((i.sd_pct - 1.0).abs() < 1e-9);
        assert!(Interval::of(&[0.1]).is_none());
    }

    #[test]
    fn equivalence_is_tested_before_direction() {
        let (v, _) = verdict(Some(&interval(-1.6, -1.2)), None, 2.0);
        assert_eq!(v, Verdict::Equivalent);
        assert_eq!(
            verdict(Some(&interval(-9.0, -3.0)), None, 2.0).0,
            Verdict::Benefit
        );
        assert_eq!(
            verdict(Some(&interval(3.0, 9.0)), None, 2.0).0,
            Verdict::Harm
        );
        assert_eq!(
            verdict(Some(&interval(-3.0, 1.0)), None, 2.0).0,
            Verdict::Inconclusive
        );
        assert_eq!(verdict(None, None, 2.0).0, Verdict::Inconclusive);
    }

    #[test]
    fn aa_must_be_tight_for_equivalence() {
        let ab = interval(-1.0, 1.0);
        assert_eq!(
            verdict(Some(&ab), Some(&interval(-0.5, 0.8)), 2.0).0,
            Verdict::Equivalent
        );
        assert_eq!(
            verdict(Some(&ab), Some(&interval(-1.5, 0.5)), 2.0).0,
            Verdict::Inconclusive
        );
    }

    #[test]
    fn aa_must_include_zero_and_not_overlap_for_direction() {
        let ab = interval(-12.0, -8.0);
        assert_eq!(
            verdict(Some(&ab), Some(&interval(-3.0, 3.0)), 2.0).0,
            Verdict::Benefit
        );
        // A biased session: A/A excludes zero.
        assert_eq!(
            verdict(Some(&ab), Some(&interval(-4.0, -1.0)), 2.0).0,
            Verdict::Inconclusive
        );
        // A/A includes zero but reaches into the A/B interval.
        assert_eq!(
            verdict(Some(&ab), Some(&interval(-9.0, 1.0)), 2.0).0,
            Verdict::Inconclusive
        );
    }

    #[test]
    fn planned_half_width_follows_t_over_root_n() {
        let h = planned_half_width(2.0, 8);
        assert!((h - 2.365 * 2.0 / 8f64.sqrt()).abs() < 1e-9);
    }
}
