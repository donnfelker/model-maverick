//! The nightly rehearsal (bead y7zj.2.7): two simulated nights end to end, then a missed
//! third, so the first live nightly is not the first time the whole path runs.
//!
//! Run it with `scripts/nightly-rehearsal.sh`, which builds the binaries first. It is
//! `#[ignore]`d in a plain `cargo test` because it needs those binaries and Docker. Like
//! `tests/full_stack.rs`, it runs the real `maverick` binary as separate processes
//! (`migrate`, `serve --worker-only`, `serve --api-only`, and the CLI) on Postgres 16
//! (testcontainers), against the fake provider over HTTP. No real provider is called and
//! nothing leaves localhost. The corpus is the synthetic public mini-corpus that
//! `full_stack` loads.
//!
//! The nights are real dates next to the wall clock, so the worker's own `batch_watchdog`
//! judges them as it would in production. The run pins every cron to one daily time `T`,
//! ten minutes before the run started, so no scheduled job fires during it. The exception
//! is the watchdog, which runs every minute with a one-minute grace. Night 3 (`D3`) is the
//! UTC date of `T`, night 2 (`D2`) the day before, and night 1 (`D1`) the day before that.
//!
//! Three columns, each with a good fixture answer for every task:
//! - `lead` is the cheapest, so it leads night 1. On night 2 the fake fails every one of its
//!   prompts (the output `{}`), so it degrades and loses the lead.
//! - `rival` has the same quality at three times the price. It leads night 2.
//! - `late` fails every prompt on night 1 and is good on night 2, so it improves.
//!
//! A cell counts as measured after one night (`MAVERICK_SCORING_MIN_NIGHTS=1`), so night 2
//! has drift against night 1. The default waits for three nights.
//!
//! Each step prints its UTC start time and a `PASS` line. A failure prints `FAIL` with the
//! step, then the last 50 lines of every process log. Process logs and the fake provider's
//! request log (prompt hashes only) go to `target/nightly-rehearsal/<timestamp>/`.
//! `MAVERICK_E2E_BREAK=<step>` fails that step on purpose, to check the failure report.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use chrono::{DateTime, Datelike, Duration as ChronoDuration, NaiveDate, Timelike, Utc};
use maverick_e2e::FakeProviderServer;
use maverick_e2e::harness::{Steps, binaries, count, eventually, expect, http, workspace};
use maverick_e2e::process::{Artifacts, FailureReport, Process, free_port, wait_ready};
use maverick_providers::fake::schedule::{FakeSchedule, OverrideSpec};
use maverick_providers::fake::{FakeProvider, FixtureSpec};
use maverick_testdb::Schema;
use serde_json::{Value, json};
use sqlx::PgPool;

static EMPTY: LazyLock<Schema> = LazyLock::new(Schema::empty);

const CORPUS_VERSION: &str = "e2e-rehearsal";
const CAPABILITY: &str = "structured_extraction";
const LEAD: &str = "claude-e2e-lead";
const RIVAL: &str = "gpt-e2e-rival";
const LATE: &str = "claude-e2e-late";
/// A scheduled failure's output: valid JSON that fails every task's schema.
const FAILED_OUTPUT: &str = "{}";
const INTERNAL_TOKEN: &str = "ops:rehearsal-internal-secret";
/// The failure report's tail of each process log.
const TAIL_LINES: usize = 50;
/// How long one night's chain may take.
const NIGHT_BUDGET: Duration = Duration::from_secs(240);
/// How long the watchdog may take: it runs every minute.
const WATCHDOG_BUDGET: Duration = Duration::from_secs(180);
/// Where nothing listens: the provider base URLs that no step uses.
const CLOSED: &str = "http://127.0.0.1:1";

fn corpus_dir() -> PathBuf {
    workspace().join("parity/fixtures/api/testdata/e2e_corpus")
}

/// The good answer for each mini-corpus task (as in `tests/full_stack.rs`).
fn good_output(task_id: &str) -> &'static str {
    match task_id {
        "task_e2ex_001" => r#"{"order_id": "ORD-7"}"#,
        "task_e2ex_002" => r#"{"invoice_number": "INV-2041", "total_due": 1842.50}"#,
        "task_e2ex_003" => r#"{"effective_date": "2025-03-01", "monthly_fee_usd": 12500}"#,
        "task_e2ex_004" => {
            r#"{"subsidiaries": [{"name": "Alpha GmbH", "ownership": "80%", "jurisdiction": "Germany"}, {"name": "Beta KK", "ownership": "55%", "jurisdiction": "Japan"}]}"#
        }
        other => panic!("unexpected task {other}"),
    }
}

