//! D55: the hidden `maverick batch status` and `maverick batch run` commands (gap plan
//! §3.1, bead model-maverick-y7zj.2.3) on real Postgres (testcontainers) with the
//! graphile_worker schema, plus every usage error and refusal.
//!
//! The job test enqueues a night with `batch run` (twice), runs the real worker on the
//! fake provider, and checks that the batch and its chain complete once: one queued job,
//! one batch, and a third `batch run` refused because the window is finished.

use std::io::{self, Write};
use std::path::PathBuf;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use maverick_cli::{BATCH_USAGE, MAIN_USAGE, Output, run};
use maverick_domain::graders::{GoldenAnswer, JsonSchema, KeyFacts, Registry, RuleScan};
use maverick_domain::tasks;
use maverick_jobs::worker::{self, WorkerDeps};
use maverick_jobs::{JobClient, JobKind, deterministic_batch_id};
use maverick_providers::fake::{FakeProvider, FixtureSpec};
use maverick_runner::Clients;
use maverick_store::catalog::{self, NewModelColumn};
use maverick_store::{JsonRawValue, MIGRATOR, batches, corpus};
use maverick_testdb::{Schema, database};
use serde_json::{Value, json};
use sqlx::PgPool;

static SCHEMA: LazyLock<Schema> = LazyLock::new(|| {
    Schema::sqlx(&MIGRATOR).then(Schema::custom("graphile_worker 0.13", |url| async move {
        maverick_store::migrate::migrate(&url).await?;
        Ok(())
    }))
});

/// A closed loopback port: nothing outbound can leave the test.
const CLOSED: &str = "http://127.0.0.1:9";

#[derive(Clone)]
struct Shared(Arc<Mutex<Vec<u8>>>);

