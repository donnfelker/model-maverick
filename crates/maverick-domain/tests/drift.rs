//! Drift delta math (bead y7zj.3.3). The expected values are calculated by hand in the
//! comments. Most inputs are binary fractions (multiples of 1/1024), so the arithmetic
//! is exact and the boundary cases sit exactly on their thresholds.

use chrono::{Days, NaiveDate};
use maverick_domain::drift::{
    DEFAULT_AMBIGUITY_FLOOR, DEFAULT_RATE_FLOOR, DEFAULT_RELATIVE_FLOOR, DEFAULT_TOP_K,
    DEFAULT_Z_THRESHOLD, Dimension, Direction, DriftConfig, DriftDelta, DriftPoint,
    LONG_BASELINE_DAYS, SHORT_BASELINE_DAYS, Sense, cell_delta,
};
use proptest::prelude::*;

fn day(month: u32, day: u32) -> NaiveDate {
    NaiveDate::from_ymd_opt(2026, month, day).expect("valid date")
}

fn point(as_of: NaiveDate, ewma: f64, variance: f64, measured: bool) -> DriftPoint {
    DriftPoint {
        as_of,
        ewma,
        variance,
        measured,
    }
}

/// A measured point with zero variance.
fn measured(as_of: NaiveDate, ewma: f64) -> DriftPoint {
    point(as_of, ewma, 0.0, true)
}

fn delta(dimension: Dimension, series: &[DriftPoint]) -> DriftDelta {
    delta_with(dimension, series, &DriftConfig::default())
}

fn delta_with(dimension: Dimension, series: &[DriftPoint], config: &DriftConfig) -> DriftDelta {
    cell_delta(dimension, series, config).expect("a measured previous night")
}

fn assert_close(actual: f64, expected: f64) {
    assert!(
        (actual - expected).abs() <= 1e-12,
        "{actual} is not {expected}"
    );
}

#[test]
fn defaults_are_the_plan_values() {
    assert_eq!(DEFAULT_Z_THRESHOLD, 2.0);
    assert_eq!(DEFAULT_TOP_K, 3);
    assert_eq!(DEFAULT_RATE_FLOOR, 0.02);
    assert_eq!(DEFAULT_AMBIGUITY_FLOOR, 0.02);
    assert_eq!(DEFAULT_RELATIVE_FLOOR, 0.10);
    assert_eq!(SHORT_BASELINE_DAYS, 7);
    assert_eq!(LONG_BASELINE_DAYS, 30);
    assert_eq!(
        DriftConfig::default(),
        DriftConfig {
            z_threshold: 2.0,
            top_k: 3,
            quality_floor: 0.02,
            pass_rate_floor: 0.02,
            ambiguity_floor: 0.02,
            latency_floor_fraction: 0.10,
            cost_floor_fraction: 0.10,
        }
    );
}

#[test]
fn dimensions_use_the_aggregate_names_and_senses() {
    let expected = [
        (Dimension::Quality, "quality", Sense::HigherIsBetter),
        (Dimension::PassRate, "pass_rate", Sense::HigherIsBetter),
        (Dimension::Ambiguity, "ambiguity", Sense::LowerIsBetter),
        (
            Dimension::LatencyP50Ms,
            "latency_p50_ms",
            Sense::LowerIsBetter,
        ),
        (
            Dimension::LatencyP95Ms,
            "latency_p95_ms",
            Sense::LowerIsBetter,
        ),
        (
            Dimension::CostPerRunUsd,
            "cost_per_run_usd",
            Sense::LowerIsBetter,
        ),
    ];
    assert_eq!(
        Dimension::ALL.to_vec(),
        expected.iter().map(|(d, _, _)| *d).collect::<Vec<_>>()
    );
    for (dimension, name, sense) in expected {
        assert_eq!(dimension.as_str(), name);
        assert_eq!(Dimension::parse(name), Some(dimension));
        assert_eq!(dimension.sense(), sense, "{name}");
    }
    // `availability` (D6) is an aggregate dimension without drift results.
    for other in ["availability", "Quality", "quality ", ""] {
        assert_eq!(Dimension::parse(other), None, "{other:?}");
    }
}

