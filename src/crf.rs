/// A sampling window within a video used for CRF compression estimation.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Segment {
    pub start: f64,
    pub duration: f64,
}

/// Computes evenly distributed sampling segments for a video of `duration` seconds.
///
/// Videos shorter than 30 seconds or with non-finite duration return no segments.
/// Nominal segment counts follow the duration tiers (1..=5) and are capped by `max_samples`.
pub(crate) fn segments(duration: f64, max_samples: usize) -> Vec<Segment> {
    if !duration.is_finite() || duration < 30.0 || max_samples == 0 {
        return Vec::new();
    }

    let (nominal_count, segment_duration) = if duration < 60.0 {
        (1, 10.0_f64.min(duration * 0.3))
    } else if duration < 180.0 {
        (2, 15.0_f64.min(duration * 0.2))
    } else if duration < 600.0 {
        (3, 20.0_f64.min(duration * 0.15))
    } else if duration < 1800.0 {
        (4, 25.0_f64.min(duration * 0.1))
    } else {
        (5, 30.0_f64.min(duration * 0.05))
    };

    let count = nominal_count.min(max_samples);
    let max_start = (duration - segment_duration).max(0.0);
    let mut result = Vec::with_capacity(count);

    for i in 0..count {
        let fraction = (i + 1) as f64 / (count + 1) as f64;
        let start = (fraction * (duration - segment_duration)).clamp(0.0, max_start);
        result.push(Segment {
            start,
            duration: segment_duration,
        });
    }

    result
}

/// Estimates overall size-weighted compression benefit percentage and whether encoding should be
/// skipped.
///
/// Each sample is `(original_bytes, compressed_bytes)`. Samples with zero original bytes are
/// omitted. Returns `None` if no valid samples remain.
///
/// `min_benefit` is expressed in percentage points (for example, `-10.0` allows up to 10% growth).
#[derive(Debug, PartialEq)]
pub(crate) struct Estimate {
    pub benefit: f64,
    pub skipped: bool,
    pub high_variance: bool,
    pub promising: Option<(usize, f64)>,
}

pub(crate) fn estimate(samples: &[(u64, u64)], min_benefit: f64) -> Option<Estimate> {
    let mut total_original: u128 = 0;
    let mut total_compressed: u128 = 0;
    let mut ratios = Vec::with_capacity(samples.len());
    let mut high_benefit_count = 0;
    let mut good_benefit_count = 0usize;

    for &(original, compressed) in samples {
        if original == 0 {
            continue;
        }

        total_original += original as u128;
        total_compressed += compressed as u128;

        ratios.push(compressed as f64 / original as f64);

        let sample_benefit = benefit_percent(original as u128, compressed as u128);
        if sample_benefit >= min_benefit + 30.0 {
            high_benefit_count += 1;
        }
        if sample_benefit >= min_benefit + 10.0 {
            good_benefit_count += 1;
        }
    }

    if ratios.is_empty() {
        return None;
    }

    let benefit = benefit_percent(total_original, total_compressed);

    let count = ratios.len() as f64;
    let mean_ratio = ratios.iter().sum::<f64>() / count;
    let variance = ratios
        .iter()
        .map(|&ratio| {
            let diff = ratio - mean_ratio;
            diff * diff
        })
        .sum::<f64>()
        / count;
    let high_variance = variance.sqrt() > 0.15;

    let threshold = if high_variance && min_benefit > -10.0 {
        min_benefit - 15.0
    } else {
        min_benefit
    };

    let promising = if high_benefit_count > 0 {
        Some((high_benefit_count, min_benefit + 30.0))
    } else if good_benefit_count >= 2 {
        Some((good_benefit_count, min_benefit + 10.0))
    } else {
        None
    };
    Some(Estimate {
        benefit,
        skipped: benefit < threshold && promising.is_none(),
        high_variance,
        promising,
    })
}

fn benefit_percent(original: u128, compressed: u128) -> f64 {
    let diff = original as i128 - compressed as i128;
    (diff as f64 * 100.0) / original as f64
}

#[cfg(test)]
mod tests {
    use super::{Segment, estimate, segments};

    fn assert_close(actual: f64, expected: f64) {
        let diff = (actual - expected).abs();
        assert!(
            diff <= 1e-9,
            "expected {expected}, got {actual} (diff {diff})"
        );
    }

    fn assert_segments_close(actual: &[Segment], expected: &[(f64, f64)]) {
        assert_eq!(actual.len(), expected.len(), "segment count mismatch");
        for (seg, &(exp_start, exp_dur)) in actual.iter().zip(expected.iter()) {
            assert_close(seg.start, exp_start);
            assert_close(seg.duration, exp_dur);
        }
    }

