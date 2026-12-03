//! The fake provider's per-night schedule (bead y7zj.3.2): an override changes only its
//! model on its nights, chooses failing prompts deterministically, and leaves every other
//! answer exactly as the fixture has it.

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use chrono::NaiveDate;
use maverick_providers::fake::schedule::{
    FakeSchedule, NIGHT_ENV, OverrideSpec, SCHEDULE_ENV, fail_point,
};
use maverick_providers::fake::{FakeProvider, FixtureSpec, hash_prompt};
use maverick_providers::{CompletionRequest, ProviderClient, ProviderErrorKind};
use serde_json::{Map, json};

fn night(day: u32) -> NaiveDate {
    NaiveDate::from_ymd_opt(2026, 11, day).expect("valid date")
}

fn fixture(model: &str, prompt: &str, output: &str) -> FixtureSpec {
    serde_json::from_value(json!({
        "model": model, "prompt": prompt, "output": output,
        "tokens_in": 11, "tokens_out": 7,
    }))
    .expect("fixture")
}

fn request(model: &str, prompt: &str) -> CompletionRequest {
    CompletionRequest {
        model: model.to_owned(),
        system: "ignored".to_owned(),
        prompt: prompt.to_owned(),
        temperature: 0.0,
        max_tokens: 64,
        settings: Map::new(),
    }
}

async fn answer(provider: &FakeProvider, model: &str, prompt: &str) -> (String, usize, usize) {
    let response = provider
        .complete(request(model, prompt))
        .await
        .expect("fixture answers");
    (response.text, response.tokens_in, response.tokens_out)
}

fn good() -> (String, usize, usize) {
    ("good".to_owned(), 11, 7)
}

/// A scratch file under the system temp dir, unique to this test process.
fn scratch_file(name: &str, contents: &str) -> PathBuf {
    let path = std::env::temp_dir().join(format!(
        "maverick-fake-schedule-{}-{name}.json",
        std::process::id()
    ));
    std::fs::write(&path, contents).expect("write scratch file");
    path
}

#[tokio::test]
async fn an_override_applies_only_to_its_model_and_night() {
    let schedule = FakeSchedule::from_overrides(&[OverrideSpec {
        fail_fraction: 1.0,
        fail_output: "bad".to_owned(),
        token_factor: 2.0,
        ..OverrideSpec::new("m1", [night(2)])
    }])
    .expect("schedule");
    let provider =
        FakeProvider::from_fixtures(&[fixture("m1", "p", "good"), fixture("m2", "p", "good")])
            .expect("fake")
            .with_schedule(schedule);
    let handle = provider.night();

    assert_eq!(handle.get(), None);
    assert_eq!(answer(&provider, "m1", "p").await, good(), "no night set");
    handle.set(night(1));
    assert_eq!(answer(&provider, "m1", "p").await, good(), "another night");
    handle.set(night(2));
    assert_eq!(
        answer(&provider, "m1", "p").await,
        ("bad".to_owned(), 22, 14),
        "the scheduled model and night"
    );
    assert_eq!(answer(&provider, "m2", "p").await, good(), "another model");
    handle.set(night(3));
    assert_eq!(
        answer(&provider, "m1", "p").await,
        good(),
        "the night after"
    );

    // Clones share one night.
    let other = handle.clone();
    other.set(night(2));
    assert_eq!(handle.get(), Some(night(2)));
    assert_eq!(provider.night().get(), Some(night(2)));
    other.clear();
    assert_eq!(handle.get(), None);
    assert_eq!(answer(&provider, "m1", "p").await, good(), "cleared");
}

#[tokio::test]
async fn without_a_matching_override_answers_are_unchanged() {
    let plain = FakeProvider::from_fixtures(&[fixture("m", "p", "good")]).expect("fake");
    let empty = FakeProvider::from_fixtures(&[fixture("m", "p", "good")])
        .expect("fake")
        .with_schedule(FakeSchedule::new());
    empty.night().set(night(2));
    let elsewhere = FakeProvider::from_fixtures(&[fixture("m", "p", "good")])
        .expect("fake")
        .with_schedule(
            FakeSchedule::from_overrides(&[OverrideSpec {
                fail_fraction: 1.0,
                ..OverrideSpec::new("other", [night(2)])
            }])
            .expect("schedule"),
        );
    elsewhere.night().set(night(2));
    for provider in [&plain, &empty, &elsewhere] {
        assert_eq!(answer(provider, "m", "p").await, good());
    }
    // A default override (nothing set) changes nothing either.
    let noop = FakeProvider::from_fixtures(&[fixture("m", "p", "good")])
        .expect("fake")
        .with_schedule(
            FakeSchedule::from_overrides(&[OverrideSpec::new("m", [night(2)])]).expect("schedule"),
        );
    noop.night().set(night(2));
    assert_eq!(answer(&noop, "m", "p").await, good());
}