/// Every task's good answer for every column's model.
fn fixtures() -> Vec<FixtureSpec> {
    let loaded = maverick_domain::tasks::load(&corpus_dir()).expect("the mini-corpus loads");
    let mut specs = Vec::new();
    for task in &loaded.tasks {
        let prompt = task.prompt_text();
        for model in [LEAD, RIVAL, LATE] {
            specs.push(
                serde_json::from_value(json!({
                    "model": model, "prompt": prompt, "output": good_output(&task.id),
                    "tokens_in": 400, "tokens_out": 60,
                }))
                .expect("fixture"),
            );
        }
    }
    specs
}

/// `late` fails every prompt on night 1, and `lead` on night 2.
fn schedule(clock: &Clock) -> FakeSchedule {
    let failing = |model: &str, night: NaiveDate| OverrideSpec {
        fail_fraction: 1.0,
        fail_output: FAILED_OUTPUT.to_owned(),
        ..OverrideSpec::new(model, [night])
    };
    FakeSchedule::from_overrides(&[failing(LATE, clock.d1), failing(LEAD, clock.d2)])
        .expect("schedule")
}

/// The difficulty tiers that `nightly_smoke` benchmarks: every task's. New columns are in
/// cold start, and a nightly batch runs every task for a cold-start column
/// (`crates/maverick-jobs/src/batch.rs`). No catalog sync runs during the rehearsal to
/// promote them.
fn corpus_tiers() -> BTreeSet<i64> {
    maverick_domain::tasks::load(&corpus_dir())
        .expect("the mini-corpus loads")
        .tasks
        .iter()
        .map(|task| task.difficulty_tier.expect("a tier"))
        .collect()
}

/// The run's schedule and nights.
struct Clock {
    /// `T`: every cron's daily time, ten minutes before the run started.
    scheduled: DateTime<Utc>,
    d1: NaiveDate,
    d2: NaiveDate,
    d3: NaiveDate,
}

impl Clock {
    fn new(started: DateTime<Utc>) -> Self {
        let scheduled = started - ChronoDuration::minutes(10);
        let d3 = scheduled.date_naive();
        let d2 = d3.pred_opt().expect("a day before");
        let d1 = d2.pred_opt().expect("a day before");
        Self {
            scheduled,
            d1,
            d2,
            d3,
        }
    }

    /// `T` as a daily crontab.
    fn daily(&self) -> String {
        format!(
            "{} {} * * *",
            self.scheduled.minute(),
            self.scheduled.hour()
        )
    }

    /// `T` on its weekday as a weekly crontab.
    fn weekly(&self) -> String {
        format!(
            "{} {} * * {}",
            self.scheduled.minute(),
            self.scheduled.hour(),
            self.scheduled.weekday().num_days_from_sunday()
        )
    }
}

fn day(night: NaiveDate) -> String {
    night.format("%Y-%m-%d").to_string()
}

/// The engine's environment: only what `maverick` reads. Every cron is pinned to `T`
/// except the watchdog's, which runs every minute.
fn engine_env(
    db: &str,
    fake: &str,
    public: u16,
    internal: u16,
    clock: &Clock,
) -> Vec<(String, String)> {
    let daily = clock.daily();
    let mut env: Vec<(&str, String)> = vec![
        ("TZ", "UTC".to_owned()),
        ("MAVERICK_ROLE", "origin".to_owned()),
        ("MAVERICK_DATABASE_URL", db.to_owned()),
        ("MAVERICK_INTERNAL_TOKENS", INTERNAL_TOKEN.to_owned()),
        ("MAVERICK_CAPTURE_MASTER_KEY", "c4".repeat(32)),
        ("MAVERICK_PUBLIC_ADDR", format!("127.0.0.1:{public}")),
        ("MAVERICK_INTERNAL_ADDR", format!("127.0.0.1:{internal}")),
        (
            "MAVERICK_ANTHROPIC_API_KEY",
            "fake-anthropic-key".to_owned(),
        ),
        ("MAVERICK_OPENAI_API_KEY", "fake-openai-key".to_owned()),
        ("MAVERICK_ANTHROPIC_BASE_URL", fake.to_owned()),
        ("MAVERICK_OPENAI_BASE_URL", format!("{fake}/openai")),
        ("MAVERICK_GOOGLE_BASE_URL", CLOSED.to_owned()),
        ("MAVERICK_XAI_BASE_URL", CLOSED.to_owned()),
        ("MAVERICK_CLASSIFIER_COLUMN", format!("{LEAD}/direct")),
        ("MAVERICK_RUNNER_REPEATS", "1".to_owned()),
        ("MAVERICK_SCORING_MIN_NIGHTS", "1".to_owned()),
        ("MAVERICK_CRON_WEEKLY", clock.weekly()),
        ("MAVERICK_CRON_BATCH_WATCHDOG", "* * * * *".to_owned()),
        ("MAVERICK_NIGHTLY_GRACE", "1m".to_owned()),
    ];
    for cron in [
        "MAVERICK_CRON_NIGHTLY",
        "MAVERICK_CRON_PREDICTION_LOCK",
        "MAVERICK_CRON_LATENCY_PROBES",
        "MAVERICK_CRON_PRICE_SYNC",
        "MAVERICK_CRON_CATALOG_SYNC",
        "MAVERICK_CRON_MODEL_DISCOVERY",
        "MAVERICK_CRON_CAPTURE_EXPIRY",
        "MAVERICK_CRON_AFFINITY_PRUNE",
        "MAVERICK_CRON_HISTORY_PRUNE",
    ] {
        env.push((cron, daily.clone()));
    }
    env.into_iter()
        .map(|(key, value)| (key.to_owned(), value))
        .collect()
}

