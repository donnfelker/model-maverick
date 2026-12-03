//! Drift results: how one cell's aggregates changed on a rebuild night (gap plan
//! 2026-12-02 §3.2, bead y7zj.3.3).
//!
//! A cell is (model column, capability, difficulty tier). For one cell and one dimension
//! the input is the stored aggregate series, ascending by `as_of`, whose last point is
//! night `t`. [`cell_delta`] compares night `t` with the night before it and with two
//! trailing calendar windows:
//!
//! - `delta_prev = ewma_t - ewma_(t-1)`, where `t-1` is the previous point of the series
//!   (the previous rebuild of this cell, however many days back).
//! - `delta_7d = ewma_t - mean(ewma)` over the measured points in `[t - 7 days, t)`, and
//!   `delta_30d` likewise over 30 days. Each is `None` when its window has no measured
//!   point.
//! - `z = delta_prev / max(sqrt(variance_(t-1)), floor)`, where `floor` is the dimension
//!   floor of [`DriftConfig::floor`]. When that denominator is not above zero (a relative
//!   floor on a zero value with zero variance), `z` is 0.
//! - The delta is significant when night `t` is measured, `|z| >= z_threshold`, and
//!   `|delta_prev| >= floor`. Because the floor is also in the `z` denominator, with
//!   `z_threshold >= 1` the `z` rule already implies the floor rule, and the smallest
//!   significant change is `z_threshold * floor`.
//! - The direction follows the sign of `delta_prev` and the dimension's sense, whether or
//!   not the delta is significant. A zero delta has the direction `none`.
//!
//! Values are on the stored scale: quality, pass rate, and ambiguity in [0, 1] (2.0
//! display points is 0.02), latency in milliseconds, and cost in USD per run.
//!
//! Unmeasured values never count (the G10 rule for predictions, applied to drift): there
//! is no delta when night `t-1` is not measured, the baselines skip unmeasured points, and
//! an unmeasured night `t` is never significant.
//!
//! The defaults are the plan's values. Owner question D1 (bead y7zj.3.1) may change the
//! defaults, but not the shape.

use chrono::{Days, NaiveDate};

use crate::scoring::dimension;

/// `MAVERICK_DRIFT_Z` default: the `|z|` a significant delta reaches.
pub const DEFAULT_Z_THRESHOLD: f64 = 2.0;
/// `MAVERICK_DRIFT_TOP_K` default: the rank-change window (bead y7zj.3.4).
pub const DEFAULT_TOP_K: usize = 3;
/// The default floor of quality and pass rate: 2.0 display points.
pub const DEFAULT_RATE_FLOOR: f64 = 0.02;
/// The default floor of ambiguity, on its [0, 1] scale.
pub const DEFAULT_AMBIGUITY_FLOOR: f64 = 0.02;
/// The default floor of latency and cost: this fraction of the previous night's value.
pub const DEFAULT_RELATIVE_FLOOR: f64 = 0.10;
/// The short trailing baseline, in calendar days (`delta_7d`).
pub const SHORT_BASELINE_DAYS: u64 = 7;
/// The long trailing baseline, in calendar days (`delta_30d`).
pub const LONG_BASELINE_DAYS: u64 = 30;

/// An aggregate dimension that drift results cover. Other aggregate dimensions, such as
/// `availability` (D6), have no drift results.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Dimension {
    Quality,
    PassRate,
    Ambiguity,
    LatencyP50Ms,
    LatencyP95Ms,
    CostPerRunUsd,
}

impl Dimension {
    /// Every drift dimension, in the order of the aggregates table comment.
    pub const ALL: [Dimension; 6] = [
        Dimension::Quality,
        Dimension::PassRate,
        Dimension::Ambiguity,
        Dimension::LatencyP50Ms,
        Dimension::LatencyP95Ms,
        Dimension::CostPerRunUsd,
    ];

    /// The `aggregates.dimension` value.
    pub fn as_str(self) -> &'static str {
        match self {
            Dimension::Quality => dimension::QUALITY,
            Dimension::PassRate => dimension::PASS_RATE,
            Dimension::Ambiguity => dimension::AMBIGUITY,
            Dimension::LatencyP50Ms => dimension::LATENCY_P50_MS,
            Dimension::LatencyP95Ms => dimension::LATENCY_P95_MS,
            Dimension::CostPerRunUsd => dimension::COST_PER_RUN_USD,
        }
    }

    /// The drift dimension with this `aggregates.dimension` value, or `None` for a
    /// dimension without drift results.
    pub fn parse(name: &str) -> Option<Dimension> {
        Dimension::ALL
            .into_iter()
            .find(|dimension| dimension.as_str() == name)
    }

    /// Which way is better: higher quality and pass rate; lower ambiguity, latency, and
    /// cost.
    pub fn sense(self) -> Sense {
        match self {
            Dimension::Quality | Dimension::PassRate => Sense::HigherIsBetter,
            Dimension::Ambiguity
            | Dimension::LatencyP50Ms
            | Dimension::LatencyP95Ms
            | Dimension::CostPerRunUsd => Sense::LowerIsBetter,
        }
    }
}

/// Which way a dimension improves.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sense {
    HigherIsBetter,
    LowerIsBetter,
}

/// The direction of a change, by the dimension's sense.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    Improved,
    Degraded,
    /// No change: the stored value `none`.
    Unchanged,
}