#[tokio::test]
async fn fail_fraction_picks_the_same_nested_prompts_every_time() {
    let prompts: Vec<String> = (0..200).map(|i| format!("prompt {i}")).collect();
    let fixtures: Vec<FixtureSpec> = prompts.iter().map(|p| fixture("m", p, "good")).collect();
    let fractions = [(1, 0.0), (2, 0.25), (3, 0.5), (4, 1.0)];
    let specs: Vec<OverrideSpec> = fractions
        .iter()
        .map(|&(day, fraction)| OverrideSpec {
            fail_fraction: fraction,
            ..OverrideSpec::new("m", [night(day)])
        })
        .collect();
    let provider = FakeProvider::from_fixtures(&fixtures)
        .expect("fake")
        .with_schedule(FakeSchedule::from_overrides(&specs).expect("schedule"));

    let mut failed = Vec::new();
    for (day, fraction) in fractions {
        provider.night().set(night(day));
        let mut set = BTreeSet::new();
        for prompt in &prompts {
            let (text, _, _) = answer(&provider, "m", prompt).await;
            let point = fail_point("m", &hash_prompt(prompt));
            assert!((0.0..1.0).contains(&point));
            // The failing prompts are exactly those below the fraction, and they fail
            // with the default fail output (empty).
            assert_eq!(text.is_empty(), point < fraction, "{prompt} at {fraction}");
            if text.is_empty() {
                set.insert(prompt.clone());
            }
            // Asking again gives the same answer.
            assert_eq!(answer(&provider, "m", prompt).await.0, text);
        }
        failed.push(set);
    }
    assert!(failed[0].is_empty());
    assert!(
        (30..=70).contains(&failed[1].len()),
        "{} of 200",
        failed[1].len()
    );
    assert!(
        (75..=125).contains(&failed[2].len()),
        "{} of 200",
        failed[2].len()
    );
    assert_eq!(failed[3].len(), 200);
    assert!(
        failed[1].is_subset(&failed[2]),
        "a larger fraction fails a superset"
    );
    // The point depends on the model as well as the prompt.
    let hash = hash_prompt("prompt 0");
    assert_ne!(fail_point("m", &hash), fail_point("n", &hash));
}

#[tokio::test]
async fn token_factor_rounds_half_away_from_zero() {
    let provider = FakeProvider::from_fixtures(&[fixture("m", "p", "good")])
        .expect("fake")
        .with_schedule(
            FakeSchedule::from_overrides(&[
                OverrideSpec {
                    token_factor: 1.5,
                    ..OverrideSpec::new("m", [night(1)])
                },
                OverrideSpec {
                    token_factor: 0.5,
                    ..OverrideSpec::new("m", [night(2)])
                },
                OverrideSpec {
                    token_factor: 0.0,
                    ..OverrideSpec::new("m", [night(3)])
                },
            ])
            .expect("schedule"),
        );
    // 11 * 1.5 = 16.5 -> 17 and 7 * 1.5 = 10.5 -> 11.
    provider.night().set(night(1));
    assert_eq!(
        answer(&provider, "m", "p").await,
        ("good".to_owned(), 17, 11)
    );
    // 11 * 0.5 = 5.5 -> 6 and 7 * 0.5 = 3.5 -> 4.
    provider.night().set(night(2));
    assert_eq!(answer(&provider, "m", "p").await, ("good".to_owned(), 6, 4));
    provider.night().set(night(3));
    assert_eq!(answer(&provider, "m", "p").await, ("good".to_owned(), 0, 0));
}

#[tokio::test]
async fn added_latency_waits_longer_even_for_a_scripted_error() {
    let busy: FixtureSpec = serde_json::from_value(json!({
        "model": "m", "prompt": "busy", "error": "rate_limited",
    }))
    .expect("fixture");
    let provider = FakeProvider::from_fixtures(&[fixture("m", "p", "good"), busy])
        .expect("fake")
        .with_schedule(
            FakeSchedule::from_overrides(&[OverrideSpec {
                add_latency_ms: 400,
                ..OverrideSpec::new("m", [night(2)])
            }])
            .expect("schedule"),
        );
    let started = Instant::now();
    assert_eq!(answer(&provider, "m", "p").await, good());
    assert!(
        started.elapsed() < Duration::from_millis(400),
        "no night: no wait"
    );

    provider.night().set(night(2));
    let started = Instant::now();
    assert_eq!(answer(&provider, "m", "p").await, good(), "latency only");
    assert!(started.elapsed() >= Duration::from_millis(400));

    let started = Instant::now();
    let error = provider
        .complete(request("m", "busy"))
        .await
        .expect_err("scripted error");
    assert!(started.elapsed() >= Duration::from_millis(400));
    assert_eq!(error.kind(), ProviderErrorKind::RateLimited);
    assert_eq!(error.to_string(), "fake: rate_limited (status 429)");
}

