//! The fake provider's per-night schedule (bead y7zj.3.2): opt-in overrides that make one
//! model behave differently on chosen nights, so tests can produce drift deterministically.
//!
//! A [`CompletionRequest`](crate::CompletionRequest) carries no night, so the fake reads the
//! current night from a shared [`FakeNight`] handle that the test driver sets between nights.
//! An override applies when the night is set and the schedule has an entry for the request's
//! model on that night. Otherwise the fake answers exactly as it always has.
//!
//! An override can:
//! - `fail_fraction`: replace the output with `fail_output` (default empty) for that share
//!   of prompts, so graders fail them. The prompts are chosen by a SHA-256 of the model and
//!   the prompt hash, not by the night or by chance, so the same prompts fail every time,
//!   and a larger fraction fails a superset of a smaller one.
//! - `add_latency_ms`: wait that much longer than the fixture's own latency.
//! - `token_factor`: multiply the reported input and output tokens (rounded half away from
//!   zero), which moves cost.
//!
//! A scripted error fixture still fails; only the added latency applies to it.
//!
//! A schedule file is JSON:
//!
//! ```json
//! {"overrides": [
//!   {"model": "gpt-e2e", "nights": ["2026-11-02"], "fail_fraction": 0.5},
//!   {"model": "claude-e2e", "nights": ["2026-11-02", "2026-11-03"],
//!    "add_latency_ms": 400, "token_factor": 2.0}
//! ]}
//! ```
//!
//! `demo-run` reads the file named by [`SCHEDULE_ENV`] and the night in [`NIGHT_ENV`]
//! (`YYYY-MM-DD`). Rust tests build the schedule in process and set the night with
//! [`FakeNight::set`].

use std::collections::HashMap;
use std::fs;
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use chrono::NaiveDate;
use serde::Deserialize;
use sha2::{Digest, Sha256};

use super::FakeError;
use crate::CompletionResponse;

/// The environment variable that names a schedule file for `demo-run`.
pub const SCHEDULE_ENV: &str = "MAVERICK_FAKE_SCHEDULE";
/// The environment variable that sets the current night (`YYYY-MM-DD`) for `demo-run`.
pub const NIGHT_ENV: &str = "MAVERICK_FAKE_NIGHT";

/// One override as written in a schedule file. Build one in Rust with
/// [`OverrideSpec::new`] and struct update syntax.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OverrideSpec {
    /// The model id the override applies to.
    pub model: String,
    /// The nights it applies on.
    pub nights: Vec<NaiveDate>,
    /// The share of prompts, in [0, 1], whose output becomes `fail_output`.
    #[serde(default)]
    pub fail_fraction: f64,
    /// The output that replaces a failed prompt's output.
    #[serde(default)]
    pub fail_output: String,
    /// Extra latency on top of the fixture's own.
    #[serde(default)]
    pub add_latency_ms: u64,
    /// The factor on the reported token counts; at least 0.
    #[serde(default = "unit_factor")]
    pub token_factor: f64,
}

fn unit_factor() -> f64 {
    1.0
}