impl Direction {
    /// The stored and API value: `improved`, `degraded`, or `none`.
    pub fn as_str(self) -> &'static str {
        match self {
            Direction::Improved => "improved",
            Direction::Degraded => "degraded",
            Direction::Unchanged => "none",
        }
    }

    /// The direction of `delta` on `dimension`. A zero (or NaN) delta is
    /// [`Direction::Unchanged`].
    pub fn of(dimension: Dimension, delta: f64) -> Direction {
        let gain = match dimension.sense() {
            Sense::HigherIsBetter => delta,
            Sense::LowerIsBetter => -delta,
        };
        if gain > 0.0 {
            Direction::Improved
        } else if gain < 0.0 {
            Direction::Degraded
        } else {
            Direction::Unchanged
        }
    }
}

/// The drift thresholds. `Default` has the plan's values.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DriftConfig {
    /// The `|z|` a significant delta reaches (`MAVERICK_DRIFT_Z`).
    pub z_threshold: f64,
    /// The rank-change window (`MAVERICK_DRIFT_TOP_K`). The delta math does not use it.
    pub top_k: usize,
    /// The quality floor, on the [0, 1] scale.
    pub quality_floor: f64,
    /// The pass-rate floor, on the [0, 1] scale.
    pub pass_rate_floor: f64,
    /// The ambiguity floor, on the [0, 1] scale.
    pub ambiguity_floor: f64,
    /// The p50 and p95 latency floor, as a fraction of the previous night's value.
    pub latency_floor_fraction: f64,
    /// The cost floor, as a fraction of the previous night's value.
    pub cost_floor_fraction: f64,
}

impl Default for DriftConfig {
    fn default() -> Self {
        DriftConfig {
            z_threshold: DEFAULT_Z_THRESHOLD,
            top_k: DEFAULT_TOP_K,
            quality_floor: DEFAULT_RATE_FLOOR,
            pass_rate_floor: DEFAULT_RATE_FLOOR,
            ambiguity_floor: DEFAULT_AMBIGUITY_FLOOR,
            latency_floor_fraction: DEFAULT_RELATIVE_FLOOR,
            cost_floor_fraction: DEFAULT_RELATIVE_FLOOR,
        }
    }
}

impl DriftConfig {
    /// The floor of `dimension` when the previous night's value is `prev`: absolute for
    /// quality, pass rate, and ambiguity; a fraction of `prev` for latency and cost.
    pub fn floor(&self, dimension: Dimension, prev: f64) -> f64 {
        match dimension {
            Dimension::Quality => self.quality_floor,
            Dimension::PassRate => self.pass_rate_floor,
            Dimension::Ambiguity => self.ambiguity_floor,
            Dimension::LatencyP50Ms | Dimension::LatencyP95Ms => self.latency_floor_fraction * prev,
            Dimension::CostPerRunUsd => self.cost_floor_fraction * prev,
        }
    }
}

/// One stored aggregate of a cell dimension.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DriftPoint {
    pub as_of: NaiveDate,
    pub ewma: f64,
    /// The variance of the nightly observations.
    pub variance: f64,
    pub measured: bool,
}

/// How one cell dimension changed on night `as_of`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DriftDelta {
    pub dimension: Dimension,
    /// Night `t`.
    pub as_of: NaiveDate,
    /// `ewma_(t-1)`.
    pub prev: f64,
    /// `ewma_t`.
    pub curr: f64,
    /// `ewma_t - ewma_(t-1)`.
    pub delta_prev: f64,
    /// `ewma_t` minus the mean of the measured points in `[t - 7 days, t)`.
    pub delta_7d: Option<f64>,
    /// `ewma_t` minus the mean of the measured points in `[t - 30 days, t)`.
    pub delta_30d: Option<f64>,
    pub z: f64,
    pub direction: Direction,
    pub significant: bool,
}

/// The drift of one cell dimension on the last night of `series` (ascending by `as_of`).
/// `None` when the series has no previous night, or the previous night is not measured.
pub fn cell_delta(
    dimension: Dimension,
    series: &[DriftPoint],
    config: &DriftConfig,
) -> Option<DriftDelta> {
    let (curr, priors) = series.split_last()?;
    let prev = priors.last().filter(|prev| prev.measured)?;
    let delta_prev = curr.ewma - prev.ewma;
    let floor = config.floor(dimension, prev.ewma);
    let scale = prev.variance.sqrt().max(floor);
    let z = if scale > 0.0 { delta_prev / scale } else { 0.0 };
    let significant = curr.measured && z.abs() >= config.z_threshold && delta_prev.abs() >= floor;
    Some(DriftDelta {
        dimension,
        as_of: curr.as_of,
        prev: prev.ewma,
        curr: curr.ewma,
        delta_prev,
        delta_7d: baseline_delta(curr, priors, SHORT_BASELINE_DAYS),
        delta_30d: baseline_delta(curr, priors, LONG_BASELINE_DAYS),
        z,
        direction: Direction::of(dimension, delta_prev),
        significant,
    })
}

/// `curr.ewma` minus the mean of the measured `priors` on or after `curr.as_of - days`.
fn baseline_delta(curr: &DriftPoint, priors: &[DriftPoint], days: u64) -> Option<f64> {
    let start = curr.as_of - Days::new(days);
    let (sum, count) = priors
        .iter()
        .filter(|point| point.measured && point.as_of >= start)
        .fold((0.0, 0_u32), |(sum, count), point| {
            (sum + point.ewma, count + 1)
        });
    (count > 0).then(|| curr.ewma - sum / f64::from(count))
}
