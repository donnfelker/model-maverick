//! `batch_watchdog` (bead y7zj.2.4) on Postgres: a missed night alerts once, a late but
//! completed night does not alert, a stalled chain alerts `chain_incomplete` once, any
//! unstamped chain stage counts (bead y7zj.2.9), and the windows before graphile_worker
//! knew a crontab do not count.
//!
//! The schedules are the defaults: `nightly_smoke` at `0 3 * * *` and `weekly_sweep` at
//! `0 4 * * 0`, with a 6 h grace. 2030-06-09 is a Sunday (ISO week 23). At Monday
//! 2030-06-10 12:00 UTC the windows are the nights 2030-06-09 and 2030-06-10 and the week
//! 2030-W23. At Tuesday 2030-06-11 10:15 UTC they are the nights 2030-06-10 and
//! 2030-06-11: Sunday's 04:00 firing is more than 48 hours back.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use chrono::{DateTime, Utc};
use graphile_worker::WorkerUtils;
use maverick_alerts::AlertNotifier;
use maverick_config::Role;
use maverick_jobs::batch_watchdog::{BatchWatchdogConfig, WatchdogReport, run_batch_watchdog};
use maverick_jobs::{CronExpr, JobClient, JobClientConfig, JobKind, JobsError};
use maverick_store::MIGRATOR;
use maverick_store::alerts::{Alert, list_alerts_by_kind};
use maverick_store::health::GRAPHILE_WORKER_SCHEMA;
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

/// Monday: the nights 2030-06-09 and 2030-06-10, and the week 2030-W23.
const MONDAY: &str = "2030-06-10T12:00:00Z";
/// Tuesday: the nights 2030-06-10 and 2030-06-11.
const TUESDAY: &str = "2030-06-11T10:15:00Z";

fn time(text: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(text)
        .expect("time")
        .with_timezone(&Utc)
}

#[derive(Default)]
struct Counter(AtomicUsize);