impl Write for Shared {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.lock().expect("lock").extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// One CLI invocation on a blocking thread (`run` builds its own runtime).
async fn cli(args: &[&str], env: Vec<(String, String)>) -> (i32, String, String) {
    let args: Vec<String> = args.iter().map(|arg| (*arg).to_owned()).collect();
    tokio::task::spawn_blocking(move || {
        let out = Arc::new(Mutex::new(Vec::new()));
        let err = Arc::new(Mutex::new(Vec::new()));
        let lookup = |name: &str| {
            env.iter()
                .find(|(key, _)| key == name)
                .map(|(_, value)| value.clone())
        };
        let code = run(
            &args,
            &lookup,
            Output::new(Shared(out.clone())),
            Output::new(Shared(err.clone())),
        );
        let read = |buffer: &Arc<Mutex<Vec<u8>>>| {
            String::from_utf8(buffer.lock().expect("lock").clone()).expect("utf8")
        };
        (code, read(&out), read(&err))
    })
    .await
    .expect("join")
}

fn env(database_url: &str) -> Vec<(String, String)> {
    [
        ("MAVERICK_ROLE", "origin".to_owned()),
        ("MAVERICK_DATABASE_URL", database_url.to_owned()),
        ("MAVERICK_CAPTURE_MASTER_KEY", "ab".repeat(32)),
        ("MAVERICK_INTERNAL_TOKENS", "ops:s3cret".to_owned()),
        ("MAVERICK_RUNNER_REPEATS", "1".to_owned()),
        ("MAVERICK_MODELS_DEV_PRICE_URL", CLOSED.to_owned()),
    ]
    .into_iter()
    .map(|(name, value)| (name.to_owned(), value))
    .collect()
}

/// `(task identifier, job key)` of every queued job, in insertion order.
async fn queued(pool: &PgPool) -> Vec<(String, Option<String>)> {
    sqlx::query_as(
        "select tasks.identifier, jobs.key
         from graphile_worker._private_jobs as jobs
         join graphile_worker._private_tasks as tasks on tasks.id = jobs.task_id
         order by jobs.id",
    )
    .fetch_all(pool)
    .await
    .expect("jobs")
}

#[tokio::test]
async fn batch_is_hidden_and_rejects_bad_usage_before_the_config() {
    assert!(
        !MAIN_USAGE.contains("batch"),
        "Go's usage text is unchanged"
    );
    let (code, out, err) = cli(&["batch"], Vec::new()).await;
    assert_eq!((code, out.as_str(), err.as_str()), (2, "", BATCH_USAGE));
    let (code, _, err) = cli(&["batch", "rerun"], Vec::new()).await;
    assert_eq!(
        (code, err),
        (
            2,
            format!("maverick batch: unknown subcommand \"rerun\"\n\n{BATCH_USAGE}")
        )
    );

    let status = "maverick batch status: ";
    for (args, message) in [
        (
            vec!["--kind", "aggregate_rebuild"],
            "--kind must be nightly_smoke or weekly_sweep, not \"aggregate_rebuild\"",
        ),
        (
            vec!["--last", "0"],
            "--last must be an integer between 1 and 200, not \"0\"",
        ),
        (
            vec!["--last", "201"],
            "--last must be an integer between 1 and 200, not \"201\"",
        ),
        (
            vec!["--last", "-1"],
            "--last must be an integer between 1 and 200, not \"-1\"",
        ),
        (
            vec!["--last", ""],
            "--last must be an integer between 1 and 200, not \"\"",
        ),
        (vec!["extra"], "unexpected positional arguments"),
    ] {
        let mut full = vec!["batch", "status"];
        full.extend(&args);
        let (code, out, err) = cli(&full, Vec::new()).await;
        assert_eq!(
            (code, out.as_str(), err),
            (2, "", format!("{status}{message}\n")),
            "{args:?}"
        );
    }

    let run_prefix = "maverick batch run: ";
    for (args, message) in [
        (vec![], "--kind and --window are required"),
        (
            vec!["--kind", "nightly_smoke"],
            "--kind and --window are required",
        ),
        (
            vec!["--window", "2030-10-01"],
            "--kind and --window are required",
        ),
        (
            vec!["--kind", "price_sync", "--window", "2030-10-01"],
            "--kind must be nightly_smoke or weekly_sweep, not \"price_sync\"",
        ),
        (
            vec!["--kind", "weekly_sweep", "--window", "2030-W40"],
            "--window must be YYYY-MM-DD, not \"2030-W40\"",
        ),
        (
            vec!["--kind", "nightly_smoke", "--window", "2030-02-30"],
            "--window must be YYYY-MM-DD, not \"2030-02-30\"",
        ),
        (
            vec!["--kind", "nightly_smoke", "--window", "2030-1-01"],
            "--window must be YYYY-MM-DD, not \"2030-1-01\"",
        ),
        (
            vec!["--kind", "nightly_smoke", "--window", "2030-10-01", "now"],
            "unexpected positional arguments",
        ),
    ] {
        let mut full = vec!["batch", "run"];
        full.extend(&args);
        let (code, out, err) = cli(&full, Vec::new()).await;
        assert_eq!(
            (code, out.as_str(), err),
            (2, "", format!("{run_prefix}{message}\n")),
            "{args:?}"
        );
    }

    for (sub, flag) in [
        ("status", "--help"),
        ("status", "--unknown"),
        ("status", "--kind"),
        ("run", "--help"),
        ("run", "--force"),
        ("run", "--window"),
    ] {
        let (code, out, err) = cli(&["batch", sub, flag], Vec::new()).await;
        assert_eq!((code, out.as_str()), (2, ""), "{sub} {flag}");
        assert!(err.contains(&format!("Usage of batch {sub}:")), "{err}");
    }
}

/// The refusal comes before the configuration and the database: the URL is a closed port.
#[tokio::test]
async fn a_replica_refuses_batch_run_before_the_database() {
    let mut replica = env("postgres://u:p@127.0.0.1:9/none");
    replica[0].1 = "replica".to_owned();
    for extra in [None, Some("--dry-run")] {
        let mut args = vec![
            "batch",
            "run",
            "--kind",
            "nightly_smoke",
            "--window",
            "2030-10-01",
        ];
        args.extend(extra);
        let (code, out, err) = cli(&args, replica.clone()).await;
        assert_eq!(
            (code, out.as_str(), err.as_str()),
            (2, "", "batch run needs MAVERICK_ROLE=origin\n"),
            "{extra:?}"
        );
    }
}

/// A ledger row; the chain and counts stay at their defaults unless `extra` sets them.
async fn insert(pool: &PgPool, id: &str, kind: &str, window: &str, status: &str, created: &str) {
    sqlx::query(
        "insert into batches (id, kind, batch_window, status, created_at, updated_at)
         values ($1, $2, $3, $4, $5::timestamptz, $5::timestamptz)",
    )
    .bind(id)
    .bind(kind)
    .bind(window)
    .bind(status)
    .bind(created)
    .execute(pool)
    .await
    .expect("insert batch");
}

#[tokio::test]
async fn status_prints_the_ledger_newest_first() {
    let Some(db) = database(&SCHEMA).await else {
        return;
    };
    let pool = db.pool().await;
    let env = env(db.url());

    let (code, out, err) = cli(&["batch", "status"], env.clone()).await;
    assert_eq!((code, out.as_str(), err.as_str()), (0, "no batches\n", ""));
    let (code, out, err) = cli(&["batch", "status", "--json"], env.clone()).await;
    assert_eq!((code, out.as_str(), err.as_str()), (0, "[]\n", ""));

    insert(
        &pool,
        "bat_old",
        "nightly_smoke",
        "2026-12-01",
        "running",
        "2026-12-01T07:00:00Z",
    )
    .await;
    insert(
        &pool,
        "bat_full",
        "nightly_smoke",
        "2026-12-02",
        "completed",
        "2026-12-02T07:00:00Z",
    )
    .await;
    insert(
        &pool,
        "bat_refused",
        "weekly_sweep",
        "2026-W49",
        "skipped",
        "2026-12-02T09:00:00Z",
    )
    .await;
    // Another job kind's lease row is the newest row, and never shows.
    insert(
        &pool,
        "job_r",
        "aggregate_rebuild",
        "bat_full",
        "completed",
        "2026-12-03T00:00:00Z",
    )
    .await;
    sqlx::query(
        "update batches set attempt = 2, runs_ok = 110, runs_failed = 4, runs_timeout = 2,
             runs_parse_failure = 1, actual_usd = 1.1, judge_usd = 0.05, projected_usd = 1.25,
             rebuilt_at = '2026-12-02T07:40:00Z', regression_scanned_at = '2026-12-02T07:45:00Z'
         where id = 'bat_full'",
    )
    .execute(&pool)
    .await
    .expect("full");
    sqlx::query(
        "update batches set projected_usd = 250, refusal_reason = 'spend_refusal'
         where id = 'bat_refused'",
    )
    .execute(&pool)
    .await
    .expect("refused");

    let (code, out, err) = cli(&["batch", "status"], env.clone()).await;
    assert_eq!((code, err.as_str()), (0, ""), "{out}");
    assert_eq!(
        out,
        "\
WINDOW      KIND           STATUS                   ATTEMPT  OK   FAILED  TIMEOUT  PARSE_FAILURE  SPEND_USD  JUDGE_USD  PROJECTED_USD  CHAIN
2026-W49    weekly_sweep   skipped (spend_refusal)  1        0    0       0        0              0          0          250            -
2026-12-02  nightly_smoke  completed                2        110  4       2        1              1.1        0.05       1.25           rebuild,regression_scan
2026-12-01  nightly_smoke  running                  1        0    0       0        0              0          0          -              -
"
    );
    let (code, out, _) = cli(&["batch", "status", "--last", "1"], env.clone()).await;
    assert_eq!(
        (code, out.as_str()),
        (
            0,
            "\
WINDOW    KIND          STATUS                   ATTEMPT  OK  FAILED  TIMEOUT  PARSE_FAILURE  SPEND_USD  JUDGE_USD  PROJECTED_USD  CHAIN
2026-W49  weekly_sweep  skipped (spend_refusal)  1        0   0       0        0              0          0          250            -
"
        )
    );
    let (code, out, _) = cli(&["batch", "status", "--kind", "nightly_smoke"], env.clone()).await;
    assert_eq!(
        (code, out.as_str()),
        (
            0,
            "\
WINDOW      KIND           STATUS     ATTEMPT  OK   FAILED  TIMEOUT  PARSE_FAILURE  SPEND_USD  JUDGE_USD  PROJECTED_USD  CHAIN
2026-12-02  nightly_smoke  completed  2        110  4       2        1              1.1        0.05       1.25           rebuild,regression_scan
2026-12-01  nightly_smoke  running    1        0    0       0        0              0          0          -              -
"
        )
    );

    // --json: the API's objects, newest first.
    let (code, out, err) = cli(
        &[
            "batch",
            "status",
            "--kind",
            "nightly_smoke",
            "--last",
            "1",
            "--json",
        ],
        env.clone(),
    )
    .await;
    assert_eq!((code, err.as_str()), (0, ""));
    // The seeded rows never change `updated_at`, so it is still the creation time.
    assert_eq!(
        out,
        concat!(
            r#"[{"id":"bat_full","kind":"nightly_smoke","window":"2026-12-02","status":"completed","attempt":2,"#,
            r#""created_at":"2026-12-02T07:00:00Z","started_at":null,"completed_at":null,"updated_at":"2026-12-02T07:00:00Z","#,
            r#""lease":{"owner":null,"expires_at":null,"heartbeat_at":null},"#,
            r#""cells":{"planned":0,"skipped":0},"runs":{"ok":110,"failed":4,"timeout":2,"parse_failure":1},"#,
            r#""spend":{"projected_usd":1.25,"actual_usd":1.1,"judge_usd":0.05},"refusal_reason":null,"#,
            r#""chain":{"rebuilt_at":"2026-12-02T07:40:00Z","regression_scanned_at":"2026-12-02T07:45:00Z","calibrated_at":null,"drift_reported_at":null,"exported_at":null}}]"#,
            "\n"
        )
    );
    let (code, out, _) = cli(&["batch", "status", "--json"], env.clone()).await;
    assert_eq!(code, 0);
    let ids: Vec<String> = serde_json::from_str::<Vec<Value>>(&out)
        .expect("json array")
        .iter()
        .map(|batch| batch["id"].as_str().expect("id").to_owned())
        .collect();
    assert_eq!(ids, ["bat_refused", "bat_full", "bat_old"]);
    pool.close().await;
    db.close().await;
}

#[tokio::test]
async fn run_refuses_a_finished_window_and_enqueues_nothing() {
    let Some(db) = database(&SCHEMA).await else {
        return;
    };
    let pool = db.pool().await;
    let env = env(db.url());
    let nightly = deterministic_batch_id(JobKind::NightlySmoke, "2030-10-01");
    let weekly = deterministic_batch_id(JobKind::WeeklySweep, "2030-W40");
    insert(
        &pool,
        &nightly,
        "nightly_smoke",
        "2030-10-01",
        "completed",
        "2030-10-01T07:00:00Z",
    )
    .await;
    insert(
        &pool,
        &weekly,
        "weekly_sweep",
        "2030-W40",
        "skipped",
        "2030-10-01T09:00:00Z",
    )
    .await;
    sqlx::query("update batches set refusal_reason = 'spend_refusal' where kind = 'weekly_sweep'")
        .execute(&pool)
        .await
        .expect("refusal");

    for extra in [None, Some("--dry-run")] {
        let mut args = vec![
            "batch",
            "run",
            "--kind",
            "nightly_smoke",
            "--window",
            "2030-10-01",
        ];
        args.extend(extra);
        let (code, out, err) = cli(&args, env.clone()).await;
        assert_eq!(
            (code, out.as_str(), err),
            (
                2,
                "",
                format!(
                    "maverick batch run: nightly_smoke 2030-10-01 already finished as completed (batch {nightly}); a finished window does not run again\n"
                )
            ),
            "{extra:?}"
        );
    }
    // Any night of the ISO week names the weekly batch: 2030-10-03 is in 2030-W40.
    let (code, out, err) = cli(
        &[
            "batch",
            "run",
            "--kind",
            "weekly_sweep",
            "--window",
            "2030-10-03",
        ],
        env.clone(),
    )
    .await;
    assert_eq!(
        (code, out.as_str(), err),
        (
            2,
            "",
            format!(
                "maverick batch run: weekly_sweep 2030-W40 already finished as skipped (spend_refusal) (batch {weekly}); a finished window does not run again\n"
            )
        )
    );
    assert_eq!(queued(&pool).await, Vec::new(), "nothing was enqueued");
    pool.close().await;
    db.close().await;
}

const GOOD_MODEL: &str = "claude-batch-cli";
const NIGHT: &str = "2030-10-01";

fn corpus_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../parity/fixtures/api/testdata/e2e_corpus")
}