/// Runs one CLI command to a zero exit and returns its log (stdout and stderr).
async fn cli(
    steps: &Steps,
    artifacts: &Artifacts,
    engine: &Path,
    name: &str,
    args: &[&str],
    env: &[(String, String)],
) -> String {
    let mut process = Process::spawn(artifacts, name, engine, args, env).expect(name);
    let status = process.wait(Duration::from_secs(60)).await.expect(name);
    let log = process.log();
    assert!(
        status.success(),
        "maverick {}: {status}\n{log}",
        args.join(" ")
    );
    steps.note(format!(
        "maverick {}: exit 0, {}",
        args.join(" "),
        log.lines().last().unwrap_or_default()
    ));
    log
}

/// Every item of a paged history listing (`limit` 200).
async fn listing(steps: &Steps, url: &str, headers: &[(&str, &str)], key: &str) -> Vec<Value> {
    let mut items = Vec::new();
    let mut cursor: Option<String> = None;
    loop {
        let page_url = match &cursor {
            Some(cursor) => format!("{url}&limit=200&cursor={cursor}"),
            None => format!("{url}&limit=200"),
        };
        let reply = http(steps, "GET", &page_url, headers, None).await;
        expect(&reply, 200, key);
        let body = reply.json();
        items.extend(body[key].as_array().expect(key).iter().cloned());
        match body["next_cursor"].as_str() {
            Some(next) => cursor = Some(next.to_owned()),
            None => return items,
        }
    }
}

/// `GET /internal/v1/alerts?kind=` since night 1.
async fn alerts(
    steps: &Steps,
    internal_url: &str,
    headers: &[(&str, &str)],
    kind: &str,
    clock: &Clock,
) -> Vec<Value> {
    let reply = http(
        steps,
        "GET",
        &format!(
            "{internal_url}/internal/v1/alerts?kind={kind}&since={}",
            day(clock.d1)
        ),
        headers,
        None,
    )
    .await;
    expect(&reply, 200, "alerts");
    reply.json()["alerts"].as_array().expect("alerts").clone()
}