impl OverrideSpec {
    /// An override for `model` on `nights` that changes nothing until its fields are set.
    #[must_use]
    pub fn new(model: impl Into<String>, nights: impl IntoIterator<Item = NaiveDate>) -> Self {
        Self {
            model: model.into(),
            nights: nights.into_iter().collect(),
            fail_fraction: 0.0,
            fail_output: String::new(),
            add_latency_ms: 0,
            token_factor: unit_factor(),
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ScheduleFile {
    overrides: Vec<OverrideSpec>,
}

/// One validated override.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Override {
    fail_fraction: f64,
    fail_output: String,
    add_latency: Duration,
    token_factor: f64,
}

impl Override {
    /// The latency to add to the fixture's.
    pub(super) fn add_latency(&self) -> Duration {
        self.add_latency
    }

    /// Change a successful response for `model` and the prompt with hash `prompt_hash`.
    pub(super) fn apply(&self, model: &str, prompt_hash: &str, response: &mut CompletionResponse) {
        if fail_point(model, prompt_hash) < self.fail_fraction {
            response.text.clone_from(&self.fail_output);
        }
        response.tokens_in = scale(response.tokens_in, self.token_factor);
        response.tokens_out = scale(response.tokens_out, self.token_factor);
    }
}

/// Where a prompt sits in [0, 1) for `fail_fraction`: the first 53 bits of
/// `sha256(model NUL prompt_hash)`. It does not depend on the night.
#[must_use]
pub fn fail_point(model: &str, prompt_hash: &str) -> f64 {
    let digest = Sha256::digest(format!("{model}\u{0}{prompt_hash}").as_bytes());
    let mut head = [0_u8; 8];
    head.copy_from_slice(&digest[..8]);
    (u64::from_be_bytes(head) >> 11) as f64 / (1_u64 << 53) as f64
}

fn scale(tokens: usize, factor: f64) -> usize {
    (tokens as f64 * factor).round() as usize
}

/// The overrides by (model, night). The default schedule is empty.
#[derive(Debug, Clone, Default)]
pub struct FakeSchedule {
    overrides: HashMap<(String, NaiveDate), Override>,
}

impl FakeSchedule {
    /// An empty schedule.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Add one override, validating in order: `model` is required; `nights` is not empty;
    /// `fail_fraction` is in [0, 1]; `token_factor` is finite and at least 0; each
    /// (model, night) appears once, across the schedule and within `nights`. A rejected
    /// override adds nothing.
    pub fn add(&mut self, spec: &OverrideSpec) -> Result<(), FakeError> {
        if spec.model.is_empty() {
            return Err(FakeError::new("model is required"));
        }
        if spec.nights.is_empty() {
            return Err(FakeError::new("nights is required"));
        }
        if !(0.0..=1.0).contains(&spec.fail_fraction) {
            return Err(FakeError::new(format!(
                "fail_fraction {} is not in [0, 1]",
                spec.fail_fraction
            )));
        }
        if !(spec.token_factor.is_finite() && spec.token_factor >= 0.0) {
            return Err(FakeError::new(format!(
                "token_factor {} is not a finite number of at least 0",
                spec.token_factor
            )));
        }
        let entry = Override {
            fail_fraction: spec.fail_fraction,
            fail_output: spec.fail_output.clone(),
            add_latency: Duration::from_millis(spec.add_latency_ms),
            token_factor: spec.token_factor,
        };
        // Check every night before inserting any, so a rejected override adds nothing.
        for (index, night) in spec.nights.iter().enumerate() {
            let repeated = spec.nights[..index].contains(night);
            if repeated || self.overrides.contains_key(&(spec.model.clone(), *night)) {
                return Err(FakeError::new(format!(
                    "duplicate override for model {:?} night {night}",
                    spec.model
                )));
            }
        }
        for night in &spec.nights {
            self.overrides
                .insert((spec.model.clone(), *night), entry.clone());
        }
        Ok(())
    }

    /// Build from an in-memory list, wrapping each error as
    /// `fake schedule: override <i>: <err>`.
    pub fn from_overrides(specs: &[OverrideSpec]) -> Result<Self, FakeError> {
        let mut schedule = Self::new();
        for (index, spec) in specs.iter().enumerate() {
            schedule
                .add(spec)
                .map_err(|err| FakeError::new(format!("fake schedule: override {index}: {err}")))?;
        }
        Ok(schedule)
    }

    /// Load a schedule file (`{"overrides": [...]}`; unknown fields are errors).
    pub fn from_file(path: impl AsRef<Path>) -> Result<Self, FakeError> {
        let path = path.as_ref();
        let text = fs::read_to_string(path).map_err(|err| {
            FakeError::new(format!("fake schedule: reading {}: {err}", path.display()))
        })?;
        let file: ScheduleFile = serde_json::from_str(&text).map_err(|err| {
            FakeError::new(format!("fake schedule: parsing {}: {err}", path.display()))
        })?;
        let mut schedule = Self::new();
        for (index, spec) in file.overrides.iter().enumerate() {
            schedule.add(spec).map_err(|err| {
                FakeError::new(format!(
                    "fake schedule: {} override {index}: {err}",
                    path.display()
                ))
            })?;
        }
        Ok(schedule)
    }

    /// The number of (model, night) entries.
    #[must_use]
    pub fn len(&self) -> usize {
        self.overrides.len()
    }

    /// Whether the schedule has no entries.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.overrides.is_empty()
    }

    pub(super) fn lookup(&self, model: &str, night: NaiveDate) -> Option<&Override> {
        self.overrides.get(&(model.to_owned(), night))
    }
}

/// The fake's current night, shared between the provider and the test driver. Clones share
/// one value. It starts unset, and an unset night applies no override.
#[derive(Debug, Clone, Default)]
pub struct FakeNight(Arc<Mutex<Option<NaiveDate>>>);

impl FakeNight {
    /// Make `night` the current night.
    pub fn set(&self, night: NaiveDate) {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = Some(night);
    }

    /// Unset the current night.
    pub fn clear(&self) {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = None;
    }

    /// The current night, if set.
    #[must_use]
    pub fn get(&self) -> Option<NaiveDate> {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Parse a night in `YYYY-MM-DD` form, as [`NIGHT_ENV`] holds it.
pub fn parse_night(text: &str) -> Result<NaiveDate, FakeError> {
    NaiveDate::parse_from_str(text, "%Y-%m-%d").map_err(|err| {
        FakeError::new(format!(
            "fake schedule: {NIGHT_ENV} {text:?} is not a YYYY-MM-DD date: {err}"
        ))
    })
}
