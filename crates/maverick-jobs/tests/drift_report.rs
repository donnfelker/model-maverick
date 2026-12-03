//! `drift_report` (bead y7zj.3.6) on Postgres: the origin chain's night, reruns, an
//! empty night, a replica import, and the committed format fixture bundle.
//!
//! The history is hand-built so every expected value is exact: the EWMAs are binary
//! fractions and the variance is 1/256, so sigma is 0.0625 and each z is a whole ratio.
//! Night 2 (2030-06-11) of the `coding` tier 2 cell group:
//!
//! | column | quality n1 -> n2 | delta | z | rank n1 -> n2 |
//! |---|---|---|---|---|
//! | col_a | 0.75 -> 0.5 (and 0.5 on 2030-05-22) | -0.25 | -4 | 0 -> 2 |
//! | col_b | 0.625 -> 0.875 | +0.25 | 4 | 1 -> 0 (leader) |
//! | col_c | 0.5 -> 0.5 | 0 | 0 | 2 -> 3 (leaves the top 3) |
//! | col_d | 0.25 -> 0.625 | +0.375 | 6 | 3 -> 1 (enters the top 3) |
//!
//! col_a's `delta_30d` is 0.5 - mean(0.5, 0.75) = -0.125, while its `delta_7d` sees only
//! night 1 (-0.25). col_a's p50 latency goes 1000 -> 1250 ms with sigma 50 under the 10%
//! floor of 100, so z = 2.5 and the change is a degradation (lower is better). col_c's
//! pass rate has an unmeasured night 1 and col_d's ambiguity has no night 1, so neither
//! has a delta. In `writing` tier 1, col_a's previous quality night is 2030-05-02, 40
//! nights back: the delta uses it (0.5 -> 0.75, z 4), with no 7 or 30 night baseline.

use std::collections::BTreeMap;
use std::sync::LazyLock;
use std::time::Duration;

use chrono::{NaiveDate, TimeZone, Utc};
use graphile_worker::{TaskHandler, WorkerOptions, WorkerUtils};
use maverick_bundle::{Manifest, SchemaRange, trust::test_keys};
use maverick_domain::drift::DriftConfig;
use maverick_jobs::drift_report::{
    DriftReportArgs, DriftReportConfig, DriftReportJob, DriftReportOutcome, DriftReportOutput,
    drift_report, enqueue_after_import,
};
use maverick_jobs::{BatchLeaseConfig, BatchLeaseManager, JobKind};
use maverick_store::catalog::{self, NewModelColumn};
use maverick_store::drift::{self, DeltaPageQuery, NightSummary, RankChangePageQuery};
use maverick_store::health::GRAPHILE_WORKER_SCHEMA;
use maverick_store::matrix_import::{self, ImportOutcome};
use maverick_store::{JsonRawValue, MIGRATOR};
use maverick_testdb::Schema;
use serde_json::{Value, json};
use sqlx::PgPool;
use sqlx::postgres::PgPoolOptions;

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

const NIGHT_0: &str = "2030-05-22";
const NIGHT_1: &str = "2030-06-10";
const NIGHT_2: &str = "2030-06-11";
const OLD: &str = "2030-05-02";
/// 1/256: sigma 0.0625.
const VAR: f32 = 0.003_906_25;

fn day(s: &str) -> NaiveDate {
    s.parse().expect("date")
}

fn json_raw(text: &str) -> Box<JsonRawValue> {
    JsonRawValue::from_string(text.to_owned()).expect("json")
}

fn lease() -> BatchLeaseManager {
    BatchLeaseManager::new(BatchLeaseConfig {
        lease_ttl: Duration::from_secs(600),
        heartbeat_interval: Duration::from_secs(200),
        owner_stale_after: Duration::from_secs(60),
        graphile_schema: GRAPHILE_WORKER_SCHEMA.to_owned(),
    })
}

fn config() -> DriftReportConfig {
    DriftReportConfig {
        drift: DriftConfig::default(),
        lease: lease(),
    }
}