#[test]
fn direction_follows_the_sign_and_the_sense() {
    assert_eq!(Direction::Improved.as_str(), "improved");
    assert_eq!(Direction::Degraded.as_str(), "degraded");
    assert_eq!(Direction::Unchanged.as_str(), "none");

    assert_eq!(Direction::of(Dimension::Quality, 0.5), Direction::Improved);
    assert_eq!(Direction::of(Dimension::Quality, -0.5), Direction::Degraded);
    assert_eq!(
        Direction::of(Dimension::CostPerRunUsd, 0.5),
        Direction::Degraded
    );
    assert_eq!(
        Direction::of(Dimension::CostPerRunUsd, -0.5),
        Direction::Improved
    );
    for dimension in Dimension::ALL {
        assert_eq!(Direction::of(dimension, 0.0), Direction::Unchanged);
        assert_eq!(Direction::of(dimension, -0.0), Direction::Unchanged);
        assert_eq!(Direction::of(dimension, f64::NAN), Direction::Unchanged);
    }
}

#[test]
fn floors_are_absolute_for_rates_and_relative_for_latency_and_cost() {
    let config = DriftConfig {
        quality_floor: 0.01,
        pass_rate_floor: 0.02,
        ambiguity_floor: 0.03,
        latency_floor_fraction: 0.5,
        cost_floor_fraction: 0.25,
        ..DriftConfig::default()
    };
    // Absolute floors ignore the previous value; relative floors are fraction * 8.
    assert_eq!(config.floor(Dimension::Quality, 8.0), 0.01);
    assert_eq!(config.floor(Dimension::PassRate, 8.0), 0.02);
    assert_eq!(config.floor(Dimension::Ambiguity, 8.0), 0.03);
    assert_eq!(config.floor(Dimension::LatencyP50Ms, 8.0), 4.0);
    assert_eq!(config.floor(Dimension::LatencyP95Ms, 8.0), 4.0);
    assert_eq!(config.floor(Dimension::CostPerRunUsd, 8.0), 2.0);
    // The default relative floor is 10 percent of the previous night.
    assert_eq!(
        DriftConfig::default().floor(Dimension::LatencyP95Ms, 1000.0),
        100.0
    );
}

/// A long quality history with points on and just outside both window boundaries.
/// Night t is 2026-11-10, so the 7-day window starts 2026-11-03 and the 30-day window
/// starts 2026-10-11 (both inclusive).
#[test]
fn quality_drop_with_both_baselines() {
    let series = [
        measured(day(10, 1), 0.5),                    // before the 30-day window
        measured(day(10, 11), 0.75),                  // first day of the 30-day window
        measured(day(11, 2), 0.5),                    // the day before the 7-day window
        measured(day(11, 3), 0.5),                    // first day of the 7-day window
        point(day(11, 9), 0.875, 1.0 / 1024.0, true), // t-1: sd = 1/32
        measured(day(11, 10), 0.75),                  // t
    ];
    let got = delta(Dimension::Quality, &series);
    // delta_prev = 0.75 - 0.875 = -0.125.
    // scale = max(sqrt(1/1024), 0.02) = 0.03125, so z = -0.125 / 0.03125 = -4.
    // 7d: mean(0.5, 0.875) = 0.6875, so 0.75 - 0.6875 = 0.0625.
    // 30d: mean(0.75, 0.5, 0.5, 0.875) = 2.625 / 4 = 0.65625, so 0.75 - 0.65625 = 0.09375.
    // |z| = 4 >= 2 and 0.125 >= 0.02, night t is measured: significant. Lower quality
    // is worse: degraded.
    assert_eq!(
        got,
        DriftDelta {
            dimension: Dimension::Quality,
            as_of: day(11, 10),
            prev: 0.875,
            curr: 0.75,
            delta_prev: -0.125,
            delta_7d: Some(0.0625),
            delta_30d: Some(0.09375),
            z: -4.0,
            direction: Direction::Degraded,
            significant: true,
        }
    );
}