impl AlertNotifier for Counter {
    fn notify(&self, _alert: &Alert) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

impl Counter {
    fn count(&self) -> usize {
        self.0.load(Ordering::SeqCst)
    }
}

fn config(counter: &Arc<Counter>) -> BatchWatchdogConfig {
    exporting(counter, false)
}

/// The config of an origin that exports a matrix bundle after each rebuild, or not.
fn exporting(counter: &Arc<Counter>, exports: bool) -> BatchWatchdogConfig {
    BatchWatchdogConfig {
        schedules: vec![
            (
                JobKind::NightlySmoke,
                CronExpr::parse("0 3 * * *").expect("nightly"),
            ),
            (
                JobKind::WeeklySweep,
                CronExpr::parse("0 4 * * 0").expect("weekly"),
            ),
        ],
        grace: Duration::from_secs(6 * 60 * 60),
        exports,
        notifier: Some(Arc::clone(counter) as Arc<dyn AlertNotifier>),
    }
}

async fn known(pool: &PgPool, identifier: &str, since: &str) {
    sqlx::query(
        "insert into graphile_worker._private_known_crontabs (identifier, known_since)
         values ($1, $2)",
    )
    .bind(identifier)
    .bind(time(since))
    .execute(pool)
    .await
    .expect("known crontab");
}

/// Both watched crontabs, known long before the windows.
///
/// graphile_worker 0.7.10 records a crontab at startup under its task identifier
/// (`cron.<kind>`), and at each firing under its id (`<kind>`). One of each here.
async fn known_long_ago(pool: &PgPool) {
    known(pool, "cron.nightly_smoke", "2030-01-01T00:00:00Z").await;
    known(pool, "weekly_sweep", "2030-01-01T00:00:00Z").await;
}

async fn seed(pool: &PgPool, id: &str, kind: &str, window: &str, status: &str, cells: i32) {
    sqlx::query(
        "insert into batches (id, kind, batch_window, status, cells_planned)
         values ($1, $2, $3, $4, $5)",
    )
    .bind(id)
    .bind(kind)
    .bind(window)
    .bind(status)
    .bind(cells)
    .execute(pool)
    .await
    .expect("batch");
}

async fn stamp(pool: &PgPool, id: &str, column: &str, at: &str) {
    let sql = match column {
        "completed_at" => "update batches set completed_at = $2 where id = $1",
        "rebuilt_at" => "update batches set rebuilt_at = $2 where id = $1",
        "regression_scanned_at" => "update batches set regression_scanned_at = $2 where id = $1",
        "calibrated_at" => "update batches set calibrated_at = $2 where id = $1",
        "drift_reported_at" => "update batches set drift_reported_at = $2 where id = $1",
        "exported_at" => "update batches set exported_at = $2 where id = $1",
        other => panic!("no stamp {other}"),
    };
    sqlx::query(sql)
        .bind(id)
        .bind(time(at))
        .execute(pool)
        .await
        .expect(column);
}

/// A completed batch whose chain finished.
async fn finished(pool: &PgPool, id: &str, kind: &str, window: &str, completed: &str) {
    seed(pool, id, kind, window, "completed", 4).await;
    stamp(pool, id, "completed_at", completed).await;
    for column in [
        "rebuilt_at",
        "regression_scanned_at",
        "calibrated_at",
        "drift_reported_at",
    ] {
        stamp(pool, id, column, completed).await;
    }
}

/// `(severity, subject, message)` of each stored alert of `kind`, oldest first.
async fn alerts(pool: &PgPool, kind: &str) -> Vec<(String, Value, String)> {
    list_alerts_by_kind(pool, kind)
        .await
        .expect("alerts")
        .into_iter()
        .map(|alert| {
            let subject = serde_json::from_str(alert.subject.get()).expect("subject");
            (alert.severity, subject, alert.message)
        })
        .collect()
}

fn report(windows: usize, nightly_missed: usize, chain_incomplete: usize) -> WatchdogReport {
    WatchdogReport {
        windows,
        nightly_missed,
        chain_incomplete,
    }
}

/// A night with no batch, a night whose batch is still running, and a Sunday week with
/// no batch each raise one critical `nightly_missed`. Overlapping runs and later runs
/// write nothing more.
#[tokio::test]
async fn a_missed_night_alerts_once() {
    let Some(db) = maverick_testdb::database(&SCHEMA).await else {
        return;
    };
    let pool = db.pool().await;
    known_long_ago(&pool).await;
    seed(
        &pool,
        "bat_run",
        "nightly_smoke",
        "2030-06-09",
        "running",
        4,
    )
    .await;
    let counter = Arc::new(Counter::default());
    let config = config(&counter);

    let (first, second) = tokio::join!(
        run_batch_watchdog(&pool, &config, time(MONDAY)),
        run_batch_watchdog(&pool, &config, time(MONDAY)),
    );
    let (first, second) = (first.expect("first"), second.expect("second"));
    assert_eq!(first.windows, 3);
    assert_eq!(second.windows, 3);
    assert_eq!(first.nightly_missed + second.nightly_missed, 3);
    assert_eq!(first.chain_incomplete + second.chain_incomplete, 0);
    assert_eq!(counter.count(), 3);

    let missed = |kind: &str, window: &str, message: &str| {
        (
            "critical".to_owned(),
            json!({"kind": kind, "window": window}),
            message.to_owned(),
        )
    };
    let mut stored = alerts(&pool, "nightly_missed").await;
    stored.sort_by_key(|alert| alert.1.to_string());
    assert_eq!(
        stored,
        vec![
            missed(
                "nightly_smoke",
                "2030-06-09",
                "nightly_smoke 2030-06-09: batch bat_run is running at 2030-06-09T09:00:00Z, \
                 the scheduled time 2030-06-09T03:00:00Z plus the grace",
            ),
            missed(
                "nightly_smoke",
                "2030-06-10",
                "nightly_smoke 2030-06-10: there is no batch at 2030-06-10T09:00:00Z, \
                 the scheduled time 2030-06-10T03:00:00Z plus the grace",
            ),
            missed(
                "weekly_sweep",
                "2030-W23",
                "weekly_sweep 2030-W23: there is no batch at 2030-06-09T10:00:00Z, \
                 the scheduled time 2030-06-09T04:00:00Z plus the grace",
            ),
        ]
    );

    // An hour later the same windows are still missed, and nothing new is written.
    let later = run_batch_watchdog(&pool, &config, time("2030-06-10T13:15:00Z"))
        .await
        .expect("later");
    assert_eq!(later, report(3, 0, 0));
    // The running batch completes late with its chain: still one alert per window.
    stamp(&pool, "bat_run", "completed_at", "2030-06-10T13:30:00Z").await;
    sqlx::query("update batches set status = 'completed' where id = 'bat_run'")
        .execute(&pool)
        .await
        .expect("complete");
    for column in [
        "rebuilt_at",
        "regression_scanned_at",
        "calibrated_at",
        "drift_reported_at",
    ] {
        stamp(&pool, "bat_run", column, "2030-06-10T13:40:00Z").await;
    }
    let after = run_batch_watchdog(&pool, &config, time("2030-06-10T14:15:00Z"))
        .await
        .expect("after");
    assert_eq!(after, report(3, 0, 0));
    assert_eq!(alerts(&pool, "nightly_missed").await.len(), 3);
    assert!(alerts(&pool, "chain_incomplete").await.is_empty());
    assert_eq!(counter.count(), 3);
    pool.close().await;
    db.close().await;
}

/// A night that completed after its deadline, before the run, does not alert, and
/// neither does a night the spend guard skipped.
#[tokio::test]
async fn a_late_but_completed_night_does_not_alert() {
    let Some(db) = maverick_testdb::database(&SCHEMA).await else {
        return;
    };
    let pool = db.pool().await;
    known_long_ago(&pool).await;
    // The deadline was 2030-06-10T09:00:00Z.
    finished(
        &pool,
        "bat_late",
        "nightly_smoke",
        "2030-06-10",
        "2030-06-10T11:00:00Z",
    )
    .await;
    seed(
        &pool,
        "bat_skip",
        "nightly_smoke",
        "2030-06-11",
        "skipped",
        4,
    )
    .await;
    let counter = Arc::new(Counter::default());

    let found = run_batch_watchdog(&pool, &config(&counter), time(TUESDAY))
        .await
        .expect("run");
    assert_eq!(found, report(2, 0, 0));
    assert!(alerts(&pool, "nightly_missed").await.is_empty());
    assert!(alerts(&pool, "chain_incomplete").await.is_empty());
    assert_eq!(counter.count(), 0);
    pool.close().await;
    db.close().await;
}

/// A completed batch whose chain stopped before `drift_report` raises one warning
/// `chain_incomplete` that names the stage stamped last. A batch with nothing to run has
/// no chain and does not alert.
#[tokio::test]
async fn a_stalled_chain_alerts_chain_incomplete_once() {
    let Some(db) = maverick_testdb::database(&SCHEMA).await else {
        return;
    };
    let pool = db.pool().await;
    known_long_ago(&pool).await;
    seed(
        &pool,
        "bat_a",
        "nightly_smoke",
        "2030-06-10",
        "completed",
        4,
    )
    .await;
    stamp(&pool, "bat_a", "completed_at", "2030-06-10T03:50:00Z").await;
    stamp(&pool, "bat_a", "rebuilt_at", "2030-06-10T04:00:00Z").await;
    stamp(&pool, "bat_a", "calibrated_at", "2030-06-10T04:02:00Z").await;
    stamp(
        &pool,
        "bat_a",
        "regression_scanned_at",
        "2030-06-10T04:05:00Z",
    )
    .await;
    // Nothing to run: completed with no chain.
    seed(
        &pool,
        "bat_e",
        "nightly_smoke",
        "2030-06-11",
        "completed",
        0,
    )
    .await;
    stamp(&pool, "bat_e", "completed_at", "2030-06-11T03:01:00Z").await;
    let counter = Arc::new(Counter::default());
    let config = config(&counter);

    let found = run_batch_watchdog(&pool, &config, time(TUESDAY))
        .await
        .expect("run");
    assert_eq!(found, report(2, 0, 1));
    assert_eq!(
        alerts(&pool, "chain_incomplete").await,
        vec![(
            "warning".to_owned(),
            json!({"kind": "nightly_smoke", "window": "2030-06-10", "last_step": "regression_scan"}),
            "nightly_smoke 2030-06-10: batch bat_a completed, but its chain is incomplete: \
             drift_report has not run by 2030-06-10T09:00:00Z (scheduled \
             2030-06-10T03:00:00Z; the last stage stamped is regression_scan)"
                .to_owned(),
        )]
    );
    assert!(alerts(&pool, "nightly_missed").await.is_empty());
    assert_eq!(counter.count(), 1);

    // A later stage moves, but the window already has its alert.
    stamp(&pool, "bat_a", "calibrated_at", "2030-06-11T10:30:00Z").await;
    let again = run_batch_watchdog(&pool, &config, time("2030-06-11T11:15:00Z"))
        .await
        .expect("again");
    assert_eq!(again, report(2, 0, 0));
    // The report runs at last: nothing to alert, and the alert stays.
    stamp(&pool, "bat_a", "drift_reported_at", "2030-06-11T11:20:00Z").await;
    let done = run_batch_watchdog(&pool, &config, time("2030-06-11T12:15:00Z"))
        .await
        .expect("done");
    assert_eq!(done, report(2, 0, 0));
    assert_eq!(alerts(&pool, "chain_incomplete").await.len(), 1);
    assert_eq!(counter.count(), 1);
    pool.close().await;
    db.close().await;
}

/// Bead y7zj.2.9: every chain stage counts, not only `drift_report`. A completed batch
/// whose `drift_report` ran but whose `regression_scan` (or `calibration_score`) did not
/// raises one `chain_incomplete` after the grace. On an origin that exports, a missing
/// `exported_at` counts too, and a fully stamped batch raises none.
#[tokio::test]
async fn any_unstamped_chain_stage_alerts_chain_incomplete() {
    let Some(db) = maverick_testdb::database(&SCHEMA).await else {
        return;
    };
    let pool = db.pool().await;
    known_long_ago(&pool).await;
    // 2030-06-10: drift_report ran, regression_scan did not.
    seed(
        &pool,
        "bat_r",
        "nightly_smoke",
        "2030-06-10",
        "completed",
        4,
    )
    .await;
    for (column, at) in [
        ("completed_at", "2030-06-10T03:50:00Z"),
        ("rebuilt_at", "2030-06-10T04:00:00Z"),
        ("calibrated_at", "2030-06-10T04:02:00Z"),
        ("drift_reported_at", "2030-06-10T04:10:00Z"),
    ] {
        stamp(&pool, "bat_r", column, at).await;
    }
    // 2030-06-11: regression_scan and drift_report ran, calibration_score did not.
    seed(
        &pool,
        "bat_c",
        "nightly_smoke",
        "2030-06-11",
        "completed",
        4,
    )
    .await;
    for (column, at) in [
        ("completed_at", "2030-06-11T03:50:00Z"),
        ("rebuilt_at", "2030-06-11T04:00:00Z"),
        ("regression_scanned_at", "2030-06-11T04:05:00Z"),
        ("drift_reported_at", "2030-06-11T04:06:00Z"),
    ] {
        stamp(&pool, "bat_c", column, at).await;
    }
    let counter = Arc::new(Counter::default());

    let found = run_batch_watchdog(&pool, &config(&counter), time(TUESDAY))
        .await
        .expect("run");
    assert_eq!(found, report(2, 0, 2));
    let stalled = |window: &str, message: &str| {
        (
            "warning".to_owned(),
            json!({"kind": "nightly_smoke", "window": window, "last_step": "drift_report"}),
            message.to_owned(),
        )
    };
    // One transaction writes both, so they share a created_at: order them by subject.
    let mut stored = alerts(&pool, "chain_incomplete").await;
    stored.sort_by_key(|alert| alert.1.to_string());
    assert_eq!(
        stored,
        vec![
            stalled(
                "2030-06-10",
                "nightly_smoke 2030-06-10: batch bat_r completed, but its chain is \
                 incomplete: regression_scan has not run by 2030-06-10T09:00:00Z (scheduled \
                 2030-06-10T03:00:00Z; the last stage stamped is drift_report)",
            ),
            stalled(
                "2030-06-11",
                "nightly_smoke 2030-06-11: batch bat_c completed, but its chain is \
                 incomplete: calibration has not run by 2030-06-11T09:00:00Z (scheduled \
                 2030-06-11T03:00:00Z; the last stage stamped is drift_report)",
            ),
        ]
    );
    assert!(alerts(&pool, "nightly_missed").await.is_empty());
    assert_eq!(counter.count(), 2);

    // An origin that exports, on Monday: the 2030-06-09 night has the four analytics
    // stamps but no export, and the 2030-W23 week has all five. 2030-06-10 has its alert.
    finished(
        &pool,
        "bat_x",
        "nightly_smoke",
        "2030-06-09",
        "2030-06-09T04:00:00Z",
    )
    .await;
    finished(
        &pool,
        "bat_w",
        "weekly_sweep",
        "2030-W23",
        "2030-06-09T05:00:00Z",
    )
    .await;
    stamp(&pool, "bat_w", "exported_at", "2030-06-09T05:01:00Z").await;
    let found = run_batch_watchdog(&pool, &exporting(&counter, true), time(MONDAY))
        .await
        .expect("exporting");
    assert_eq!(found, report(3, 0, 1));
    let exported: Vec<(Value, String)> = alerts(&pool, "chain_incomplete")
        .await
        .into_iter()
        .filter(|(_, subject, _)| subject["window"] == "2030-06-09")
        .map(|(_, subject, message)| (subject, message))
        .collect();
    assert_eq!(
        exported,
        vec![(
            json!({"kind": "nightly_smoke", "window": "2030-06-09", "last_step": "drift_report"}),
            "nightly_smoke 2030-06-09: batch bat_x completed, but its chain is incomplete: \
             export has not run by 2030-06-09T09:00:00Z (scheduled 2030-06-09T03:00:00Z; the \
             last stage stamped is drift_report)"
                .to_owned(),
        )]
    );
    assert_eq!(alerts(&pool, "chain_incomplete").await.len(), 3);
    assert_eq!(counter.count(), 3);
    pool.close().await;
    db.close().await;
}

/// A window scheduled before graphile_worker first registered the kind's cron does not
/// count, and a kind with no known crontab has no windows. The earlier of the startup
/// name (`cron.<kind>`) and the firing name (`<kind>`) counts.
#[tokio::test]
async fn windows_before_the_crontab_was_known_do_not_count() {
    let Some(db) = maverick_testdb::database(&SCHEMA).await else {
        return;
    };
    let pool = db.pool().await;
    let counter = Arc::new(Counter::default());
    let config = config(&counter);

    // A new database: no crontab is known, so nothing counts.
    let found = run_batch_watchdog(&pool, &config, time(MONDAY))
        .await
        .expect("new");
    assert_eq!(found, report(0, 0, 0));

    // The nightly cron was registered at startup on 2030-06-09 12:00, after that night's
    // firing, and first fired on 2030-06-10. The weekly one is unknown.
    known(&pool, "cron.nightly_smoke", "2030-06-09T12:00:00Z").await;
    known(&pool, "nightly_smoke", "2030-06-10T03:00:00Z").await;
    let found = run_batch_watchdog(&pool, &config, time(TUESDAY))
        .await
        .expect("known");
    assert_eq!(found, report(2, 2, 0));
    assert_eq!(alerts(&pool, "nightly_missed").await.len(), 2);
    assert_eq!(counter.count(), 2);

    // On Monday the 2030-06-09 night is from before the nightly cron, and 2030-06-10 has
    // its alert. The weekly cron is known only by its firing on Sunday 2030-06-09 04:00:
    // a window scheduled at that very time counts.
    known(&pool, "weekly_sweep", "2030-06-09T04:00:00Z").await;
    let found = run_batch_watchdog(&pool, &config, time(MONDAY))
        .await
        .expect("weekly");
    assert_eq!(found, report(2, 1, 0));
    let mut subjects: Vec<Value> = alerts(&pool, "nightly_missed")
        .await
        .into_iter()
        .map(|(_, subject, _)| subject)
        .collect();
    subjects.sort_by_key(Value::to_string);
    assert_eq!(
        subjects,
        vec![
            json!({"kind": "nightly_smoke", "window": "2030-06-10"}),
            json!({"kind": "nightly_smoke", "window": "2030-06-11"}),
            json!({"kind": "weekly_sweep", "window": "2030-W23"}),
        ]
    );
    assert_eq!(counter.count(), 3);
    pool.close().await;
    db.close().await;
}

fn load(role: &str) -> maverick_config::Config {
    let vars = [
        ("MAVERICK_ROLE", role.to_owned()),
        ("MAVERICK_DATABASE_URL", "postgres://u:p@h/db".to_owned()),
        ("MAVERICK_INTERNAL_TOKENS", "ops:s".to_owned()),
        ("MAVERICK_CAPTURE_MASTER_KEY", "ab".repeat(32)),
        ("MAVERICK_CRON_NIGHTLY", "30 2 * * *".to_owned()),
        ("MAVERICK_NIGHTLY_GRACE", "90m".to_owned()),
    ];
    maverick_config::Config::load_with(|name| {
        vars.iter()
            .find(|(k, _)| *k == name)
            .map(|(_, v)| v.clone())
    })
    .expect("config")
}

/// The origin's watchdog watches the configured nightly and weekly schedules. A replica
/// registers neither, so its config has none.
#[test]
fn the_config_takes_the_validated_schedules_of_the_role() {
    let origin = load("origin");
    assert_eq!(origin.role, Role::Origin);
    let client = JobClient::from_config(&origin).expect("origin client");
    let config = BatchWatchdogConfig::new(&client, origin.nightly_grace, true, None);
    assert_eq!(config.grace, Duration::from_secs(90 * 60));
    assert!(config.exports);
    let schedules: Vec<(JobKind, &str)> = config
        .schedules
        .iter()
        .map(|(kind, cron)| (*kind, cron.as_str()))
        .collect();
    assert_eq!(
        schedules,
        vec![
            (JobKind::NightlySmoke, "30 2 * * *"),
            (JobKind::WeeklySweep, "0 4 * * 0"),
        ]
    );
    assert!(client.config().registers(JobKind::BatchWatchdog));
    assert!(
        client
            .schedules()
            .iter()
            .any(|plan| plan.kind == JobKind::BatchWatchdog
                && plan.env_var == "MAVERICK_CRON_BATCH_WATCHDOG"
                && plan.expression.as_str() == "15 * * * *")
    );

    let replica = load("replica");
    let client = JobClient::from_config(&replica).expect("replica client");
    assert!(!client.config().registers(JobKind::BatchWatchdog));
    let config = BatchWatchdogConfig::new(&client, replica.nightly_grace, false, None);
    assert!(config.schedules.is_empty());
}

/// A schedule out of range fails at startup, like every other schedule.
#[test]
fn the_job_client_rejects_a_bad_batch_watchdog_cron() {
    let config = JobClientConfig {
        cron_batch_watchdog: "99 99 * * *".to_owned(),
        ..JobClientConfig::default()
    };
    let err = JobClient::new(config).expect_err("rejected");
    assert!(
        matches!(
            err,
            JobsError::InvalidCron {
                env_var: "MAVERICK_CRON_BATCH_WATCHDOG",
                ..
            }
        ),
        "{err:?}"
    );
}
