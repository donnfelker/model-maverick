//! `nightly_summary` on real Postgres with the fake provider and graphile_worker (bead
//! y7zj.2.5, gap plan 2026-12-02 §3.1).
//!
//! One info operator alert per benchmark batch. A batch that ran waits for its chain's
//! `regression_scan` and `drift_report`. A skipped batch and a batch with nothing to run get
//! theirs from the batch job. A redelivered chain writes no second one.
//!
//! The completed-night fixture (`seed_counted_night`) and its expected message:
//!
//! - batch `bat_night`: nightly_smoke 2030-05-02, attempt 2, runs 20 ok, 2 failed,
//!   1 timed out, 3 parse failures, cells 4 planned and 1 skipped, spend 1.0625 actual,
//!   1.25 projected, 0.125 judge. The nightly cap is 25.
//! - regressions: two name the batch (one critical), one names another batch, and one
//!   `parse_failure_rate` names the batch. So 2 (1 critical).
//! - drift on 2030-05-02: 12 significant deltas (|z| from 3.25 to 6.0) and one that is not
//!   significant (|z| 9.5). The top 10 by |z| are the 12 less the two smallest (3.25 and
//!   3.5); the non-significant 9.5 is left out. 8 improved and 4 degraded are significant.
//! - rank changes: three `leader_changed` rows (a new leader that replaces one, a first
//!   leader, and a cell with no leader left) and one `rank_moved`.

use std::net::TcpListener;
use std::sync::{Arc, LazyLock, Mutex, PoisonError};
use std::time::Duration;

use chrono::NaiveDate;
use graphile_worker::{Worker, WorkerOptions, WorkerUtils};
use maverick_alerts::{AlertNotifier, Destination, Fanout, Webhook};
use maverick_domain::drift::DriftConfig;
use maverick_domain::graders::{GoldenAnswer, Registry};
use maverick_domain::spend::SpendCaps;
use maverick_jobs::batch::{BatchConfig, NightlySmokeJob};
use maverick_jobs::drift_report::{DriftReportArgs, DriftReportConfig, DriftReportJob};
use maverick_jobs::nightly_summary::{NightlySummaryConfig, write_for_window, write_if_due};
use maverick_jobs::predictions::{CalibrationConfig, CalibrationScoreJob};
use maverick_jobs::rebuild::{AggregateRebuildJob, RebuildConfig};
use maverick_jobs::regression_scan::{RegressionScanConfig, RegressionScanJob};
use maverick_jobs::{
    BatchFollowupArgs, BatchLeaseConfig, BatchLeaseManager, JobArgs, JobKind, NightlySmokeArgs,
};
use maverick_providers::fake::{FakeProvider, FixtureSpec};
use maverick_runner::{Clients, RunnerConfig};
use maverick_store::alerts::{self, Alert};
use maverick_store::batches::{self, ChainStage};
use maverick_store::catalog::{self, NewModelColumn};
use maverick_store::corpus::{self, TaskUpsert};
use maverick_store::drift::{self, DriftNight, NewDriftDelta, NewDriftRankChange};
use maverick_store::health::GRAPHILE_WORKER_SCHEMA;
use maverick_store::{Decimal, JsonRawValue, MIGRATOR};
use maverick_testdb::Schema;
use serde_json::{Value, json};
use sqlx::PgPool;
use sqlx::postgres::PgPoolOptions;
use test_support::{init_test_tracing, init_test_tracing_with_secrets};

static SCHEMA: LazyLock<Schema> = LazyLock::new(|| {
    Schema::sqlx(&MIGRATOR).then(Schema::custom("graphile_worker 0.13", |url| async move {
        let pool = PgPoolOptions::new()
            .max_connections(2)
            .connect(&url)
            .await?;
        WorkerUtils::new(pool.clone(), GRAPHILE_WORKER_SCHEMA)
            .migrate()
            .await?;
        pool.close().await;
        Ok(())
    }))
});

const VERSION: &str = "corpus-summary";
const WARM_MODEL: &str = "claude-summary";
const COLD_MODEL: &str = "gpt-summary";