/// A young cell: its first two nights are not measured yet (n < min_nights).
#[test]
fn baselines_skip_unmeasured_nights() {
    let series = [
        point(day(11, 7), 0.25, 0.0, false),
        point(day(11, 8), 0.5, 0.0, false),
        point(day(11, 9), 0.5, 0.0625, true), // sd = 0.25
        measured(day(11, 10), 0.625),
    ];
    let got = delta(Dimension::PassRate, &series);
    // delta_prev = 0.125; z = 0.125 / max(0.25, 0.02) = 0.5: not significant.
    // Both baselines see only 2026-11-09: 0.625 - 0.5 = 0.125.
    assert_eq!(got.delta_prev, 0.125);
    assert_eq!(got.z, 0.5);
    assert_eq!(got.delta_7d, Some(0.125));
    assert_eq!(got.delta_30d, Some(0.125));
    assert_eq!(got.direction, Direction::Improved);
    assert!(!got.significant);
}

#[test]
fn a_zero_variance_prior_uses_the_floor() {
    let series = [measured(day(11, 9), 0.5), measured(day(11, 10), 0.5625)];
    let got = delta(Dimension::Quality, &series);
    // delta_prev = 0.0625; scale = max(0, 0.02) = 0.02; z = 0.0625 / 0.02 = 3.125.
    assert_eq!(got.delta_prev, 0.0625);
    assert_close(got.z, 3.125);
    assert_eq!(got.direction, Direction::Improved);
    assert!(got.significant);
}

#[test]
fn lower_is_better_dimensions() {
    // p95 latency 1000 -> 700 ms, sd 50: floor = 10% of 1000 = 100, scale = 100,
    // z = -300 / 100 = -3. Faster is better: improved, significant.
    let got = delta(
        Dimension::LatencyP95Ms,
        &[
            point(day(11, 9), 1000.0, 2500.0, true),
            measured(day(11, 10), 700.0),
        ],
    );
    assert_eq!((got.delta_prev, got.z), (-300.0, -3.0));
    assert_eq!(got.direction, Direction::Improved);
    assert!(got.significant);

    // p50 latency 1000 -> 1150 ms, sd 0: scale = floor = 100, z = 1.5. Degraded, but
    // below the z threshold.
    let got = delta(
        Dimension::LatencyP50Ms,
        &[measured(day(11, 9), 1000.0), measured(day(11, 10), 1150.0)],
    );
    assert_eq!((got.delta_prev, got.z), (150.0, 1.5));
    assert_eq!(got.direction, Direction::Degraded);
    assert!(!got.significant);

    // Cost 0.5 -> 0.625 USD, sd 0: floor = 10% of 0.5 = 0.05, z = 0.125 / 0.05 = 2.5.
    let got = delta(
        Dimension::CostPerRunUsd,
        &[measured(day(11, 9), 0.5), measured(day(11, 10), 0.625)],
    );
    assert_eq!(got.delta_prev, 0.125);
    assert_close(got.z, 2.5);
    assert_eq!(got.direction, Direction::Degraded);
    assert!(got.significant);

    // Ambiguity 0.25 -> 0.3125, sd 0: z = 0.0625 / 0.02 = 3.125. More ambiguity is worse.
    let got = delta(
        Dimension::Ambiguity,
        &[measured(day(11, 9), 0.25), measured(day(11, 10), 0.3125)],
    );
    assert_eq!(got.delta_prev, 0.0625);
    assert_close(got.z, 3.125);
    assert_eq!(got.direction, Direction::Degraded);
    assert!(got.significant);
}