/// The args of a report chained after the rebuild of `batch`.
///
/// Every test uses its own batch ids and worker ids. The lease manager keeps the leases
/// that live handlers hold in a registry shared by the whole process, keyed by worker id
/// and batch id, so two tests that claim the same pair at once would see each other's
/// lease even though each test has its own database.
fn origin(night: &str, batch: &str) -> DriftReportArgs {
    DriftReportArgs {
        night: night.to_owned(),
        batch_id: Some(batch.to_owned()),
    }
}

async fn seed_column(pool: &PgPool, id: &str) {
    catalog::create_model_column(
        pool,
        &NewModelColumn {
            id,
            provider: "anthropic",
            model_id: &format!("model-{id}"),
            endpoint: "direct",
            settings: &json_raw("{}"),
            status: "active",
            pricing: &json_raw("{}"),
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

/// One aggregate row of matrix version `v1`.
#[allow(clippy::too_many_arguments)]
async fn aggregate(
    pool: &PgPool,
    column: &str,
    capability: &str,
    tier: i16,
    dimension: &str,
    as_of: &str,
    ewma: f32,
    variance: f32,
    measured: bool,
) {
    sqlx::query(
        "insert into aggregates (model_column_id, capability, difficulty_tier, dimension,
             ewma, variance, n, measured, matrix_version, as_of)
         values ($1, $2, $3, $4, $5, $6, 5, $7, 'v1', $8)",
    )
    .bind(column)
    .bind(capability)
    .bind(tier)
    .bind(dimension)
    .bind(ewma)
    .bind(variance)
    .bind(measured)
    .bind(day(as_of))
    .execute(pool)
    .await
    .expect("aggregate");
}

/// The history in the module doc.
async fn seed_history(pool: &PgPool) {
    for column in ["col_a", "col_b", "col_c", "col_d"] {
        seed_column(pool, column).await;
    }
    let quality = |column, as_of, ewma| (column, "coding", 2, "quality", as_of, ewma, VAR, true);
    let rows = [
        quality("col_a", NIGHT_0, 0.5),
        quality("col_a", NIGHT_1, 0.75),
        quality("col_a", NIGHT_2, 0.5),
        quality("col_b", NIGHT_1, 0.625),
        quality("col_b", NIGHT_2, 0.875),
        quality("col_c", NIGHT_1, 0.5),
        quality("col_c", NIGHT_2, 0.5),
        quality("col_d", NIGHT_1, 0.25),
        quality("col_d", NIGHT_2, 0.625),
        (
            "col_a",
            "coding",
            2,
            "latency_p50_ms",
            NIGHT_1,
            1000.0,
            2500.0,
            true,
        ),
        (
            "col_a",
            "coding",
            2,
            "latency_p50_ms",
            NIGHT_2,
            1250.0,
            2500.0,
            true,
        ),
        // Folded on night 1 only: not part of night 2.
        ("col_b", "coding", 2, "pass_rate", NIGHT_1, 0.5, VAR, true),
        // An unmeasured previous night: no delta (G10).
        ("col_c", "coding", 2, "pass_rate", NIGHT_1, 0.5, VAR, false),
        ("col_c", "coding", 2, "pass_rate", NIGHT_2, 0.75, VAR, true),
        // No previous night: no delta.
        ("col_d", "coding", 2, "ambiguity", NIGHT_2, 0.125, VAR, true),
        // The previous night is 40 nights back.
        ("col_a", "writing", 1, "quality", OLD, 0.5, VAR, true),
        ("col_a", "writing", 1, "quality", NIGHT_2, 0.75, VAR, true),
    ];
    for (column, capability, tier, dimension, as_of, ewma, variance, measured) in rows {
        aggregate(
            pool, column, capability, tier, dimension, as_of, ewma, variance, measured,
        )
        .await;
    }
}

/// A completed benchmark batch row to stamp. (kind, window) is unique, so the window is
/// the id.
async fn seed_batch(pool: &PgPool, id: &str, kind: &str) {
    sqlx::query(
        "insert into batches (id, kind, batch_window, status) values ($1, $2, $1, 'completed')",
    )
    .bind(id)
    .bind(kind)
    .execute(pool)
    .await
    .expect("batch");
}

type DeltaRow = (
    String,
    String,
    i16,
    String,
    f32,
    f32,
    f32,
    Option<f32>,
    Option<f32>,
    f32,
    String,
    bool,
);

#[allow(clippy::too_many_arguments)]
fn delta(
    column: &str,
    capability: &str,
    tier: i16,
    dimension: &str,
    prev: f32,
    curr: f32,
    delta_prev: f32,
    baselines: (Option<f32>, Option<f32>),
    z: f32,
    direction: &str,
    significant: bool,
) -> DeltaRow {
    (
        column.to_owned(),
        capability.to_owned(),
        tier,
        dimension.to_owned(),
        prev,
        curr,
        delta_prev,
        baselines.0,
        baselines.1,
        z,
        direction.to_owned(),
        significant,
    )
}

/// Night 2's deltas in list order: |z| descending, then capability, tier, column, and
/// dimension.
fn night_2_deltas() -> Vec<DeltaRow> {
    vec![
        delta(
            "col_d",
            "coding",
            2,
            "quality",
            0.25,
            0.625,
            0.375,
            (Some(0.375), Some(0.375)),
            6.0,
            "improved",
            true,
        ),
        delta(
            "col_a",
            "coding",
            2,
            "quality",
            0.75,
            0.5,
            -0.25,
            (Some(-0.25), Some(-0.125)),
            -4.0,
            "degraded",
            true,
        ),
        delta(
            "col_b",
            "coding",
            2,
            "quality",
            0.625,
            0.875,
            0.25,
            (Some(0.25), Some(0.25)),
            4.0,
            "improved",
            true,
        ),
        delta(
            "col_a",
            "writing",
            1,
            "quality",
            0.5,
            0.75,
            0.25,
            (None, None),
            4.0,
            "improved",
            true,
        ),
        delta(
            "col_a",
            "coding",
            2,
            "latency_p50_ms",
            1000.0,
            1250.0,
            250.0,
            (Some(250.0), Some(250.0)),
            2.5,
            "degraded",
            true,
        ),
        delta(
            "col_c",
            "coding",
            2,
            "quality",
            0.5,
            0.5,
            0.0,
            (Some(0.0), Some(0.0)),
            0.0,
            "none",
            false,
        ),
    ]
}

type RankRow = (
    String,
    i16,
    String,
    String,
    Option<i32>,
    Option<i32>,
    Option<String>,
);

fn rank_row(
    capability: &str,
    tier: i16,
    kind: &str,
    column: &str,
    from: Option<i32>,
    to: Option<i32>,
    other: Option<&str>,
) -> RankRow {
    (
        capability.to_owned(),
        tier,
        kind.to_owned(),
        column.to_owned(),
        from,
        to,
        other.map(str::to_owned),
    )
}

/// Night 2's coding tier 2 events: col_b takes the lead from col_a, col_d enters the top
/// 3, and col_c leaves it. col_a moves 0 -> 2 inside the top 3: no event.
fn night_2_coding_ranks() -> Vec<RankRow> {
    vec![
        rank_row(
            "coding",
            2,
            "leader_changed",
            "col_b",
            Some(1),
            Some(0),
            Some("col_a"),
        ),
        rank_row("coding", 2, "rank_moved", "col_c", Some(2), Some(3), None),
        rank_row("coding", 2, "rank_moved", "col_d", Some(3), Some(1), None),
    ]
}

async fn deltas(pool: &PgPool, night: &str) -> Vec<(DeltaRow, Option<String>, String)> {
    drift::list_deltas(
        pool,
        &DeltaPageQuery {
            night: Some(day(night)),
            page_limit: 100,
            ..DeltaPageQuery::default()
        },
    )
    .await
    .expect("deltas")
    .into_iter()
    .map(|d| {
        (
            delta(
                &d.model_column_id,
                &d.capability,
                d.difficulty_tier,
                &d.dimension,
                d.prev,
                d.curr,
                d.delta_prev,
                (d.delta_7d, d.delta_30d),
                d.z,
                &d.direction,
                d.significant,
            ),
            d.batch_id,
            d.matrix_version,
        )
    })
    .collect()
}

async fn ranks(pool: &PgPool, night: &str) -> Vec<RankRow> {
    drift::list_rank_changes(
        pool,
        &RankChangePageQuery {
            night: Some(day(night)),
            page_limit: 100,
            ..RankChangePageQuery::default()
        },
    )
    .await
    .expect("rank changes")
    .into_iter()
    .map(|r| {
        assert_eq!(r.matrix_version, "v1");
        (
            r.capability,
            r.difficulty_tier,
            r.kind,
            r.model_column_id,
            r.from_rank,
            r.to_rank,
            r.other_column_id,
        )
    })
    .collect()
}

async fn stamped(pool: &PgPool, batch: &str) -> bool {
    sqlx::query_scalar("select drift_reported_at is not null from batches where id = $1")
        .bind(batch)
        .fetch_one(pool)
        .await
        .expect("batch row")
}

/// The night recorded on a stamped batch (bead y7zj.3.7), as `YYYY-MM-DD`.
async fn batch_night(pool: &PgPool, batch: &str) -> Option<String> {
    drift::batch_night(pool, batch)
        .await
        .expect("batch night")
        .map(|night| night.to_string())
}

fn with_batch(rows: Vec<DeltaRow>, batch: Option<&str>) -> Vec<(DeltaRow, Option<String>, String)> {
    rows.into_iter()
        .map(|row| (row, batch.map(str::to_owned), "v1".to_owned()))
        .collect()
}

async fn enqueued(pool: &PgPool) -> Vec<(String, Value, Option<String>)> {
    sqlx::query_as::<_, (String, sqlx::types::Json<Value>, Option<String>)>(
        "select tasks.identifier, jobs.payload, jobs.key
         from graphile_worker._private_jobs as jobs
         join graphile_worker._private_tasks as tasks on tasks.id = jobs.task_id
         order by jobs.id",
    )
    .fetch_all(pool)
    .await
    .expect("jobs")
    .into_iter()
    .map(|(task, payload, key)| (task, payload.0, key))
    .collect()
}

#[tokio::test]
async fn an_origin_night_writes_the_hand_computed_rows_and_stamps_its_batch() {
    let Some(db) = maverick_testdb::database(&SCHEMA).await else {
        return;
    };
    let pool = db.pool().await;
    seed_history(&pool).await;
    seed_batch(&pool, "bat_2", "nightly_smoke").await;

    let outcome = drift_report(&pool, &origin(NIGHT_2, "bat_2"), &config(), "origin-1")
        .await
        .expect("report");
    assert_eq!(
        outcome,
        DriftReportOutcome::Reported(DriftReportOutput {
            night: NIGHT_2.to_owned(),
            batch_id: Some("bat_2".to_owned()),
            deltas: 6,
            significant: 5,
            rank_changes: 3,
        })
    );
    assert_eq!(
        deltas(&pool, NIGHT_2).await,
        with_batch(night_2_deltas(), Some("bat_2"))
    );
    assert_eq!(ranks(&pool, NIGHT_2).await, night_2_coding_ranks());
    // writing tier 1: col_a leads at the end of night 1 (its 40-night-old row) and of
    // night 2, so there is no event.
    assert_eq!(
        drift::night_summary(&pool, day(NIGHT_2))
            .await
            .expect("summary"),
        NightSummary {
            deltas: 6,
            significant_improved: 3,
            significant_degraded: 2,
            leader_changes: 1,
            rank_moves: 2,
        }
    );
    // Night 1 has no rows: only night 2 was reported.
    assert!(deltas(&pool, NIGHT_1).await.is_empty());
    assert!(stamped(&pool, "bat_2").await);
    assert_eq!(batch_night(&pool, "bat_2").await.as_deref(), Some(NIGHT_2));
    let lease_status: String = sqlx::query_scalar(
        "select status from batches where kind = 'drift_report' and batch_window = 'bat_2'",
    )
    .fetch_one(&pool)
    .await
    .expect("lease row");
    assert_eq!(lease_status, "completed");
    db.close().await;
}

/// Idempotent: a redelivery is a no-op, Sunday's second batch recomputes the same night
/// to the same rows, and a changed aggregate replaces the night rather than adding to it.
#[tokio::test]
async fn reruns_replace_the_night_and_a_finished_batch_is_a_no_op() {
    let Some(db) = maverick_testdb::database(&SCHEMA).await else {
        return;
    };
    let pool = db.pool().await;
    seed_history(&pool).await;
    seed_batch(&pool, "bat_r", "nightly_smoke").await;
    seed_batch(&pool, "bat_rw", "weekly_sweep").await;
    seed_batch(&pool, "bat_rx", "weekly_sweep").await;

    drift_report(&pool, &origin(NIGHT_2, "bat_r"), &config(), "rerun-1")
        .await
        .expect("first");
    assert_eq!(
        drift_report(&pool, &origin(NIGHT_2, "bat_r"), &config(), "rerun-2")
            .await
            .expect("redelivery"),
        DriftReportOutcome::AlreadyFinished
    );
    assert_eq!(
        deltas(&pool, NIGHT_2).await,
        with_batch(night_2_deltas(), Some("bat_r"))
    );

    // The weekly batch of the same night: the same rows, now under its batch id.
    let outcome = drift_report(&pool, &origin(NIGHT_2, "bat_rw"), &config(), "rerun-1")
        .await
        .expect("weekly");
    assert!(matches!(outcome, DriftReportOutcome::Reported(ref o) if o.deltas == 6));
    assert_eq!(
        deltas(&pool, NIGHT_2).await,
        with_batch(night_2_deltas(), Some("bat_rw"))
    );
    assert_eq!(ranks(&pool, NIGHT_2).await, night_2_coding_ranks());
    assert!(stamped(&pool, "bat_r").await && stamped(&pool, "bat_rw").await);
    // Both Sunday batches record the night, though the weekly window is a week.
    for batch in ["bat_r", "bat_rw"] {
        assert_eq!(batch_night(&pool, batch).await.as_deref(), Some(NIGHT_2));
    }

    // col_c rises to 0.75: its delta is +0.25 (z 4), and the ranking is b, c, d, a. col_a
    // leaves the top 3, col_d enters it, and col_c moves inside it (no event).
    sqlx::query(
        "update aggregates set ewma = 0.75 where model_column_id = 'col_c'
           and capability = 'coding' and dimension = 'quality' and as_of = $1",
    )
    .bind(day(NIGHT_2))
    .execute(&pool)
    .await
    .expect("update");
    drift_report(&pool, &origin(NIGHT_2, "bat_rx"), &config(), "rerun-1")
        .await
        .expect("changed");
    // |z| 4 ties order by capability, tier, then column: coding col_c before writing.
    let mut expected = night_2_deltas();
    expected.pop();
    expected.insert(
        3,
        delta(
            "col_c",
            "coding",
            2,
            "quality",
            0.5,
            0.75,
            0.25,
            (Some(0.25), Some(0.25)),
            4.0,
            "improved",
            true,
        ),
    );
    assert_eq!(
        deltas(&pool, NIGHT_2).await,
        with_batch(expected, Some("bat_rx"))
    );
    assert_eq!(
        ranks(&pool, NIGHT_2).await,
        vec![
            rank_row(
                "coding",
                2,
                "leader_changed",
                "col_b",
                Some(1),
                Some(0),
                Some("col_a")
            ),
            rank_row("coding", 2, "rank_moved", "col_a", Some(0), Some(3), None),
            rank_row("coding", 2, "rank_moved", "col_d", Some(3), Some(2), None),
        ]
    );
    db.close().await;
}

/// A batch whose rebuild folded nothing still completes and stamps.
#[tokio::test]
async fn an_empty_night_completes_with_no_rows() {
    let Some(db) = maverick_testdb::database(&SCHEMA).await else {
        return;
    };
    let pool = db.pool().await;
    seed_history(&pool).await;
    seed_batch(&pool, "bat_e", "nightly_smoke").await;
    let outcome = drift_report(&pool, &origin("2030-07-01", "bat_e"), &config(), "empty-1")
        .await
        .expect("report");
    assert_eq!(
        outcome,
        DriftReportOutcome::Reported(DriftReportOutput {
            night: "2030-07-01".to_owned(),
            batch_id: Some("bat_e".to_owned()),
            ..DriftReportOutput::default()
        })
    );
    assert!(stamped(&pool, "bat_e").await);
    assert_eq!(
        batch_night(&pool, "bat_e").await.as_deref(),
        Some("2030-07-01")
    );
    assert!(deltas(&pool, NIGHT_2).await.is_empty());
    db.close().await;
}

/// A replica imports the origin's night-2 bundle (its 30 nights, so not the 40-night-old
/// writing row), and the import enqueues the report for that night with no batch. The
/// worker runs it: the coding rows match the origin's with no batch, writing tier 1 has
/// no delta (its previous night is not in the bundle), and col_a becomes its first leader
/// and enters its top 3. A second enqueue is a no-op.
#[tokio::test]
async fn a_replica_import_enqueues_a_report_that_writes_the_night_without_a_batch() {
    let Some(origin_db) = maverick_testdb::database(&SCHEMA).await else {
        return;
    };
    let origin_pool = origin_db.pool().await;
    seed_history(&origin_pool).await;
    let matrix = {
        let mut conn = origin_pool.acquire().await.expect("conn");
        maverick_store::matrix::public_matrix(&mut conn, "v1", day(NIGHT_2))
            .await
            .expect("matrix")
    };
    origin_pool.close().await;
    origin_db.close().await;
    let bytes = maverick_bundle::build(
        Manifest {
            format: maverick_bundle::FORMAT.into(),
            matrix_version: "v1".into(),
            published_at: Utc.with_ymd_and_hms(2030, 6, 11, 4, 0, 0).unwrap(),
            origin_release: "test".into(),
            schema: SchemaRange {
                min: 11,
                max: i64::MAX,
            },
            files: BTreeMap::new(),
        },
        &matrix,
        &test_keys::signing(&[test_keys::CURRENT]),
    )
    .expect("bundle");
    let schema = MIGRATOR.iter().map(|m| m.version).max().expect("schema");
    let bundle = maverick_bundle::verify(&bytes, &test_keys::trust(&[test_keys::CURRENT]), schema)
        .expect("verified");

    let Some(db) = maverick_testdb::database(&SCHEMA).await else {
        return;
    };
    let pool = db.pool().await;
    assert_eq!(
        matrix_import::import(&pool, &bundle, false)
            .await
            .expect("import"),
        ImportOutcome::Imported
    );
    assert_eq!(
        enqueue_after_import(&pool).await.expect("enqueue"),
        Some(day(NIGHT_2))
    );
    assert_eq!(
        enqueued(&pool).await,
        vec![(
            "drift_report".to_owned(),
            json!({ "night": NIGHT_2 }),
            Some(JobKind::DriftReport.job_key(NIGHT_2)),
        )]
    );
    assert_eq!(DriftReportJob::IDENTIFIER, JobKind::DriftReport.as_str());
    let worker = WorkerOptions::default()
        .concurrency(1)
        .schema(GRAPHILE_WORKER_SCHEMA)
        .pg_pool(pool.clone())
        .add_extension(config())
        .define_job::<DriftReportJob>()
        .init()
        .await
        .expect("worker");
    worker.run_once().await.expect("run once");
    assert!(enqueued(&pool).await.is_empty(), "the job completed");

    let mut expected = night_2_deltas();
    expected.remove(3);
    assert_eq!(deltas(&pool, NIGHT_2).await, with_batch(expected, None));
    // writing tier 1's first measured night: col_a is the first leader and enters the top 3.
    let mut expected_ranks = night_2_coding_ranks();
    expected_ranks.extend([
        rank_row("writing", 1, "leader_changed", "col_a", None, Some(0), None),
        rank_row("writing", 1, "rank_moved", "col_a", None, Some(0), None),
    ]);
    assert_eq!(ranks(&pool, NIGHT_2).await, expected_ranks);

    // The next hourly pull finds the bundle active and enqueues again: the night's lease
    // is finished, so the rows stay.
    assert_eq!(
        enqueue_after_import(&pool).await.expect("again"),
        Some(day(NIGHT_2))
    );
    assert_eq!(
        drift_report(
            &pool,
            &DriftReportArgs {
                night: NIGHT_2.to_owned(),
                batch_id: None,
            },
            &config(),
            "replica-2",
        )
        .await
        .expect("again"),
        DriftReportOutcome::AlreadyFinished
    );
    assert_eq!(deltas(&pool, NIGHT_2).await.len(), 5);
    drop(worker);
    pool.close().await;
    db.close().await;
}

/// The sealed e2e run's path on the committed mmbundle1 format fixture: one night
/// (2026-10-23) of two columns, published the next morning. The import enqueues that
/// night, and the report completes with no delta (no previous night) and the first
/// ranking: col_fixture_a (0.91) leads, and both columns enter the top 3.
#[tokio::test]
async fn the_format_fixture_bundle_reports_its_first_ranking() {
    let Some(db) = maverick_testdb::database(&SCHEMA).await else {
        return;
    };
    let pool = db.pool().await;
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../maverick-bundle/tests/data/mmbundle1/current-and-standby.tar"
    );
    let bytes = std::fs::read(path).expect("fixture");
    let schema = MIGRATOR.iter().map(|m| m.version).max().expect("schema");
    let bundle = maverick_bundle::verify(
        &bytes,
        &test_keys::trust(&[test_keys::CURRENT, test_keys::STANDBY]),
        schema,
    )
    .expect("verified");
    assert_eq!(
        matrix_import::import(&pool, &bundle, false)
            .await
            .expect("import"),
        ImportOutcome::Imported
    );
    let night = enqueue_after_import(&pool)
        .await
        .expect("enqueue")
        .expect("a night");
    assert_eq!(night, day("2026-10-23"));
    let outcome = drift_report(
        &pool,
        &DriftReportArgs {
            night: "2026-10-23".to_owned(),
            batch_id: None,
        },
        &config(),
        "fixture-1",
    )
    .await
    .expect("report");
    assert_eq!(
        outcome,
        DriftReportOutcome::Reported(DriftReportOutput {
            night: "2026-10-23".to_owned(),
            batch_id: None,
            deltas: 0,
            significant: 0,
            rank_changes: 3,
        })
    );
    type FixtureRank = (String, String, Option<i32>, Option<i32>, String);
    let rows: Vec<FixtureRank> = drift::list_rank_changes(
        &pool,
        &RankChangePageQuery {
            night: Some(night),
            page_limit: 100,
            ..RankChangePageQuery::default()
        },
    )
    .await
    .expect("rank changes")
    .into_iter()
    .map(|r| {
        (
            r.kind,
            r.model_column_id,
            r.from_rank,
            r.to_rank,
            r.matrix_version,
        )
    })
    .collect();
    let row = |kind: &str, column: &str, to| {
        (
            kind.to_owned(),
            column.to_owned(),
            None,
            Some(to),
            "fixture-v1".to_owned(),
        )
    };
    assert_eq!(
        rows,
        vec![
            row("leader_changed", "col_fixture_a", 0),
            row("rank_moved", "col_fixture_a", 0),
            row("rank_moved", "col_fixture_b", 1),
        ]
    );
    pool.close().await;
    db.close().await;
}