/// Waits until the night's `nightly_smoke` batch is completed, its drift report has
/// stamped it, and its `nightly_summary` is written. Returns the batch detail
/// (`GET /internal/v1/batches/{id}`).
async fn finished_night(
    steps: &Steps,
    pool: &PgPool,
    internal_url: &str,
    headers: &[(&str, &str)],
    night: NaiveDate,
) -> Value {
    let night = day(night);
    let settled = eventually(NIGHT_BUDGET, || {
        let pool = pool.clone();
        let night = night.clone();
        async move {
            count(
                &pool,
                &format!(
                    "select count(*) from batches b join alerts a
                       on a.kind = 'nightly_summary' and a.subject->>'batch_id' = b.id
                     where b.kind = 'nightly_smoke' and b.batch_window = '{night}'
                       and b.status = 'completed' and b.drift_reported_at is not null"
                ),
            )
            .await
                == 1
        }
    })
    .await;
    let batches: Vec<(String, String, String)> =
        sqlx::query_as("select kind, batch_window, status from batches order by created_at")
            .fetch_all(pool)
            .await
            .expect("batches");
    steps.note(format!("batches: {batches:?}"));
    assert!(
        settled,
        "night {night} did not finish its chain: {batches:?}"
    );

    let list = http(
        steps,
        "GET",
        &format!("{internal_url}/internal/v1/batches?kind=nightly_smoke"),
        headers,
        None,
    )
    .await;
    expect(&list, 200, "batches");
    let list = list.json();
    let entry = list["batches"]
        .as_array()
        .expect("batches")
        .iter()
        .find(|entry| entry["window"] == night.as_str())
        .unwrap_or_else(|| panic!("no batch for {night}: {list}"))
        .clone();
    let id = entry["id"].as_str().expect("batch id").to_owned();
    let detail = http(
        steps,
        "GET",
        &format!("{internal_url}/internal/v1/batches/{id}"),
        headers,
        None,
    )
    .await;
    expect(&detail, 200, "batch detail");
    let detail = detail.json();
    steps.note(format!("batch {id}: {detail}"));
    assert_eq!(detail["status"], "completed", "{detail}");
    assert!(detail["completed_at"].is_string(), "{detail}");
    for stamp in [
        "rebuilt_at",
        "regression_scanned_at",
        "calibrated_at",
        "drift_reported_at",
    ] {
        assert!(
            detail["chain"][stamp].is_string(),
            "{stamp} is stamped: {detail}"
        );
    }
    // Three columns, every task, one repeat: one run per cell, and every run answered.
    let planned = detail["cells"]["planned"].as_i64().expect("cells planned");
    assert_eq!(planned, 3 * 4, "{detail}");
    assert_eq!(detail["runs"]["ok"].as_i64(), Some(planned), "{detail}");
    for result in ["failed", "timeout", "parse_failure"] {
        assert_eq!(detail["runs"][result], 0, "{result}: {detail}");
    }
    assert_eq!(detail["drift"]["night"], night.as_str(), "{detail}");
    detail
}

fn summary_for<'a>(summaries: &'a [Value], batch_id: &str) -> Vec<&'a Value> {
    summaries
        .iter()
        .filter(|alert| alert["subject"]["batch_id"] == batch_id)
        .collect()
}

/// Equal at the stored `real` (f32) precision.
fn approx(value: &Value, expected: f64) -> bool {
    value
        .as_f64()
        .is_some_and(|value| (value - expected).abs() < 1e-5)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "nightly rehearsal: needs the built binaries and Docker; run scripts/nightly-rehearsal.sh"]