#[test]
fn an_unmeasured_night_is_reported_but_never_significant() {
    let series = [
        measured(day(11, 9), 0.5),
        point(day(11, 10), 0.875, 0.0, false),
    ];
    let got = delta(Dimension::Quality, &series);
    // delta_prev = 0.375 and z = 0.375 / 0.02 = 18.75, far over both thresholds.
    assert_eq!(got.delta_prev, 0.375);
    assert_close(got.z, 18.75);
    assert_eq!(got.direction, Direction::Improved);
    assert!(!got.significant);
}

#[test]
fn no_delta_without_a_measured_previous_night() {
    let config = DriftConfig::default();
    assert_eq!(cell_delta(Dimension::Quality, &[], &config), None);
    assert_eq!(
        cell_delta(Dimension::Quality, &[measured(day(11, 10), 0.5)], &config),
        None
    );
    // 2026-11-08 is measured, but night t-1 (2026-11-09) is not.
    let series = [
        measured(day(11, 8), 0.5),
        point(day(11, 9), 0.5, 0.0, false),
        measured(day(11, 10), 0.875),
    ];
    assert_eq!(cell_delta(Dimension::Quality, &series, &config), None);
}

#[test]
fn the_z_threshold_is_inclusive() {
    // sd = 0.25. 0.25 -> 0.75 is z = 0.5 / 0.25 = 2: significant.
    let at = delta(
        Dimension::Quality,
        &[
            point(day(11, 9), 0.25, 0.0625, true),
            measured(day(11, 10), 0.75),
        ],
    );
    assert_eq!(at.z, 2.0);
    assert!(at.significant);
    // The same size of drop: z = -2, significant.
    let down = delta(
        Dimension::Quality,
        &[
            point(day(11, 9), 0.75, 0.0625, true),
            measured(day(11, 10), 0.25),
        ],
    );
    assert_eq!(down.z, -2.0);
    assert!(down.significant);
    // 1/128 less: z = 0.4921875 / 0.25 = 1.96875: not significant.
    let under = delta(
        Dimension::Quality,
        &[
            point(day(11, 9), 0.25, 0.0625, true),
            measured(day(11, 10), 0.7421875),
        ],
    );
    assert_eq!(under.z, 1.96875);
    assert!(!under.significant);
}

#[test]
fn the_floor_is_inclusive_and_binds_below_z_one() {
    // With the z threshold below 1, the floor rule binds on its own.
    let config = DriftConfig {
        z_threshold: 0.5,
        quality_floor: 0.125,
        ..DriftConfig::default()
    };
    // 0.5 -> 0.625: delta = floor = 0.125, z = 0.125 / 0.125 = 1: significant.
    let at = delta_with(
        Dimension::Quality,
        &[measured(day(11, 9), 0.5), measured(day(11, 10), 0.625)],
        &config,
    );
    assert_eq!((at.delta_prev, at.z), (0.125, 1.0));
    assert!(at.significant);
    // 0.5 -> 0.5625: z = 0.0625 / 0.125 = 0.5 meets the z threshold, but the delta is
    // under the floor: not significant.
    let under = delta_with(
        Dimension::Quality,
        &[measured(day(11, 9), 0.5), measured(day(11, 10), 0.5625)],
        &config,
    );
    assert_eq!((under.delta_prev, under.z), (0.0625, 0.5));
    assert!(!under.significant);
}

