//! Summaries across repeated runs, confidence intervals, paired comparisons,
//! percentiles and Jain's fairness index.
//!
//! A claim such as "strategy A has lower admission error than strategy B" is only
//! made when it holds across seeds, not just on the means: [`Summary`] keeps every
//! per-seed value and a 95% confidence interval for the mean (Student's t), and
//! [`paired`] compares two strategies run on the *same* seeds (same arrivals), which
//! removes the traffic's own variance from the comparison.

use serde::{Deserialize, Serialize};

/// Mean and spread of one metric over several runs (seeds or repetitions).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Summary {
    /// Number of runs.
    pub n: usize,
    /// Arithmetic mean.
    pub mean: f64,
    /// Smallest value.
    pub min: f64,
    /// Largest value.
    pub max: f64,
    /// Sample standard deviation (0 for a single run).
    pub stddev: f64,
    /// Half-width of the 95% confidence interval for the mean (Student's t with
    /// `n - 1` degrees of freedom); 0 for fewer than two runs. Absent in result files
    /// written before it existed.
    #[serde(default)]
    pub ci95: f64,
    /// The value of every run, in seed order, so runs on the same seeds can be
    /// compared pair by pair ([`paired`]). Absent in older result files.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub values: Vec<f64>,
}

impl Summary {
    /// Summarises `values`. An empty slice gives all zeros.
    pub fn of(values: &[f64]) -> Self {
        let n = values.len();
        if n == 0 {
            return Self {
                n,
                mean: 0.0,
                min: 0.0,
                max: 0.0,
                stddev: 0.0,
                ci95: 0.0,
                values: Vec::new(),
            };
        }
        let mean = values.iter().sum::<f64>() / n as f64;
        let var = if n > 1 {
            values.iter().map(|v| (v - mean).powi(2)).sum::<f64>() / (n - 1) as f64
        } else {
            0.0
        };
        Self {
            n,
            mean,
            min: values.iter().copied().fold(f64::INFINITY, f64::min),
            max: values.iter().copied().fold(f64::NEG_INFINITY, f64::max),
            stddev: var.sqrt(),
            ci95: if n > 1 {
                t95(n - 1) * var.sqrt() / (n as f64).sqrt()
            } else {
                0.0
            },
            values: values.to_vec(),
        }
    }

    /// Lower and upper end of the 95% confidence interval for the mean.
    pub fn interval(&self) -> (f64, f64) {
        (self.mean - self.ci95, self.mean + self.ci95)
    }
}

/// Two-sided 97.5% quantile of Student's t with `df` degrees of freedom.
pub fn t95(df: usize) -> f64 {
    const TABLE: [f64; 30] = [
        12.706, 4.303, 3.182, 2.776, 2.571, 2.447, 2.365, 2.306, 2.262, 2.228, 2.201, 2.179, 2.160,
        2.145, 2.131, 2.120, 2.110, 2.101, 2.093, 2.086, 2.080, 2.074, 2.069, 2.064, 2.060, 2.056,
        2.052, 2.048, 2.045, 2.042,
    ];
    match df {
        0 => f64::INFINITY,
        1..=30 => TABLE[df - 1],
        31..=60 => 2.000,
        61..=120 => 1.980,
        _ => 1.960,
    }
}

/// The comparison of two metrics measured on the same seeds, `a - b` pair by pair.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Paired {
    /// Number of pairs.
    pub n: usize,
    /// Mean of `a - b`.
    pub mean_diff: f64,
    /// Half-width of the 95% confidence interval of the mean difference.
    pub ci95: f64,
    /// Two-sided p-value of a sign-flip permutation test (exact for up to 16 pairs,
    /// otherwise 20,000 seeded random flips): the chance of a mean difference at least
    /// this large if `a` and `b` were exchangeable. Makes no normality assumption.
    pub p_value: f64,
}

impl Paired {
    /// `a` is lower than `b` with 95% confidence (p < 0.05 and the whole interval
    /// below zero).
    pub fn a_lower(&self) -> bool {
        self.p_value < 0.05 && self.mean_diff + self.ci95 < 0.0
    }

    /// `a` is higher than `b` with 95% confidence.
    pub fn a_higher(&self) -> bool {
        self.p_value < 0.05 && self.mean_diff - self.ci95 > 0.0
    }
}

/// Compares per-seed values of `a` and `b` (same length, same seed order). `None`
/// when the lengths differ or there are fewer than two pairs.
///
/// With n pairs the smallest possible exact p-value is 2/2ⁿ, so at least 6 seeds are
/// needed before any difference can be called significant at 5%.
pub fn paired(a: &[f64], b: &[f64]) -> Option<Paired> {
    if a.len() != b.len() || a.len() < 2 {
        return None;
    }
    let d: Vec<f64> = a.iter().zip(b).map(|(x, y)| x - y).collect();
    let s = Summary::of(&d);
    let observed = s.mean.abs();
    // Ties within floating-point noise count as "at least as extreme".
    let eps = 1e-12 * (1.0 + observed);
    let n = d.len();
    let (extreme, total) = if n <= 16 {
        let total = 1u64 << n;
        let extreme = (0..total)
            .filter(|mask| {
                let sum: f64 = d
                    .iter()
                    .enumerate()
                    .map(|(i, v)| if mask >> i & 1 == 1 { -v } else { *v })
                    .sum();
                (sum / n as f64).abs() >= observed - eps
            })
            .count() as u64;
        (extreme, total)
    } else {
        // SplitMix64, seeded, so the p-value is reproducible.
        let mut state = 0x9E37_79B9_7F4A_7C15u64;
        let mut next = || {
            state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
            let mut z = state;
            z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
            z ^ (z >> 31)
        };
        let total = 20_000u64;
        let mut extreme = 1; // the observed assignment itself
        for _ in 1..total {
            let mut sum = 0.0;
            let mut bits = 0u64;
            for (i, v) in d.iter().enumerate() {
                if i % 64 == 0 {
                    bits = next();
                }
                sum += if bits >> (i % 64) & 1 == 1 { -v } else { *v };
            }
            if (sum / n as f64).abs() >= observed - eps {
                extreme += 1;
            }
        }
        (extreme, total)
    };
    Some(Paired {
        n,
        mean_diff: s.mean,
        ci95: s.ci95,
        p_value: extreme as f64 / total as f64,
    })
}