    #[test]
    fn segments_short_nonfinite_and_zero_cap() {
        assert!(segments(0.0, 5).is_empty());
        assert!(segments(-15.0, 5).is_empty());
        assert!(segments(29.999, 5).is_empty());
        assert!(segments(f64::NAN, 5).is_empty());
        assert!(segments(f64::INFINITY, 5).is_empty());
        assert!(segments(f64::NEG_INFINITY, 5).is_empty());
        assert!(segments(120.0, 0).is_empty());
    }

    #[test]
    fn segments_tier_boundaries_and_durations() {
        // 30..60: 1 clip, min(10, duration * 0.3)
        assert_segments_close(&segments(30.0, 5), &[(10.5, 9.0)]);
        assert_segments_close(&segments(50.0, 5), &[(20.0, 10.0)]);

        // 60..180: 2 clips, min(15, duration * 0.2)
        assert_segments_close(&segments(60.0, 5), &[(16.0, 12.0), (32.0, 12.0)]);
        assert_segments_close(
            &segments(65.0, 5),
            &[(52.0 / 3.0, 13.0), (104.0 / 3.0, 13.0)],
        );
        assert_segments_close(
            &segments(100.0, 5),
            &[(85.0 / 3.0, 15.0), (170.0 / 3.0, 15.0)],
        );

        // 180..600: 3 clips, min(20, duration * 0.15)
        assert_segments_close(
            &segments(180.0, 5),
            &[(40.0, 20.0), (80.0, 20.0), (120.0, 20.0)],
        );

        // 600..1800: 4 clips, min(25, duration * 0.1)
        assert_segments_close(
            &segments(600.0, 5),
            &[(115.0, 25.0), (230.0, 25.0), (345.0, 25.0), (460.0, 25.0)],
        );

        // >=1800: 5 clips, min(30, duration * 0.05)
        assert_segments_close(
            &segments(1800.0, 5),
            &[
                (295.0, 30.0),
                (590.0, 30.0),
                (885.0, 30.0),
                (1180.0, 30.0),
                (1475.0, 30.0),
            ],
        );
    }

    #[test]
    fn segments_max_samples_caps_all_tiers_without_exceeding_nominal() {
        assert_segments_close(&segments(65.0, 1), &[(26.0, 13.0)]);
        assert_segments_close(
            &segments(300.0, 2),
            &[(280.0 / 3.0, 20.0), (560.0 / 3.0, 20.0)],
        );
        assert_segments_close(
            &segments(1200.0, 2),
            &[(1175.0 / 3.0, 25.0), (2350.0 / 3.0, 25.0)],
        );
        assert_segments_close(
            &segments(3600.0, 3),
            &[(892.5, 30.0), (1785.0, 30.0), (2677.5, 30.0)],
        );
        // max_samples larger than nominal count does not increase segment count
        assert_eq!(segments(3600.0, 10).len(), 5);
        assert_eq!(segments(45.0, 10).len(), 1);
    }

    #[test]
    fn estimate_empty_and_zero_original_omission() {
        assert_eq!(estimate(&[], -10.0), None);
        assert_eq!(estimate(&[(0, 0), (0, 500)], -10.0), None);

        let (benefit, skip) = estimate(&[(0, 999_999), (1000, 750), (0, 1)], 10.0)
            .map(|result| (result.benefit, result.skipped))
            .unwrap();
        assert_close(benefit, 25.0);
        assert!(!skip);
    }

    #[test]
    fn estimate_is_size_weighted_and_uses_strict_threshold() {
        // Large sample grew 20% (1000 -> 1200), small sample shrank 20% (100 -> 80).
        // Unweighted mean benefit would be 0%, but size-weighted is (1100 - 1280) / 1100 = -16.3636%.
        let (benefit, skip) = estimate(&[(1000, 1200), (100, 80)], 0.0)
            .map(|result| (result.benefit, result.skipped))
            .unwrap();
        assert_close(benefit, -180.0 * 100.0 / 1100.0);
        assert!(skip);

        // Exact equality with threshold does not skip.
        let (benefit_eq, skip_eq) = estimate(&[(1000, 900)], 10.0)
            .map(|result| (result.benefit, result.skipped))
            .unwrap();
        assert_close(benefit_eq, 10.0);
        assert!(!skip_eq);

        // Just below threshold skips.
        let (benefit_lt, skip_lt) = estimate(&[(1000, 901)], 10.0)
            .map(|result| (result.benefit, result.skipped))
            .unwrap();
        assert_close(benefit_lt, 9.9);
        assert!(skip_lt);
    }