#[test]
fn relative_floors_scale_with_the_previous_night() {
    let config = DriftConfig {
        z_threshold: 1.0,
        latency_floor_fraction: 0.125,
        cost_floor_fraction: 0.25,
        ..DriftConfig::default()
    };
    // Latency 1024 ms: floor = 0.125 * 1024 = 128. +128 ms is z = 1: significant.
    let at = delta_with(
        Dimension::LatencyP50Ms,
        &[measured(day(11, 9), 1024.0), measured(day(11, 10), 1152.0)],
        &config,
    );
    assert_eq!(at.z, 1.0);
    assert!(at.significant);
    // +127 ms is z = 127 / 128 = 0.9921875: not significant.
    let under = delta_with(
        Dimension::LatencyP50Ms,
        &[measured(day(11, 9), 1024.0), measured(day(11, 10), 1151.0)],
        &config,
    );
    assert_eq!(under.z, 0.9921875);
    assert!(!under.significant);
    // Cost 2.0 USD: floor = 0.25 * 2 = 0.5. 2.0 -> 1.5 is z = -1: cheaper, significant.
    let cheaper = delta_with(
        Dimension::CostPerRunUsd,
        &[measured(day(11, 9), 2.0), measured(day(11, 10), 1.5)],
        &config,
    );
    assert_eq!(cheaper.z, -1.0);
    assert_eq!(cheaper.direction, Direction::Improved);
    assert!(cheaper.significant);
}

#[test]
fn a_zero_scale_gives_z_zero() {
    // A free column starts to cost: the relative floor of 0 is 0 and the variance is 0,
    // so there is no scale. z is 0 and the change is not significant.
    let got = delta(
        Dimension::CostPerRunUsd,
        &[measured(day(11, 9), 0.0), measured(day(11, 10), 0.01)],
    );
    assert_eq!(got.delta_prev, 0.01);
    assert_eq!(got.z, 0.0);
    assert_eq!(got.direction, Direction::Degraded);
    assert!(!got.significant);
}

#[test]
fn no_change_is_direction_none() {
    let got = delta(
        Dimension::Quality,
        &[measured(day(11, 9), 0.5), measured(day(11, 10), 0.5)],
    );
    assert_eq!((got.delta_prev, got.z), (0.0, 0.0));
    assert_eq!(got.direction, Direction::Unchanged);
    assert!(!got.significant);
}

#[test]
fn a_gap_empties_the_short_baseline() {
    // The cell missed three weeks. 2026-10-20 is before the 7-day window (2026-11-03)
    // and inside the 30-day window (2026-10-11).
    let got = delta(
        Dimension::Quality,
        &[measured(day(10, 20), 0.5), measured(day(11, 10), 0.625)],
    );
    // t-1 is still the previous point: delta_prev = 0.125, z = 0.125 / 0.02 = 6.25.
    assert_eq!(got.prev, 0.5);
    assert_eq!(got.delta_prev, 0.125);
    assert_close(got.z, 6.25);
    assert!(got.significant);
    assert_eq!(got.delta_7d, None);
    assert_eq!(got.delta_30d, Some(0.125));
}

fn any_dimension() -> impl Strategy<Value = Dimension> {
    prop::sample::select(Dimension::ALL.to_vec())
}

/// An ascending series of 1 to 8 points, 1 to 12 days apart, with binary-fraction values.
fn any_series() -> impl Strategy<Value = Vec<DriftPoint>> {
    prop::collection::vec((1u64..=12, 0u32..=2048, 0u32..=64, any::<bool>()), 1..=8).prop_map(
        |steps| {
            let mut as_of = day(9, 1);
            steps
                .into_iter()
                .map(|(gap, ewma, sd, measured)| {
                    as_of = as_of + Days::new(gap);
                    let sd = f64::from(sd) / 64.0;
                    point(as_of, f64::from(ewma) / 1024.0, sd * sd, measured)
                })
                .collect()
        },
    )
}