/// The column's correct answer per task (as in `tests/e2e.rs`).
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

fn raw(text: &str) -> Box<JsonRawValue> {
    JsonRawValue::from_string(text.to_owned()).expect("json")
}

#[tokio::test]
async fn batch_run_completes_the_night_and_its_chain_once() {
    let Some(db) = database(&SCHEMA).await else {
        return;
    };
    let pool = db.pool().await;
    let env = env(db.url());

    let loaded = tasks::load(&corpus_dir()).expect("the mini-corpus loads");
    corpus::store_corpus(&pool, "batch-cli", "batch cli", &loaded)
        .await
        .expect("store");
    corpus::activate_corpus(&pool, "batch-cli")
        .await
        .expect("activate");
    catalog::create_model_column(
        &pool,
        &NewModelColumn {
            id: "col_good",
            provider: "anthropic",
            model_id: GOOD_MODEL,
            endpoint: "direct",
            settings: &raw("{}"),
            status: "active",
            pricing: &raw(r#"{"input_per_mtok": 3.0, "output_per_mtok": 15.0}"#),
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

    // --dry-run prints the spend preview and enqueues nothing.
    let run_args = ["batch", "run", "--kind", "nightly_smoke", "--window", NIGHT];
    let mut dry = run_args.to_vec();
    dry.push("--dry-run");
    let (code, out, err) = cli(&dry, env.clone()).await;
    assert_eq!((code, err.as_str()), (0, ""), "{out}");
    assert!(
        out.starts_with("nightly_smoke for 2030-10-01: corpus batch-cli, 1 repeats\n"),
        "{out}"
    );
    assert!(out.contains("allow: the batch would run"), "{out}");
    assert_eq!(queued(&pool).await, Vec::new());

    // Twice in a row: one queued job under the cron trigger's key.
    let batch_id = deterministic_batch_id(JobKind::NightlySmoke, NIGHT);
    let enqueued = format!(
        "enqueued nightly_smoke 2030-10-01: job key nightly_smoke:2030-10-01, batch {batch_id}\n"
    );
    for _ in 0..2 {
        let (code, out, err) = cli(&run_args, env.clone()).await;
        assert_eq!(
            (code, out.as_str(), err.as_str()),
            (0, enqueued.as_str(), "")
        );
    }
    assert_eq!(
        queued(&pool).await,
        [(
            "nightly_smoke".to_owned(),
            Some("nightly_smoke:2030-10-01".to_owned())
        )]
    );

    // The real worker on the fake provider: the column answers every task correctly.
    let mut specs = Vec::new();
    for task in corpus::list_active_tasks_by_corpus_version(&pool, "batch-cli")
        .await
        .expect("tasks")
    {
        let attachments = tasks::parse_attachments(task.attachments.get()).expect("attachments");
        specs.push(
            serde_json::from_value::<FixtureSpec>(json!({
                "model": GOOD_MODEL,
                "prompt": tasks::prompt_text(&task.prompt, &attachments),
                "output": good_output(&task.id),
                "tokens_in": 400,
                "tokens_out": 60,
            }))
            .expect("fixture"),
        );
    }
    let fake = Arc::new(FakeProvider::from_fixtures(&specs).expect("fake"));
    let mut registry = Registry::new();
    registry.must_register(Arc::new(GoldenAnswer));
    registry.must_register(Arc::new(KeyFacts));
    registry.must_register(Arc::new(RuleScan));
    registry.must_register(Arc::new(JsonSchema));
    let config = maverick_config::Config::load_with(|name| {
        env.iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.clone())
    })
    .expect("config");
    assert_eq!(config.models_dev_price_url, CLOSED);
    assert!(
        config.models_dev_price_map.is_empty(),
        "price_sync is a no-op"
    );
    let client = JobClient::from_config(&config).expect("job client");
    let deps = WorkerDeps {
        clients: Clients::new().with("anthropic", fake as _),
        graders: Arc::new(registry),
        notifier: None,
        price_source: None,
        model_listers: Vec::new(),
    };
    let running =
        worker::start(worker::worker_options(&client, &config, deps).pg_pool(pool.clone()))
            .await
            .expect("worker");

    let deadline = Instant::now() + Duration::from_secs(120);
    let batch = loop {
        let batch = batches::get_batch_by_id(&pool, &batch_id).await.ok();
        if let Some(batch) = &batch
            && batch.rebuilt_at.is_some()
            && batch.regression_scanned_at.is_some()
            && batch.calibrated_at.is_some()
        {
            break batch.clone();
        }
        assert!(
            Instant::now() < deadline,
            "the night and its chain did not finish: {batch:?}"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    };
    running.stop(Duration::from_secs(30)).await.expect("stop");

    // One batch: 3 smoke tasks x 1 column x 1 repeat, all answered correctly.
    assert_eq!(batch.status, "completed");
    assert_eq!(batch.attempt, 1);
    assert_eq!(
        (
            batch.runs_ok,
            batch.runs_failed,
            batch.runs_timeout,
            batch.runs_parse_failure
        ),
        (3, 0, 0, 0)
    );
    let nightly: i64 =
        sqlx::query_scalar("select count(*) from batches where kind = 'nightly_smoke'")
            .fetch_one(&pool)
            .await
            .expect("count");
    assert_eq!(nightly, 1, "running it twice made one batch");

    // The window is finished now, so a third run is refused.
    let (code, out, err) = cli(&run_args, env.clone()).await;
    assert_eq!(
        (code, out.as_str(), err),
        (
            2,
            "",
            format!(
                "maverick batch run: nightly_smoke 2030-10-01 already finished as completed (batch {batch_id}); a finished window does not run again\n"
            )
        )
    );
    let (code, out, _) = cli(&["batch", "status", "--last", "1"], env.clone()).await;
    assert_eq!(code, 0);
    assert!(
        out.lines().nth(1).is_some_and(|row| row
            .starts_with("2030-10-01  nightly_smoke  completed")
            && row.ends_with("rebuild,regression_scan,calibration")),
        "{out}"
    );
    pool.close().await;
    db.close().await;
}