/// Nearest-rank percentile of sorted `values` (`p` in 0..=100). 0 if empty.
pub fn percentile(sorted: &[u64], p: f64) -> u64 {
    if sorted.is_empty() {
        return 0;
    }
    let rank = ((p / 100.0) * sorted.len() as f64).ceil() as usize;
    sorted[rank.clamp(1, sorted.len()) - 1]
}

/// Jain's fairness index: `(Σx)² / (n · Σx²)`. 1 means perfectly equal; `1/n` means
/// one party got everything. 1 for an empty or all-zero input.
pub fn jain(values: &[f64]) -> f64 {
    let sum: f64 = values.iter().sum();
    let squares: f64 = values.iter().map(|v| v * v).sum();
    if values.is_empty() || squares == 0.0 {
        1.0
    } else {
        sum * sum / (values.len() as f64 * squares)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn summary_of_known_values() {
        let s = Summary::of(&[2.0, 4.0, 4.0, 4.0, 5.0, 5.0, 7.0, 9.0]);
        assert_eq!(s.mean, 5.0);
        assert_eq!(s.min, 2.0);
        assert_eq!(s.max, 9.0);
        assert!((s.stddev - 2.138).abs() < 1e-3);
        assert_eq!(Summary::of(&[3.0]).stddev, 0.0);
        assert_eq!(Summary::of(&[]).n, 0);
        // t(7) = 2.365; 2.138 * 2.365 / sqrt(8) = 1.788
        assert!((s.ci95 - 1.788).abs() < 1e-3);
        assert_eq!(s.values.len(), 8);
        assert_eq!(Summary::of(&[3.0]).ci95, 0.0);
    }

    #[test]
    fn older_result_files_still_parse() {
        let s: Summary =
            serde_json::from_str(r#"{"n":2,"mean":1.0,"min":0.5,"max":1.5,"stddev":0.7}"#).unwrap();
        assert_eq!(s.ci95, 0.0);
        assert!(s.values.is_empty());
    }

    #[test]
    fn paired_detects_a_consistent_difference() {
        let b = [10.0, 12.0, 9.0, 15.0, 11.0, 13.0, 10.5, 14.0];
        let a: Vec<f64> = b.iter().map(|v| v - 1.0 + 0.01 * v).collect();
        let p = paired(&a, &b).unwrap();
        assert!(p.mean_diff < 0.0);
        // All 8 differences negative: exact p = 2/256.
        assert!((p.p_value - 2.0 / 256.0).abs() < 1e-12);
        assert!(p.a_lower());
        assert!(!p.a_higher());
    }

    #[test]
    fn paired_does_not_call_noise_significant() {
        let a = [1.0, 2.0, 3.0, 4.0, 5.0, 6.0];
        let b = [2.0, 1.0, 4.0, 3.0, 6.0, 5.0];
        let p = paired(&a, &b).unwrap();
        assert_eq!(p.mean_diff, 0.0);
        assert_eq!(p.p_value, 1.0);
        assert!(!p.a_lower() && !p.a_higher());
        assert!(paired(&[1.0], &[2.0]).is_none());
        assert!(paired(&[1.0, 2.0], &[2.0]).is_none());
    }

    #[test]
    fn paired_monte_carlo_for_many_seeds() {
        let b: Vec<f64> = (0..30).map(|i| i as f64).collect();
        let a: Vec<f64> = b.iter().map(|v| v + 0.5).collect();
        let p = paired(&a, &b).unwrap();
        assert!(p.a_higher());
        assert!(p.p_value <= 1.0 / 20_000.0 + 1e-12);
    }

    #[test]
    fn percentiles_use_nearest_rank() {
        let v: Vec<u64> = (1..=100).collect();
        assert_eq!(percentile(&v, 50.0), 50);
        assert_eq!(percentile(&v, 99.0), 99);
        assert_eq!(percentile(&v, 99.9), 100);
        assert_eq!(percentile(&v, 0.0), 1);
        assert_eq!(percentile(&[], 50.0), 0);
    }

    #[test]
    fn jain_bounds() {
        assert_eq!(jain(&[5.0, 5.0, 5.0]), 1.0);
        assert!((jain(&[1.0, 0.0, 0.0, 0.0]) - 0.25).abs() < 1e-12);
        assert_eq!(jain(&[]), 1.0);
    }
}