/// A config with binary-fraction thresholds, zero included.
fn any_config() -> impl Strategy<Value = DriftConfig> {
    (0u32..=16, 0u32..=64).prop_map(|(z, floor)| {
        let floor = f64::from(floor) / 256.0;
        DriftConfig {
            z_threshold: f64::from(z) / 4.0,
            quality_floor: floor,
            pass_rate_floor: floor,
            ambiguity_floor: floor,
            latency_floor_fraction: floor,
            cost_floor_fraction: floor,
            ..DriftConfig::default()
        }
    })
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(512))]

    /// The same change up and down from the same previous night: the direction flips,
    /// z flips sign, and significance does not change.
    #[test]
    fn flipping_the_change_flips_the_direction(
        dimension in any_dimension(),
        prev in 512u32..=1536,
        change in 1u32..=512,
        sd in 0u32..=64,
        curr_measured in any::<bool>(),
        config in any_config(),
    ) {
        let prev = f64::from(prev) / 1024.0;
        let change = f64::from(change) / 1024.0;
        let sd = f64::from(sd) / 64.0;
        let t1 = point(day(11, 9), prev, sd * sd, true);
        let up = delta_with(
            dimension,
            &[t1, point(day(11, 10), prev + change, 0.0, curr_measured)],
            &config,
        );
        let down = delta_with(
            dimension,
            &[t1, point(day(11, 10), prev - change, 0.0, curr_measured)],
            &config,
        );
        prop_assert_eq!(up.delta_prev, change);
        prop_assert_eq!(down.delta_prev, -change);
        prop_assert_eq!(up.z, -down.z);
        prop_assert_eq!(up.significant, down.significant);
        let (better, worse) = (Direction::Improved, Direction::Degraded);
        let expected = match dimension.sense() {
            Sense::HigherIsBetter => (better, worse),
            Sense::LowerIsBetter => (worse, better),
        };
        prop_assert_eq!((up.direction, down.direction), expected);
    }

    /// A delta is significant exactly when night t is measured and both thresholds hold.
    #[test]
    fn significant_exactly_when_both_thresholds_hold(
        dimension in any_dimension(),
        series in any_series(),
        config in any_config(),
    ) {
        let got = cell_delta(dimension, &series, &config);
        let n = series.len();
        if n < 2 || !series[n - 2].measured {
            prop_assert_eq!(got, None);
            return Ok(());
        }
        let got = got.expect("a measured previous night");
        let (prev, curr) = (series[n - 2], series[n - 1]);
        let floor = config.floor(dimension, prev.ewma);
        let holds = curr.measured
            && got.z.abs() >= config.z_threshold
            && got.delta_prev.abs() >= floor;
        prop_assert_eq!(got.significant, holds);
        prop_assert_eq!(got.delta_prev, curr.ewma - prev.ewma);
        prop_assert!(got.z.is_finite());
        prop_assert!(got.z * got.delta_prev >= 0.0, "z has the sign of the delta");
        if floor > 0.0 {
            prop_assert!(got.z.abs() <= got.delta_prev.abs() / floor);
        }
        // The 30-day window holds the 7-day window.
        prop_assert!(got.delta_7d.is_none() || got.delta_30d.is_some());
    }

    /// An unmeasured night t is never significant, even with every threshold at zero;
    /// with every threshold at zero, a measured night t always is.
    #[test]
    fn unmeasured_is_never_significant(
        dimension in any_dimension(),
        series in any_series(),
    ) {
        prop_assume!(series.len() >= 2);
        let zero = DriftConfig {
            z_threshold: 0.0,
            quality_floor: 0.0,
            pass_rate_floor: 0.0,
            ambiguity_floor: 0.0,
            latency_floor_fraction: 0.0,
            cost_floor_fraction: 0.0,
            ..DriftConfig::default()
        };
        let mut series = series;
        let n = series.len();
        series[n - 2].measured = true;
        let curr_measured = series[n - 1].measured;
        let got = delta_with(dimension, &series, &zero);
        prop_assert_eq!(got.significant, curr_measured);
        series[n - 1].measured = false;
        prop_assert!(!delta_with(dimension, &series, &DriftConfig::default()).significant);
        prop_assert!(!delta_with(dimension, &series, &zero).significant);
        series[n - 2].measured = false;
        prop_assert_eq!(cell_delta(dimension, &series, &zero), None);
    }
}