/// Synthetic tasks (not corpus text): two smoke members and one sweep-only task.
const TASKS: [(&str, i16, bool, &str, &str); 3] = [
    (
        "task_s1",
        1,
        true,
        "What is six times seven? Answer with a number.",
        "42",
    ),
    (
        "task_s3",
        3,
        false,
        "How many days are in a week? Answer with a number.",
        "7",
    ),
    (
        "task_s4",
        4,
        true,
        "What color is a clear daytime sky? Answer with one word.",
        "blue",
    ),
];

fn json_raw(text: &str) -> Box<JsonRawValue> {
    JsonRawValue::from_string(text.to_owned()).expect("json")
}

/// Records each notified alert's kind and severity.
#[derive(Default)]
struct Recorder(Mutex<Vec<(String, String)>>);

impl Recorder {
    fn seen(&self) -> Vec<(String, String)> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

impl AlertNotifier for Recorder {
    fn notify(&self, alert: &Alert) {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((alert.kind.clone(), alert.severity.clone()));
    }
}

async fn seed_column(pool: &PgPool, id: &str, provider: &str, model: &str, status: &str) {
    catalog::create_model_column(
        pool,
        &NewModelColumn {
            id,
            provider,
            model_id: model,
            endpoint: "direct",
            settings: &json_raw("{}"),
            status,
            pricing: &json_raw(r#"{"input_per_mtok": 3.0, "output_per_mtok": 15.0}"#),
            quality_source_column_id: None,
            cold_start_until: None,
            deprecation_date: None,
            execution_aliases: None,
            retention_mode: None,
            retention_verified_at: None,
            retention_valid_until: None,
            retention_source: None,
            execution_alias_retention: None,
            param_constraints: None,
        },
    )
    .await
    .expect("column");
}

/// Three tasks, a warm anthropic column (2 smoke tasks x 3 repeats), and a cold-start
/// openai column (every task x 3 repeats): 15 runs over 5 cells.
async fn seed_smoke(pool: &PgPool) {
    corpus::upsert_corpus_version(pool, VERSION, "summary tests", 3, true)
        .await
        .expect("version");
    let tags: Vec<String> = Vec::new();
    for (id, tier, smoke, prompt, answer) in TASKS {
        let graders = format!(
            r#"[{{"type":"golden_answer","version":1,"weight_dimensions":{{"answer_correctness":1}},"spec":{{"answers":[{{"value":"{answer}"}}]}}}}]"#
        );
        corpus::upsert_task(
            pool,
            &TaskUpsert {
                id,
                capability: "structured_extraction",
                domain_tags: &tags,
                difficulty_tier: tier,
                difficulty_knobs: &json_raw("{}"),
                prompt,
                attachments: &json_raw("[]"),
                temperature: 0.0,
                max_tokens: 200,
                grader_specs: &json_raw(&graders),
                dimension_weights: &json_raw(r#"{"answer_correctness":1.0}"#),
                pass_threshold: 0.7,
                smoke_member: smoke,
                corpus_version: VERSION,
                active: true,
            },
        )
        .await
        .expect("task");
    }
    seed_column(pool, "col_warm", "anthropic", WARM_MODEL, "active").await;
    seed_column(pool, "col_cold", "openai", COLD_MODEL, "cold_start").await;
}

/// Every task answers correctly with 100 tokens in and 10 out: $0.00045 a run.
fn fake() -> Arc<FakeProvider> {
    let mut specs = Vec::new();
    for model in [WARM_MODEL, COLD_MODEL] {
        for (_, _, _, prompt, answer) in TASKS {
            let spec = json!({"model": model, "prompt": prompt, "output": answer, "tokens_in": 100, "tokens_out": 10});
            specs.push(serde_json::from_value::<FixtureSpec>(spec).expect("fixture"));
        }
    }
    Arc::new(FakeProvider::from_fixtures(&specs).expect("fake"))
}

fn lease() -> BatchLeaseManager {
    BatchLeaseManager::new(BatchLeaseConfig {
        lease_ttl: Duration::from_secs(600),
        heartbeat_interval: Duration::from_secs(200),
        owner_stale_after: Duration::from_secs(60),
        graphile_schema: GRAPHILE_WORKER_SCHEMA.to_string(),
    })
}

fn batch_config(caps: SpendCaps) -> BatchConfig {
    let fake = fake();
    let mut graders = Registry::new();
    graders.must_register(Arc::new(GoldenAnswer));
    BatchConfig {
        repeats: 3,
        caps,
        lease: lease(),
        runner: RunnerConfig {
            timeout: Duration::from_secs(30),
            ..RunnerConfig::default()
        },
        clients: Clients::new()
            .with("anthropic", Arc::clone(&fake) as _)
            .with("openai", fake),
        graders: Arc::new(graders),
        notifier: None,
    }
}

fn summary_config(caps: SpendCaps, notifier: Arc<dyn AlertNotifier>) -> NightlySummaryConfig {
    NightlySummaryConfig {
        enabled: true,
        caps,
        notifier: Some(notifier),
    }
}

const CAPS: SpendCaps = SpendCaps {
    nightly_usd: 25.0,
    weekly_usd: 500.0,
};

/// A worker with the whole chain. Without `summary` it writes no summary.
async fn chain_worker(
    pool: &PgPool,
    caps: SpendCaps,
    summary: Option<NightlySummaryConfig>,
) -> Worker {
    let mut options = WorkerOptions::default()
        .concurrency(1)
        .schema(GRAPHILE_WORKER_SCHEMA)
        .pg_pool(pool.clone())
        .add_extension(batch_config(caps))
        .add_extension(RebuildConfig {
            matrix_export_enabled: false,
            alpha: 0.3,
            lambda_var: 0.5,
            lambda_amb: 0.25,
            min_nights: 3,
            runner_timeout: Duration::from_secs(120),
            lease: lease(),
        })
        .add_extension(RegressionScanConfig {
            alpha: 0.3,
            lease: lease(),
            notifier: None,
        })
        .add_extension(CalibrationConfig { lease: lease() })
        .add_extension(DriftReportConfig {
            drift: DriftConfig::default(),
            lease: lease(),
        })
        .define_job::<NightlySmokeJob>()
        .define_job::<AggregateRebuildJob>()
        .define_job::<RegressionScanJob>()
        .define_job::<CalibrationScoreJob>()
        .define_job::<DriftReportJob>();
    if let Some(summary) = summary {
        options = options.add_extension(summary);
    }
    options.init().await.expect("worker")
}

async fn add(worker: &Worker, job: JobArgs) {
    let spec = job.job_spec().expect("spec");
    let utils = worker.create_utils();
    match job {
        JobArgs::NightlySmoke(args) => utils.add_job(NightlySmokeJob(args), spec).await,
        JobArgs::AggregateRebuild(args) => utils.add_job(AggregateRebuildJob(args), spec).await,
        JobArgs::RegressionScan(args) => utils.add_job(RegressionScanJob(args), spec).await,
        JobArgs::DriftReport(args) => utils.add_job(DriftReportJob(args), spec).await,
        other => panic!("not a chain job: {other:?}"),
    }
    .expect("enqueue");
}

fn smoke(night: &str) -> JobArgs {
    JobArgs::NightlySmoke(NightlySmokeArgs {
        night: night.to_owned(),
    })
}

async fn queued(pool: &PgPool) -> i64 {
    sqlx::query_scalar("select count(*) from graphile_worker._private_jobs")
        .fetch_one(pool)
        .await
        .expect("queued")
}

/// Runs the worker until no job is left. A failed job stays queued for its retry, so a
/// failure ends here.
async fn drain(pool: &PgPool, worker: &Worker) {
    for _ in 0..12 {
        worker.run_once().await.expect("run");
        if queued(pool).await == 0 {
            return;
        }
    }
    panic!("{} jobs still queued", queued(pool).await);
}

async fn summaries(pool: &PgPool) -> Vec<Alert> {
    alerts::list_alerts_by_kind(pool, "nightly_summary")
        .await
        .expect("summaries")
}

fn subject(alert: &Alert) -> Value {
    serde_json::from_str(alert.subject.get()).expect("subject")
}

#[tokio::test]
async fn a_fake_night_writes_one_summary_and_a_redelivered_chain_writes_none() {
    let _tracing = init_test_tracing();
    let Some(db) = maverick_testdb::database(&SCHEMA).await else {
        return;
    };
    let pool = db.pool().await;
    seed_smoke(&pool).await;
    let recorder = Arc::new(Recorder::default());
    let config = summary_config(CAPS, Arc::clone(&recorder) as _);
    let worker = chain_worker(&pool, CAPS, Some(config.clone())).await;

    add(&worker, smoke("2030-03-10")).await;
    drain(&pool, &worker).await;

    let batch = batches::get_batch(&pool, "nightly_smoke", "2030-03-10")
        .await
        .expect("batch");
    assert!(batch.regression_scanned_at.is_some());
    assert!(batch.drift_reported_at.is_some());
    let stored = summaries(&pool).await;
    assert_eq!(stored.len(), 1, "one summary");
    assert_eq!(stored[0].severity, "info");
    assert_eq!(
        subject(&stored[0]),
        json!({"kind": "nightly_smoke", "window": "2030-03-10", "batch_id": batch.id})
    );
    let projected = batch.projected_usd.expect("projected").normalize();
    assert!(projected > Decimal::ZERO);
    // 15 runs at $0.00045. The first night has no earlier night: no delta and no
    // regression. The cells are unmeasured (n 1 < 3 nights), so no column is ranked.
    assert_eq!(
        stored[0].message,
        format!(
            "nightly_smoke 2030-03-10: batch {} completed, attempt 1\n\
             runs: 15 ok, 0 failed, 0 timed out, 0 parse failures\n\
             cells: 5 planned, 0 skipped\n\
             spend: $0.00675 actual, ${projected} projected, cap $25, judge $0\n\
             regressions: 0 (0 critical)\n\
             drift on 2030-03-10: 0 deltas, 0 significant improvements, \
             0 significant degradations, 0 leader changes, 0 top-k moves",
            batch.id
        )
    );
    assert_eq!(
        recorder.seen(),
        [("nightly_summary".to_owned(), "info".to_owned())]
    );

    // Redeliver the batch and every chain job: each finds its window finished (D10).
    let followup = BatchFollowupArgs {
        night: "2030-03-10".to_owned(),
        batch_id: batch.id.clone(),
    };
    add(&worker, smoke("2030-03-10")).await;
    add(&worker, JobArgs::AggregateRebuild(followup.clone())).await;
    add(&worker, JobArgs::RegressionScan(followup)).await;
    add(
        &worker,
        JobArgs::DriftReport(DriftReportArgs {
            night: "2030-03-10".to_owned(),
            batch_id: Some(batch.id.clone()),
        }),
    )
    .await;
    drain(&pool, &worker).await;
    assert_eq!(summaries(&pool).await.len(), 1, "no second summary");
    assert_eq!(recorder.seen().len(), 1);
    assert!(
        !write_if_due(&pool, &batch.id, &config)
            .await
            .expect("again")
    );
    db.close().await;
}

#[tokio::test]
async fn a_retried_followup_writes_a_summary_its_first_delivery_missed() {
    let _tracing = init_test_tracing();
    let Some(db) = maverick_testdb::database(&SCHEMA).await else {
        return;
    };
    let pool = db.pool().await;
    seed_smoke(&pool).await;
    // The first worker has no summary config: the chain finishes and nothing is written,
    // as when a worker dies between drift_report's commit and its summary step.
    let first = chain_worker(&pool, CAPS, None).await;
    add(&first, smoke("2030-03-11")).await;
    drain(&pool, &first).await;
    assert!(summaries(&pool).await.is_empty());
    let batch = batches::get_batch(&pool, "nightly_smoke", "2030-03-11")
        .await
        .expect("batch");

    let recorder = Arc::new(Recorder::default());
    let second = chain_worker(
        &pool,
        CAPS,
        Some(summary_config(CAPS, Arc::clone(&recorder) as _)),
    )
    .await;
    add(
        &second,
        JobArgs::DriftReport(DriftReportArgs {
            night: "2030-03-11".to_owned(),
            batch_id: Some(batch.id.clone()),
        }),
    )
    .await;
    drain(&pool, &second).await;
    let stored = summaries(&pool).await;
    assert_eq!(stored.len(), 1);
    assert_eq!(subject(&stored[0])["batch_id"], batch.id.as_str());
    assert_eq!(recorder.seen().len(), 1);
    db.close().await;
}

#[tokio::test]
async fn a_night_with_nothing_to_run_and_a_refused_night_get_their_summary_at_once() {
    let _tracing = init_test_tracing();
    let Some(db) = maverick_testdb::database(&SCHEMA).await else {
        return;
    };
    let pool = db.pool().await;
    let caps = SpendCaps {
        nightly_usd: 0.000_001,
        weekly_usd: 500.0,
    };
    let recorder = Arc::new(Recorder::default());
    let worker = chain_worker(
        &pool,
        caps,
        Some(summary_config(caps, Arc::clone(&recorder) as _)),
    )
    .await;

    // No corpus yet: nothing to run, and no chain.
    add(&worker, smoke("2030-09-01")).await;
    drain(&pool, &worker).await;
    let empty = batches::get_batch(&pool, "nightly_smoke", "2030-09-01")
        .await
        .expect("empty batch");
    assert_eq!(empty.rebuilt_at, None);
    let stored = summaries(&pool).await;
    assert_eq!(stored.len(), 1);
    assert_eq!(
        stored[0].message,
        format!(
            "nightly_smoke 2030-09-01: batch {} completed, attempt 1\n\
             runs: 0 ok, 0 failed, 0 timed out, 0 parse failures\n\
             cells: 0 planned, 0 skipped\n\
             spend: $0 actual, $0 projected, cap $0.000001, judge $0\n\
             no chain ran: the batch had nothing to run",
            empty.id
        )
    );

    // A corpus over the cap: the spend guard skips the night (G8). A skipped cell is a
    // planned cell with no run, so all 5 are skipped.
    seed_smoke(&pool).await;
    add(&worker, smoke("2030-09-02")).await;
    drain(&pool, &worker).await;
    let refused = batches::get_batch(&pool, "nightly_smoke", "2030-09-02")
        .await
        .expect("refused batch");
    assert_eq!(refused.status, "skipped");
    let projected = refused.projected_usd.expect("projected").normalize();
    let stored = summaries(&pool).await;
    assert_eq!(stored.len(), 2);
    assert_eq!(
        subject(&stored[1]),
        json!({"kind": "nightly_smoke", "window": "2030-09-02", "batch_id": refused.id})
    );
    assert_eq!(
        stored[1].message,
        format!(
            "nightly_smoke 2030-09-02: batch {} skipped (spend_refusal), attempt 1\n\
             runs: 0 ok, 0 failed, 0 timed out, 0 parse failures\n\
             cells: 5 planned, 5 skipped\n\
             spend: $0 actual, ${projected} projected, cap $0.000001, judge $0\n\
             no chain ran: the batch was skipped",
            refused.id
        )
    );
    assert_eq!(
        recorder.seen(),
        [
            ("nightly_summary".to_owned(), "info".to_owned()),
            ("nightly_summary".to_owned(), "info".to_owned()),
        ]
    );
    db.close().await;
}

/// The batch and drift rows in the module doc, with the batch stamped by neither stage.
async fn seed_counted_night(pool: &PgPool) {
    for column in ["col_a", "col_b", "col_c", "col_d"] {
        seed_column(
            pool,
            column,
            "anthropic",
            &format!("model-{column}"),
            "active",
        )
        .await;
    }
    sqlx::query(
        "insert into batches (id, kind, batch_window, status, attempt, cells_planned,
             cells_skipped, runs_ok, runs_failed, runs_timeout, runs_parse_failure,
             projected_usd, actual_usd, judge_usd)
         values ('bat_night', 'nightly_smoke', '2030-05-02', 'completed', 2, 4, 1, 20, 2, 1,
             3, 1.2500, 1.0625, 0.1250)",
    )
    .execute(pool)
    .await
    .expect("batch");
    for (id, kind, severity, subject) in [
        (
            "alr_r1",
            "regression",
            "critical",
            r#"{"batch_id":"bat_night"}"#,
        ),
        (
            "alr_r2",
            "regression",
            "warning",
            r#"{"batch_id":"bat_night"}"#,
        ),
        (
            "alr_r3",
            "regression",
            "critical",
            r#"{"batch_id":"bat_other"}"#,
        ),
        (
            "alr_p1",
            "parse_failure_rate",
            "warning",
            r#"{"batch_id":"bat_night"}"#,
        ),
    ] {
        alerts::insert_alert(pool, id, kind, severity, &json_raw(subject), "message")
            .await
            .expect("alert");
    }
    let delta = |column: &str, tier: i16, z: f32, significant: bool| NewDriftDelta {
        model_column_id: column.to_owned(),
        capability: "coding".to_owned(),
        difficulty_tier: tier,
        dimension: "quality".to_owned(),
        prev: 0.5,
        curr: if z > 0.0 { 0.75 } else { 0.25 },
        delta_prev: if z > 0.0 { 0.25 } else { -0.25 },
        delta_7d: None,
        delta_30d: None,
        z,
        direction: if z > 0.0 { "improved" } else { "degraded" }.to_owned(),
        significant,
        matrix_version: "v1".to_owned(),
    };
    // (column, tier) is unique per dimension, so each delta is its own cell.
    let deltas = [
        delta("col_a", 1, 6.0, true),
        delta("col_b", 1, -5.75, true),
        delta("col_c", 1, 5.5, true),
        delta("col_d", 1, 5.25, true),
        delta("col_a", 2, -5.0, true),
        delta("col_b", 2, 4.75, true),
        delta("col_c", 2, 4.5, true),
        delta("col_d", 2, -4.25, true),
        delta("col_a", 3, 4.0, true),
        delta("col_b", 3, 3.75, true),
        delta("col_c", 3, -3.5, true),
        delta("col_d", 3, 3.25, true),
        delta("col_a", 4, 9.5, false),
    ];
    let change = |kind: &str,
                  tier: i16,
                  column: &str,
                  from: Option<i32>,
                  to: Option<i32>,
                  other: Option<&str>| NewDriftRankChange {
        capability: "coding".to_owned(),
        difficulty_tier: tier,
        kind: kind.to_owned(),
        model_column_id: column.to_owned(),
        from_rank: from,
        to_rank: to,
        other_column_id: other.map(str::to_owned),
        matrix_version: "v1".to_owned(),
    };
    let changes = [
        change(
            "leader_changed",
            1,
            "col_b",
            Some(1),
            Some(0),
            Some("col_a"),
        ),
        change("leader_changed", 2, "col_c", None, Some(0), None),
        change("leader_changed", 3, "col_d", Some(0), None, None),
        change("rank_moved", 1, "col_c", Some(4), Some(2), None),
    ];
    let mut conn = pool.acquire().await.expect("conn");
    drift::replace_night(
        &mut conn,
        &DriftNight {
            as_of: NaiveDate::from_ymd_opt(2030, 5, 2).expect("night"),
            batch_id: Some("bat_night"),
            deltas: &deltas,
            rank_changes: &changes,
        },
    )
    .await
    .expect("drift");
}

#[tokio::test]
async fn the_summary_waits_for_both_stages_and_counts_the_batch_regressions_and_drift() {
    let _tracing = init_test_tracing();
    let Some(db) = maverick_testdb::database(&SCHEMA).await else {
        return;
    };
    let pool = db.pool().await;
    seed_counted_night(&pool).await;
    let recorder = Arc::new(Recorder::default());
    let config = summary_config(CAPS, Arc::clone(&recorder) as _);
    let night = NaiveDate::from_ymd_opt(2030, 5, 2).expect("night");

    assert!(
        !write_if_due(&pool, "bat_night", &config)
            .await
            .expect("none")
    );
    batches::stamp_chain(&pool, "bat_night", ChainStage::RegressionScan)
        .await
        .expect("stamp");
    assert!(
        !write_if_due(&pool, "bat_night", &config)
            .await
            .expect("one")
    );
    batches::stamp_chain(&pool, "bat_night", ChainStage::DriftReport)
        .await
        .expect("stamp");
    drift::set_batch_night(&pool, "bat_night", night)
        .await
        .expect("night");
    let off = NightlySummaryConfig {
        enabled: false,
        ..config.clone()
    };
    assert!(!write_if_due(&pool, "bat_night", &off).await.expect("off"));
    assert!(summaries(&pool).await.is_empty(), "off writes nothing");

    assert!(
        write_if_due(&pool, "bat_night", &config)
            .await
            .expect("both")
    );
    assert!(
        !write_if_due(&pool, "bat_night", &config)
            .await
            .expect("again")
    );
    assert!(
        !write_for_window(&pool, JobKind::NightlySmoke, "2030-05-02", &config)
            .await
            .expect("by window")
    );
    let stored = summaries(&pool).await;
    assert_eq!(stored.len(), 1);
    assert_eq!(
        subject(&stored[0]),
        json!({"kind": "nightly_smoke", "window": "2030-05-02", "batch_id": "bat_night"})
    );
    assert_eq!(recorder.seen().len(), 1);
    insta::assert_snapshot!("completed_night", stored[0].message);
    db.close().await;
}

#[tokio::test]
async fn a_refused_week_names_the_weekly_cap() {
    let _tracing = init_test_tracing();
    let Some(db) = maverick_testdb::database(&SCHEMA).await else {
        return;
    };
    let pool = db.pool().await;
    sqlx::query(
        "insert into batches (id, kind, batch_window, status, cells_planned, projected_usd,
             refusal_reason)
         values ('bat_week', 'weekly_sweep', '2030-W18', 'skipped', 12, 612.5,
             'spend_refusal')",
    )
    .execute(&pool)
    .await
    .expect("batch");
    let recorder = Arc::new(Recorder::default());
    let config = summary_config(CAPS, Arc::clone(&recorder) as _);
    let off = NightlySummaryConfig {
        enabled: false,
        ..config.clone()
    };
    assert!(
        !write_for_window(&pool, JobKind::WeeklySweep, "2030-W18", &off)
            .await
            .expect("off")
    );
    assert!(
        !write_for_window(&pool, JobKind::WeeklySweep, "2030-W19", &config)
            .await
            .expect("no batch")
    );
    assert!(
        write_for_window(&pool, JobKind::WeeklySweep, "2030-W18", &config)
            .await
            .expect("write")
    );
    let stored = summaries(&pool).await;
    assert_eq!(stored.len(), 1);
    assert_eq!(
        subject(&stored[0]),
        json!({"kind": "weekly_sweep", "window": "2030-W18", "batch_id": "bat_week"})
    );
    insta::assert_snapshot!("refused_week", stored[0].message);
    db.close().await;
}

/// A loopback URL with the canary as the password, in the path, and in the query, on a
/// port where nothing listens (bound, read, closed).
fn unreachable_url(canary: &str) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().expect("addr").port();
    drop(listener);
    format!("http://ops:{canary}@127.0.0.1:{port}/hooks/{canary}?token={canary}")
}