    #[test]
    fn estimate_high_variance_lowers_threshold_only_when_min_benefit_above_neg_10() {
        // Ratios [0.85, 1.25] => population std dev = 0.20 > 0.15 (high variance).
        // Size-weighted benefit = (2000 - 2100) / 2000 = -5.0%.
        // Individual benefits: +15% and -25%.
        // With min_benefit = 10.0 (> -10.0): threshold lowers to -5.0, no override triggers
        // (+15% < 40% and only 1 sample >= 20%), benefit == -5.0 so not skipped.
        let (benefit, skip) = estimate(&[(1000, 850), (1000, 1250)], 10.0)
            .map(|result| (result.benefit, result.skipped))
            .unwrap();
        assert_close(benefit, -5.0);
        assert!(!skip);

        // Slightly worse benefit (-5.1%) with same high variance and min_benefit = 10.0 skips.
        let (benefit_worse, skip_worse) = estimate(&[(1000, 850), (1000, 1252)], 10.0)
            .map(|result| (result.benefit, result.skipped))
            .unwrap();
        assert_close(benefit_worse, -5.1);
        assert!(skip_worse);

        // Low variance: ratios [0.95, 1.15] => std dev = 0.10 <= 0.15, benefit = -5.0%.
        // With min_benefit = 10.0, threshold stays 10.0, so it skips.
        let (benefit_low_var, skip_low_var) = estimate(&[(1000, 950), (1000, 1150)], 10.0)
            .map(|result| (result.benefit, result.skipped))
            .unwrap();
        assert_close(benefit_low_var, -5.0);
        assert!(skip_low_var);

        // High variance with min_benefit == -10.0 must NOT lower threshold.
        // Ratios [0.91, 1.31] => std dev = 0.20 > 0.15, benefit = -11.0% < -10.0%.
        // Individual benefits: +9% (< +20% and only 1 sample >= 0%) and -31%.
        let (benefit_neg10, skip_neg10) = estimate(&[(1000, 910), (1000, 1310)], -10.0)
            .map(|result| (result.benefit, result.skipped))
            .unwrap();
        assert_close(benefit_neg10, -11.0);
        assert!(skip_neg10);
    }

    #[test]
    fn estimate_override_on_one_very_high_or_two_good_samples() {
        // Default min_benefit = -10.0: single sample at >= +20% overrides skip.
        // Total: 1100 -> 1380 (-25.45% < -10%), sample 2 is 100 -> 80 (+20%).
        let (_, skip_one_high) = estimate(&[(1000, 1300), (100, 80)], -10.0)
            .map(|result| (result.benefit, result.skipped))
            .unwrap();
        assert!(!skip_one_high);

        // Just below +20% (+19%) does not trigger single-sample override.
        let (_, skip_one_below) = estimate(&[(1000, 1300), (100, 81)], -10.0)
            .map(|result| (result.benefit, result.skipped))
            .unwrap();
        assert!(skip_one_below);

        // Two samples at >= min_benefit + 10% (here >= 10% for min_benefit = 0.0) override skip.
        // Ratios [1.2, 0.9, 0.9] => std dev ~ 0.1414 <= 0.15, benefit = (1200 - 1380)/1200 = -15%.
        let (benefit_two, skip_two) = estimate(&[(1000, 1200), (100, 90), (100, 90)], 0.0)
            .map(|result| (result.benefit, result.skipped))
            .unwrap();
        assert_close(benefit_two, -15.0);
        assert!(!skip_two);

        // Only one sample at >= min_benefit + 10% does not override skip.
        let (_, skip_only_one) = estimate(&[(1000, 1200), (100, 90), (100, 91)], 0.0)
            .map(|result| (result.benefit, result.skipped))
            .unwrap();
        assert!(skip_only_one);
    }

    #[test]
    fn estimate_handles_zero_compressed_and_large_counts() {
        let (benefit, skip) = estimate(&[(100, 0)], 50.0)
            .map(|result| (result.benefit, result.skipped))
            .unwrap();
        assert_close(benefit, 100.0);
        assert!(!skip);

        // Large u64 byte counts do not overflow.
        let big = u64::MAX / 2;
        let (big_benefit, big_skip) = estimate(&[(big, big / 2), (big, big / 2)], 10.0)
            .map(|result| (result.benefit, result.skipped))
            .unwrap();
        assert!((big_benefit - 50.0).abs() < 1e-6);
        assert!(!big_skip);
    }
}