#[test]
fn overrides_are_validated_in_order() {
    let reject = |spec: OverrideSpec| {
        FakeSchedule::new()
            .add(&spec)
            .expect_err("invalid")
            .to_string()
    };
    let base = || OverrideSpec::new("m", [night(1)]);
    assert_eq!(
        reject(OverrideSpec::new("", Vec::new())),
        "model is required"
    );
    assert_eq!(
        reject(OverrideSpec::new("m", Vec::new())),
        "nights is required"
    );
    for (fraction, shown) in [(1.5, "1.5"), (-0.25, "-0.25"), (f64::NAN, "NaN")] {
        assert_eq!(
            reject(OverrideSpec {
                fail_fraction: fraction,
                ..base()
            }),
            format!("fail_fraction {shown} is not in [0, 1]")
        );
    }
    for (factor, shown) in [(-1.0, "-1"), (f64::INFINITY, "inf"), (f64::NAN, "NaN")] {
        assert_eq!(
            reject(OverrideSpec {
                token_factor: factor,
                ..base()
            }),
            format!("token_factor {shown} is not a finite number of at least 0")
        );
    }
    // The bounds themselves are valid.
    let mut schedule = FakeSchedule::new();
    for (day, fraction, factor) in [(1, 0.0, 0.0), (2, 1.0, 1.0)] {
        schedule
            .add(&OverrideSpec {
                fail_fraction: fraction,
                token_factor: factor,
                ..OverrideSpec::new("m", [night(day)])
            })
            .expect("valid");
    }
    assert_eq!(schedule.len(), 2);
    assert!(!schedule.is_empty());
    assert!(FakeSchedule::new().is_empty());

    // One override covers several nights; a (model, night) appears once.
    let mut schedule = FakeSchedule::new();
    schedule
        .add(&OverrideSpec::new("m", [night(1), night(2)]))
        .expect("two nights");
    schedule
        .add(&OverrideSpec::new("other", [night(2)]))
        .expect("another model");
    assert_eq!(schedule.len(), 3);
    assert_eq!(
        schedule
            .add(&OverrideSpec::new("m", [night(2)]))
            .expect_err("duplicate")
            .to_string(),
        "duplicate override for model \"m\" night 2026-11-02"
    );
    // A rejected override adds none of its nights, even the new ones.
    assert_eq!(
        schedule
            .add(&OverrideSpec::new("other", [night(5), night(2)]))
            .expect_err("duplicate")
            .to_string(),
        "duplicate override for model \"other\" night 2026-11-02"
    );
    assert_eq!(schedule.len(), 3);
    assert_eq!(
        FakeSchedule::new()
            .add(&OverrideSpec::new("m", [night(4), night(4)]))
            .expect_err("repeated night")
            .to_string(),
        "duplicate override for model \"m\" night 2026-11-04"
    );
    assert_eq!(
        FakeSchedule::from_overrides(&[
            OverrideSpec::new("m", [night(2)]),
            OverrideSpec::new("m", [night(2)]),
        ])
        .expect_err("duplicate")
        .to_string(),
        "fake schedule: override 1: duplicate override for model \"m\" night 2026-11-02"
    );
}

#[tokio::test]
async fn a_schedule_file_loads_with_defaults() {
    let path = scratch_file(
        "valid",
        r#"{"overrides": [
            {"model": "m", "nights": ["2026-11-02", "2026-11-03"], "fail_fraction": 1.0,
             "fail_output": "bad"},
            {"model": "n", "nights": ["2026-11-02"], "token_factor": 2.0}
        ]}"#,
    );
    let schedule = FakeSchedule::from_file(&path).expect("loads");
    assert_eq!(schedule.len(), 3);
    let provider =
        FakeProvider::from_fixtures(&[fixture("m", "p", "good"), fixture("n", "p", "good")])
            .expect("fake")
            .with_schedule(schedule);
    provider.night().set(night(3));
    // token_factor defaults to 1 and add_latency_ms to 0.
    assert_eq!(answer(&provider, "m", "p").await, ("bad".to_owned(), 11, 7));
    assert_eq!(answer(&provider, "n", "p").await, good());
    provider.night().set(night(2));
    // fail_fraction defaults to 0.
    assert_eq!(
        answer(&provider, "n", "p").await,
        ("good".to_owned(), 22, 14)
    );
    std::fs::remove_file(&path).expect("cleanup");
}