/// G5: a night's chain, its summary, and the summary's failed webhook delivery log no
/// webhook URL, no signing secret, and no task prompt.
#[tokio::test]
async fn the_summary_logs_no_webhook_url_secret_or_prompt() {
    const CANARY: &str = "Y7ZJ25-SUMMARY-CANARY-8821";
    const SIGNING: &str = "whsec_y7zj25_summary_signing";
    let prompts: Vec<&str> = TASKS.iter().map(|task| task.3).collect();
    let mut secrets = vec![CANARY, SIGNING];
    secrets.extend(&prompts);
    let tracing = init_test_tracing_with_secrets(&secrets);
    let Some(db) = maverick_testdb::database(&SCHEMA).await else {
        return;
    };
    let pool = db.pool().await;
    seed_smoke(&pool).await;
    let webhook = Webhook::new(&unreachable_url(CANARY), SIGNING).expect("webhook");
    let fanout = Arc::new(
        Fanout::with_destinations(vec![Destination::Webhook(webhook)])
            .with_backoff_base(Duration::ZERO),
    );
    let worker = chain_worker(
        &pool,
        CAPS,
        Some(summary_config(CAPS, Arc::clone(&fanout) as _)),
    )
    .await;
    add(&worker, smoke("2030-03-12")).await;
    drain(&pool, &worker).await;
    fanout.wait().await;

    let stored = summaries(&pool).await;
    assert_eq!(stored.len(), 1);
    for secret in &secrets {
        assert!(!stored[0].message.contains(secret), "{secret}");
    }
    let lines = tracing.captured_json();
    assert!(
        lines
            .iter()
            .any(|line| line["msg"] == "nightly_summary written"),
        "{:#?}",
        tracing.captured_lines()
    );
    assert!(
        lines
            .iter()
            .any(|line| line["msg"] == "alert delivery failed"),
        "the summary went to the webhook: {:#?}",
        tracing.captured_lines()
    );
    let leaks: Vec<String> = tracing
        .captured_lines()
        .into_iter()
        .filter(|line| secrets.iter().any(|secret| line.contains(secret)))
        .collect();
    assert!(leaks.is_empty(), "{leaks:#?}");
    assert!(tracing.secret_violations().is_empty());
    db.close().await;
}