async fn two_nights_and_a_missed_one_run_end_to_end() {
    let mut steps = Steps::stamped();
    let artifacts =
        Artifacts::create_named(&workspace(), "nightly-rehearsal").expect("artifact dir");
    let report = FailureReport::new(&artifacts)
        .tail_lines(TAIL_LINES)
        .step(steps.current());
    eprintln!("rehearsal artifacts: {}", artifacts.dir().display());
    let (engine_bin, _) = binaries();
    let clock = Clock::new(Utc::now());
    let (d1, d2, d3) = (day(clock.d1), day(clock.d2), day(clock.d3));
    let tiers = corpus_tiers();

    // ---- 1. Postgres and the fake provider ----
    steps.begin("Postgres 16 (testcontainers) and the fake provider with the night schedule");
    let Some(db) = maverick_testdb::database(&EMPTY).await else {
        eprintln!("SKIP: Docker is not available (set MAVERICK_TEST_REQUIRE_DB=1 to fail)");
        return;
    };
    let db_url = db.url().to_owned();
    let pool = db.pool().await;
    let fake = Arc::new(
        FakeProviderServer::start(
            FakeProvider::from_fixtures(&fixtures())
                .expect("fixtures")
                .with_schedule(schedule(&clock)),
        )
        .await
        .expect("fake provider"),
    );
    {
        let fake = Arc::clone(&fake);
        report.note(move || {
            format!(
                "fake provider misses (by prompt hash): {:#?}",
                fake.misses()
            )
        });
    }
    steps.note(format!(
        "database {}; fake provider {} ({} fixtures)",
        db.name(),
        fake.url(),
        fixtures().len()
    ));
    steps.note(format!(
        "crons at T = {} (daily \"{}\"); D1 {d1}, D2 {d2}, D3 {d3}; tiers {tiers:?}",
        clock.scheduled.format("%Y-%m-%dT%H:%MZ"),
        clock.daily()
    ));

    // ---- 2. migrate ----
    steps.begin("maverick migrate");
    let (public, api_internal, worker_internal) = (free_port(), free_port(), free_port());
    let env = engine_env(&db_url, fake.url(), public, api_internal, &clock);
    let migrated = cli(
        &steps,
        &artifacts,
        &engine_bin,
        "migrate",
        &["migrate"],
        &env,
    )
    .await;
    assert!(migrated.contains("migrations complete"), "{migrated}");

    // ---- 3. serve --worker-only ----
    steps.begin("maverick serve --worker-only (its internal listener serves the seam)");
    let worker_env = engine_env(&db_url, fake.url(), free_port(), worker_internal, &clock);
    let mut worker = Process::spawn(
        &artifacts,
        "worker",
        &engine_bin,
        &["serve", "--worker-only"],
        &worker_env,
    )
    .expect("spawn worker");
    let internal_url = format!("http://127.0.0.1:{worker_internal}");
    let waited = wait_ready(
        &format!("{internal_url}/health/detail"),
        Duration::from_secs(60),
    )
    .await
    .expect("worker internal listener");
    steps.note(format!("worker internal listener after {waited:?}"));
    let ops = format!("Bearer {INTERNAL_TOKEN}");
    let ops_headers = [("authorization", ops.as_str())];

    // ---- 4. seam ----
    steps.begin("Seam: three columns and a tenant (pool, weights, constraints)");
    let pricing = |input: f64, output: f64| {
        json!({"input_per_mtok": input, "output_per_mtok": output, "currency": "USD",
               "as_of": d1, "source": "list"})
    };
    let mut columns = Vec::new();
    for body in [
        json!({"provider": "anthropic", "model_id": LEAD, "endpoint": "direct",
               "pricing": pricing(1.0, 5.0)}),
        json!({"provider": "openai", "model_id": RIVAL, "endpoint": "direct",
               "pricing": pricing(3.0, 15.0)}),
        json!({"provider": "anthropic", "model_id": LATE, "endpoint": "direct",
               "pricing": pricing(3.0, 15.0)}),
    ] {
        let created = http(
            &steps,
            "POST",
            &format!("{internal_url}/internal/v1/columns"),
            &ops_headers,
            Some(&body),
        )
        .await;
        expect(&created, 201, "column");
        columns.push(created.json()["column_id"].as_str().unwrap().to_owned());
    }
    let [lead, rival, late] = <[String; 3]>::try_from(columns).unwrap();
    steps.note(format!("lead {lead}, rival {rival}, late {late}"));
    let created = http(
        &steps,
        "POST",
        &format!("{internal_url}/internal/v1/tenants"),
        &ops_headers,
        Some(&json!({"name": "rehearsal-tenant"})),
    )
    .await;
    expect(&created, 201, "tenant");
    let tenant_id = created.json()["tenant"]["id"].as_str().unwrap().to_owned();
    let key = http(
        &steps,
        "POST",
        &format!("{internal_url}/internal/v1/tenants/{tenant_id}/api-keys"),
        &ops_headers,
        Some(&json!({"name": "rehearsal"})),
    )
    .await;
    expect(&key, 201, "api key");
    let tenant_key = format!("Bearer {}", key.json()["key"].as_str().unwrap());
    let tenant_headers = [("authorization", tenant_key.as_str())];
    for (resource, body) in [
        (
            "pools",
            json!({"pools": [{"name": "default", "is_default": true,
                              "model_column_ids": [&lead, &rival, &late]}]}),
        ),
        (
            "weights",
            json!({"weights": [{"capability": CAPABILITY, "w_quality": 0.6,
                                "w_cost": 0.3, "w_latency": 0.1, "quality_bar": 0.8}]}),
        ),
        (
            "constraints",
            json!({"constraints": {"max_cost_per_run": null, "max_latency_ms": null}}),
        ),
    ] {
        let put = http(
            &steps,
            "PUT",
            &format!("{internal_url}/internal/v1/tenants/{tenant_id}/{resource}"),
            &ops_headers,
            Some(&body),
        )
        .await;
        expect(&put, 200, resource);
    }

    // ---- 5. corpus ----
    steps.begin("maverick corpus load + activate (the synthetic mini-corpus)");
    let dir = corpus_dir();
    let dir = dir.to_str().expect("utf-8 path");
    cli(
        &steps,
        &artifacts,
        &engine_bin,
        "corpus-load",
        &["corpus", "load", "--version", CORPUS_VERSION, "--dir", dir],
        &env,
    )
    .await;
    cli(
        &steps,
        &artifacts,
        &engine_bin,
        "corpus-activate",
        &["corpus", "activate", "--version", CORPUS_VERSION],
        &env,
    )
    .await;

    // ---- 6. serve --api-only ----
    steps.begin("maverick serve --api-only (a separate process, after provisioning)");
    let mut api = Process::spawn(
        &artifacts,
        "api",
        &engine_bin,
        &["serve", "--api-only"],
        &env,
    )
    .expect("spawn api");
    let public_url = format!("http://127.0.0.1:{public}");
    let waited = wait_ready(&format!("{public_url}/up"), Duration::from_secs(60))
        .await
        .expect("api /up");
    steps.note(format!("api /up after {waited:?}"));

    // ---- 7. night 1 ----
    steps.begin(&format!(
        "Night 1 ({d1}): batch run, the ledger, the chain stamps, the summary, no deltas"
    ));
    fake.night().set(clock.d1);
    cli(
        &steps,
        &artifacts,
        &engine_bin,
        "batch-run-night-1",
        &["batch", "run", "--kind", "nightly_smoke", "--window", &d1],
        &env,
    )
    .await;
    let night1 = finished_night(&steps, &pool, &internal_url, &ops_headers, clock.d1).await;
    let night1_id = night1["id"].as_str().unwrap().to_owned();
    assert_eq!(
        night1["drift"]["significant_improved"], 0,
        "no prior night: {night1}"
    );
    assert_eq!(
        night1["drift"]["significant_degraded"], 0,
        "no prior night: {night1}"
    );
    let deltas = listing(
        &steps,
        &format!("{public_url}/v1/history/drift?since={d1}"),
        &tenant_headers,
        "drift",
    )
    .await;
    assert!(
        deltas.is_empty(),
        "no deltas without a prior night: {deltas:?}"
    );
    let ranks = listing(
        &steps,
        &format!("{public_url}/v1/history/drift/rank-changes?since={d1}"),
        &tenant_headers,
        "rank_changes",
    )
    .await;
    let first_leaders: Vec<&Value> = ranks
        .iter()
        .filter(|change| change["kind"] == "leader_changed")
        .collect();
    assert_eq!(
        first_leaders
            .iter()
            .map(|change| change["difficulty"].as_i64().unwrap())
            .collect::<BTreeSet<_>>(),
        tiers,
        "a first leader in every tier: {ranks:?}"
    );
    for change in &first_leaders {
        assert_eq!(change["as_of"], d1.as_str());
        assert_eq!(change["column_id"], lead.as_str(), "lead leads night 1");
        assert!(
            change["other_column_id"].is_null(),
            "a first leader: {change}"
        );
    }
    assert_eq!(night1["drift"]["leader_changes"], tiers.len(), "{night1}");
    let summaries = alerts(
        &steps,
        &internal_url,
        &ops_headers,
        "nightly_summary",
        &clock,
    )
    .await;
    assert_eq!(
        summary_for(&summaries, &night1_id).len(),
        1,
        "{summaries:?}"
    );

    // ---- 8. night 2 ----
    steps.begin(&format!(
        "Night 2 ({d2}): drift, the leader change, the regression alert, the summary"
    ));
    fake.night().set(clock.d2);
    cli(
        &steps,
        &artifacts,
        &engine_bin,
        "batch-run-night-2",
        &["batch", "run", "--kind", "nightly_smoke", "--window", &d2],
        &env,
    )
    .await;
    let night2 = finished_night(&steps, &pool, &internal_url, &ops_headers, clock.d2).await;
    let night2_id = night2["id"].as_str().unwrap().to_owned();
    let significant = listing(
        &steps,
        &format!("{public_url}/v1/history/drift?since={d2}&significant=true"),
        &tenant_headers,
        "drift",
    )
    .await;
    for delta in &significant {
        assert_eq!(delta["as_of"], d2.as_str(), "{delta}");
    }
    let quality = |column: &str, tier: i64| {
        significant
            .iter()
            .find(|delta| {
                delta["column_id"] == column
                    && delta["difficulty"] == tier
                    && delta["dimension"] == "quality"
            })
            .unwrap_or_else(|| {
                panic!("no significant quality delta for {column} tier {tier}: {significant:?}")
            })
    };
    for &tier in &tiers {
        // The EWMA weight is 0.3. `failed` is the quality the graders give the failed
        // output `{}` for this tier's task, which is late's night 1. It is 0 for most
        // tasks, and above 0 where the task's schema accepts `{}`.
        let improved = quality(&late, tier);
        let failed = improved["prev"].as_f64().expect("prev");
        assert!(failed < 0.5, "late failed night 1: {improved}");
        assert_eq!(improved["direction"], "improved", "{improved}");
        assert!(approx(&improved["curr"], 0.3 + 0.7 * failed), "{improved}");
        assert!(improved["z"].as_f64().unwrap() >= 2.0, "{improved}");
        let degraded = quality(&lead, tier);
        assert_eq!(degraded["direction"], "degraded", "{degraded}");
        assert!(approx(&degraded["prev"], 1.0), "{degraded}");
        assert!(approx(&degraded["curr"], 0.3 * failed + 0.7), "{degraded}");
        assert!(degraded["z"].as_f64().unwrap() <= -2.0, "{degraded}");
    }
    assert!(
        !significant
            .iter()
            .any(|delta| delta["column_id"] == rival.as_str() && delta["dimension"] == "quality"),
        "rival's quality holds: {significant:?}"
    );
    let directed = |direction: &str| {
        significant
            .iter()
            .filter(|delta| delta["direction"] == direction)
            .count()
    };
    assert_eq!(
        night2["drift"]["significant_improved"],
        directed("improved"),
        "the batch counts match the API: {night2}"
    );
    assert_eq!(
        night2["drift"]["significant_degraded"],
        directed("degraded"),
        "the batch counts match the API: {night2}"
    );
    assert_eq!(night2["drift"]["leader_changes"], tiers.len(), "{night2}");
    let regressions = alerts(&steps, &internal_url, &ops_headers, "regression", &clock).await;
    for alert in &regressions {
        assert_eq!(
            alert["subject"]["model_column_id"],
            lead.as_str(),
            "only lead regressed: {alert}"
        );
        assert_eq!(alert["subject"]["as_of"], d2.as_str(), "{alert}");
        assert_eq!(alert["subject"]["batch_id"], night2_id.as_str(), "{alert}");
    }
    assert_eq!(
        regressions
            .iter()
            .map(|alert| alert["subject"]["difficulty_tier"].as_i64().unwrap())
            .collect::<BTreeSet<_>>(),
        tiers,
        "a regression alert in every tier: {regressions:?}"
    );
    let summaries = alerts(
        &steps,
        &internal_url,
        &ops_headers,
        "nightly_summary",
        &clock,
    )
    .await;
    assert_eq!(
        summary_for(&summaries, &night2_id).len(),
        1,
        "{summaries:?}"
    );
    steps.note(format!(
        "night 2: {} significant deltas, {} regression alerts",
        significant.len(),
        regressions.len()
    ));

    // ---- 9. night 3 is missed ----
    steps.begin(&format!(
        "Night 3 ({d3}) left unrun: batch_watchdog writes nightly_missed for it"
    ));
    // The watchdog has run every minute since the worker started, and it counts only the
    // windows scheduled after it first knew the crontab: none so far.
    let missed = count(
        &pool,
        "select count(*) from alerts where kind in ('nightly_missed', 'chain_incomplete')",
    )
    .await;
    assert_eq!(missed, 0, "a new deployment reports no earlier night");
    // A deployment that has run for days knew the nightly crontab before night 1.
    sqlx::query(
        "insert into graphile_worker._private_known_crontabs (identifier, known_since)
         values ('cron.nightly_smoke', $1::timestamptz)
         on conflict (identifier) do update set known_since = excluded.known_since",
    )
    .bind(format!("{d1}T00:00:00Z"))
    .execute(&pool)
    .await
    .expect("known crontab");
    steps.note(format!("cron.nightly_smoke known since {d1}T00:00:00Z"));
    let written = eventually(WATCHDOG_BUDGET, || {
        let pool = pool.clone();
        let d3 = d3.clone();
        async move {
            count(
                &pool,
                &format!(
                    "select count(*) from alerts where kind = 'nightly_missed'
                       and subject->>'window' = '{d3}'"
                ),
            )
            .await
                == 1
        }
    })
    .await;
    assert!(written, "no nightly_missed alert for {d3}");
    let missed = alerts(
        &steps,
        &internal_url,
        &ops_headers,
        "nightly_missed",
        &clock,
    )
    .await;
    assert_eq!(missed.len(), 1, "only night 3 is missed: {missed:?}");
    assert_eq!(
        missed[0]["subject"],
        json!({"kind": "nightly_smoke", "window": d3}),
        "{missed:?}"
    );
    assert_eq!(missed[0]["severity"], "critical", "{missed:?}");
    let stalled = alerts(
        &steps,
        &internal_url,
        &ops_headers,
        "chain_incomplete",
        &clock,
    )
    .await;
    assert!(stalled.is_empty(), "night 2's chain finished: {stalled:?}");

    // ---- 10. metrics ----
    steps.begin("Metrics: skipped (the e2e harness has no OTLP collector)");
    steps.note(
        "SKIP: the e2e harness has no mock OTLP collector. \
         crates/acceptance/tests/batch_metrics.rs checks the maverick.batch.* metrics of a \
         night through one (bead y7zj.2.6).",
    );

    // ---- 11. drift API and drift report ----
    steps.begin(&format!(
        "GET /v1/history/drift and rank-changes; maverick drift report --night {d2}"
    ));
    let ranks = listing(
        &steps,
        &format!("{public_url}/v1/history/drift/rank-changes?since={d2}"),
        &tenant_headers,
        "rank_changes",
    )
    .await;
    assert_eq!(
        ranks.len(),
        tiers.len(),
        "one leader change per tier: {ranks:?}"
    );
    for change in &ranks {
        assert_eq!(change["as_of"], d2.as_str(), "{change}");
        assert_eq!(change["kind"], "leader_changed", "{change}");
        assert_eq!(change["column_id"], rival.as_str(), "rival leads: {change}");
        assert_eq!(change["other_column_id"], lead.as_str(), "{change}");
        assert_eq!(change["to_rank"], 0, "{change}");
    }
    let markdown = cli(
        &steps,
        &artifacts,
        &engine_bin,
        "drift-report-md",
        &["drift", "report", "--night", &d2],
        &env,
    )
    .await;
    assert!(
        markdown.starts_with(&format!("# Drift report: {d2}\n\n## {d2}\n")),
        "{markdown}"
    );
    for &tier in &tiers {
        let line = format!("- {CAPABILITY} tier {tier}: {rival} replaces {lead}");
        assert!(markdown.contains(&line), "{line}\n{markdown}");
        for (column, model, direction) in [
            (&lead, format!("anthropic/{LEAD}"), "degraded"),
            (&late, format!("anthropic/{LATE}"), "improved"),
        ] {
            let row = format!("| {tier} | {column} | {model} | quality |");
            assert!(
                markdown
                    .lines()
                    .any(|line| line.starts_with(&row)
                        && line.ends_with(&format!("| {direction} |"))),
                "{row} ... {direction}\n{markdown}"
            );
        }
    }
    let report_json = cli(
        &steps,
        &artifacts,
        &engine_bin,
        "drift-report-json",
        &["drift", "report", "--night", &d2, "--format", "json"],
        &env,
    )
    .await;
    let report_json: Value = serde_json::from_str(&report_json).expect("drift report JSON");
    assert_eq!(
        report_json,
        json!({"rank_changes": ranks, "deltas": significant}),
        "drift report --format json prints the API's items"
    );

    // ---- 12. shutdown ----
    steps.begin("SIGTERM the api and the worker; clean exits; no job failed");
    for process in [&mut api, &mut worker] {
        let status = process
            .terminate(Duration::from_secs(45))
            .await
            .unwrap_or_else(|error| panic!("{error}"));
        assert!(status.success(), "{}: {status}", process.name());
        assert!(process.log().contains("\"stopped\""), "{}", process.name());
    }
    let failed_jobs = count(
        &pool,
        "select count(*) from alerts where kind = 'job_failure'",
    )
    .await;
    assert_eq!(failed_jobs, 0, "no job failure alert");

    // ---- 13. privacy and the fake provider's log ----
    steps.begin("No task prompt in any process log; fake provider log saved");
    let loaded = maverick_domain::tasks::load(&corpus_dir()).expect("the mini-corpus loads");
    for task in &loaded.tasks {
        let prompt = task.prompt_text();
        let line = prompt.lines().next().expect("a prompt line");
        for (name, log) in artifacts.logs() {
            assert!(
                !log.contains(line),
                "{name}.log carries {}'s prompt",
                task.id
            );
        }
    }
    let served = fake.served();
    artifacts
        .write("fake-provider.txt", &format!("{served:#?}"))
        .expect("fake log");
    steps.note(format!(
        "{} provider calls, {} misses",
        served.len(),
        fake.misses().len()
    ));
    assert!(
        fake.misses().is_empty(),
        "every provider call had a fixture"
    );
    steps.finish();
    eprintln!("rehearsal artifacts: {}", artifacts.dir().display());
    drop(report);
    pool.close().await;
    db.close().await;
}