#[test]
fn schedule_file_errors_name_the_file() {
    let shown = |path: &PathBuf| path.display().to_string();

    let unknown = scratch_file(
        "unknown",
        r#"{"overrides": [{"model": "m", "nights": ["2026-11-02"], "fail_rate": 1}]}"#,
    );
    let error = FakeSchedule::from_file(&unknown)
        .expect_err("unknown field")
        .to_string();
    assert!(
        error.starts_with(&format!(
            "fake schedule: parsing {}: unknown field `fail_rate`",
            shown(&unknown)
        )),
        "{error}"
    );
    std::fs::remove_file(&unknown).expect("cleanup");

    let invalid = scratch_file(
        "invalid",
        r#"{"overrides": [{"model": "", "nights": ["2026-11-02"]}]}"#,
    );
    assert_eq!(
        FakeSchedule::from_file(&invalid)
            .expect_err("invalid")
            .to_string(),
        format!(
            "fake schedule: {} override 0: model is required",
            shown(&invalid)
        )
    );
    std::fs::remove_file(&invalid).expect("cleanup");

    let missing = std::env::temp_dir().join(format!(
        "maverick-fake-schedule-{}-missing.json",
        std::process::id()
    ));
    let error = FakeSchedule::from_file(&missing)
        .expect_err("missing")
        .to_string();
    assert!(
        error.starts_with(&format!("fake schedule: reading {}: ", shown(&missing))),
        "{error}"
    );
}

#[tokio::test]
async fn the_environment_sets_the_schedule_and_the_night() {
    assert_eq!(SCHEDULE_ENV, "MAVERICK_FAKE_SCHEDULE");
    assert_eq!(NIGHT_ENV, "MAVERICK_FAKE_NIGHT");
    let path = scratch_file(
        "env",
        r#"{"overrides": [{"model": "m", "nights": ["2026-11-02"], "fail_fraction": 1.0,
            "fail_output": "bad"}]}"#,
    );
    let path_text = path.display().to_string();
    let build = |vars: Vec<(&'static str, String)>| {
        FakeProvider::from_fixtures(&[fixture("m", "p", "good")])
            .expect("fake")
            .with_schedule_from(move |name| {
                vars.iter()
                    .find(|(key, _)| *key == name)
                    .map(|(_, value)| value.clone())
            })
    };

    // Unset and empty variables change nothing.
    for vars in [
        Vec::new(),
        vec![(SCHEDULE_ENV, String::new()), (NIGHT_ENV, String::new())],
    ] {
        let provider = build(vars).expect("unchanged");
        assert_eq!(provider.night().get(), None);
        provider.night().set(night(2));
        assert_eq!(answer(&provider, "m", "p").await, good());
    }

    let provider = build(vec![
        (SCHEDULE_ENV, path_text.clone()),
        (NIGHT_ENV, "2026-11-02".to_owned()),
    ])
    .expect("scheduled");
    assert_eq!(provider.night().get(), Some(night(2)));
    assert_eq!(answer(&provider, "m", "p").await, ("bad".to_owned(), 11, 7));

    // The night alone sets the handle; the schedule alone waits for a night.
    let provider = build(vec![(SCHEDULE_ENV, path_text.clone())]).expect("schedule only");
    assert_eq!(answer(&provider, "m", "p").await, good());
    provider.night().set(night(2));
    assert_eq!(answer(&provider, "m", "p").await.0, "bad");

    let error = build(vec![(NIGHT_ENV, "11/02/2026".to_owned())])
        .expect_err("bad night")
        .to_string();
    assert!(
        error.starts_with(
            "fake schedule: MAVERICK_FAKE_NIGHT \"11/02/2026\" is not a YYYY-MM-DD date: "
        ),
        "{error}"
    );
    let error = build(vec![(SCHEDULE_ENV, format!("{path_text}.absent"))])
        .expect_err("missing file")
        .to_string();
    assert!(error.starts_with("fake schedule: reading "), "{error}");
    std::fs::remove_file(&path).expect("cleanup");
}
