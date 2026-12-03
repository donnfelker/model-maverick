//! The batch metrics through the engine's real OTLP pipeline (bead y7zj.2.6; spec §14.3;
//! D19; G5).
//!
//! The engine's `Otel` points at the mock collector and installs the global meter
//! provider, as `maverick serve` does. A fake night then runs through the whole job chain
//! on graphile_worker: `nightly_smoke`, `aggregate_rebuild`, `regression_scan`,
//! `calibration_score`, and `drift_report`. The pipeline flushes at shutdown, and the
//! exported OTLP protobuf is decoded with the exporter's own message types.
//!
//! The five `maverick.batch.*` metrics are there, each with exactly its attribute keys,
//! all from the allowlist (`kind`, `status`, `capability`, `component`), and no task
//! prompt appears anywhere in the export.
//!
//! One test per binary: the meter provider is process-wide.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use graphile_worker::{Worker, WorkerOptions, WorkerUtils};
use maverick_acceptance::Collector;
use maverick_cli::otel::Otel;
use maverick_domain::drift::DriftConfig;
use maverick_domain::graders::{GoldenAnswer, Registry};
use maverick_domain::spend::SpendCaps;
use maverick_jobs::batch::{BatchConfig, NightlySmokeJob};
use maverick_jobs::drift_report::{DriftReportConfig, DriftReportJob};
use maverick_jobs::predictions::{CalibrationConfig, CalibrationScoreJob};
use maverick_jobs::rebuild::{AggregateRebuildJob, RebuildConfig};
use maverick_jobs::regression_scan::{RegressionScanConfig, RegressionScanJob};
use maverick_jobs::{BatchLeaseConfig, BatchLeaseManager, JobArgs, NightlySmokeArgs};
use maverick_providers::fake::{FakeProvider, FixtureSpec};
use maverick_runner::{Clients, RunnerConfig};
use maverick_store::catalog::{self, NewModelColumn};
use maverick_store::corpus::{self, TaskUpsert};
use maverick_store::health::GRAPHILE_WORKER_SCHEMA;
use maverick_store::{JsonRawValue, MIGRATOR};
use maverick_testdb::Schema;
use opentelemetry_proto::tonic::collector::metrics::v1::ExportMetricsServiceRequest;
use opentelemetry_proto::tonic::common::v1::KeyValue;
use opentelemetry_proto::tonic::common::v1::any_value::Value as AnyValue;
use opentelemetry_proto::tonic::metrics::v1::metric::Data;
use prost::Message;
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

const NIGHT: &str = "2031-04-07";
const MODEL: &str = "claude-otel-night";
/// Synthetic smoke tasks (not corpus text): (id, tier, prompt, answer).
const TASKS: [(&str, i16, &str, &str); 2] = [
    (
        "task_otel_1",
        1,
        "What is six times seven? Answer with a number.",
        "42",
    ),
    (
        "task_otel_2",
        2,
        "How many days are in a week? Answer with a number.",
        "7",
    ),
];

/// The attribute keys a batch metric may carry (D19).
const ALLOWED: [&str; 4] = ["kind", "status", "capability", "component"];

fn json(text: &str) -> Box<JsonRawValue> {
    JsonRawValue::from_string(text.to_owned()).expect("json")
}

async fn seed(pool: &PgPool) {
    corpus::upsert_corpus_version(pool, "corpus-otel", "otel night", 2, true)
        .await
        .expect("version");
    let tags: Vec<String> = Vec::new();
    for (id, tier, prompt, answer) in TASKS {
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
                difficulty_knobs: &json("{}"),
                prompt,
                attachments: &json("[]"),
                temperature: 0.0,
                max_tokens: 200,
                grader_specs: &json(&graders),
                dimension_weights: &json(r#"{"answer_correctness":1.0}"#),
                pass_threshold: 0.7,
                smoke_member: true,
                corpus_version: "corpus-otel",
                active: true,
            },
        )
        .await
        .expect("task");
    }
    catalog::create_model_column(
        pool,
        &NewModelColumn {
            id: "col_otel",
            provider: "anthropic",
            model_id: MODEL,
            endpoint: "direct",
            settings: &json("{}"),
            status: "active",
            pricing: &json(r#"{"input_per_mtok": 3.0, "output_per_mtok": 15.0}"#),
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

fn lease() -> BatchLeaseManager {
    BatchLeaseManager::new(BatchLeaseConfig {
        lease_ttl: Duration::from_secs(600),
        heartbeat_interval: Duration::from_secs(200),
        owner_stale_after: Duration::from_secs(60),
        graphile_schema: GRAPHILE_WORKER_SCHEMA.to_string(),
    })
}

async fn chain_worker(pool: &PgPool) -> Worker {
    let specs: Vec<FixtureSpec> = TASKS
        .iter()
        .map(|(_, _, prompt, answer)| {
            serde_json::from_value(serde_json::json!({
                "model": MODEL, "prompt": prompt, "output": answer,
                "tokens_in": 100, "tokens_out": 10
            }))
            .expect("fixture")
        })
        .collect();
    let fake = Arc::new(FakeProvider::from_fixtures(&specs).expect("fake"));
    let mut graders = Registry::new();
    graders.must_register(Arc::new(GoldenAnswer));
    WorkerOptions::default()
        .concurrency(1)
        .schema(GRAPHILE_WORKER_SCHEMA)
        .pg_pool(pool.clone())
        .add_extension(BatchConfig {
            repeats: 2,
            caps: SpendCaps::default(),
            lease: lease(),
            runner: RunnerConfig {
                timeout: Duration::from_secs(30),
                ..RunnerConfig::default()
            },
            clients: Clients::new().with("anthropic", fake),
            graders: Arc::new(graders),
            notifier: None,
        })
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
        .define_job::<DriftReportJob>()
        .init()
        .await
        .expect("worker")
}

async fn queued(pool: &PgPool) -> i64 {
    sqlx::query_scalar("select count(*) from graphile_worker._private_jobs")
        .fetch_one(pool)
        .await
        .expect("queued")
}

fn text(attribute: &KeyValue) -> String {
    match attribute
        .value
        .as_ref()
        .and_then(|value| value.value.as_ref())
    {
        Some(AnyValue::StringValue(text)) => text.clone(),
        other => format!("{other:?}"),
    }
}

/// Every exported metric's attributes over all its data points: name -> key -> values.
type Exported = BTreeMap<String, BTreeMap<String, BTreeSet<String>>>;

fn decode(exports: &[(String, Vec<u8>)]) -> Exported {
    let mut out = Exported::new();
    for (_, body) in exports.iter().filter(|(path, _)| path == "/v1/metrics") {
        let request = ExportMetricsServiceRequest::decode(body.as_slice()).expect("OTLP metrics");
        for resource in request.resource_metrics {
            for scope in resource.scope_metrics {
                for metric in scope.metrics {
                    let attributes: Vec<&[KeyValue]> = match &metric.data {
                        Some(Data::Gauge(gauge)) => gauge
                            .data_points
                            .iter()
                            .map(|p| p.attributes.as_slice())
                            .collect(),
                        Some(Data::Sum(sum)) => sum
                            .data_points
                            .iter()
                            .map(|p| p.attributes.as_slice())
                            .collect(),
                        Some(Data::Histogram(histogram)) => histogram
                            .data_points
                            .iter()
                            .map(|p| p.attributes.as_slice())
                            .collect(),
                        Some(Data::ExponentialHistogram(histogram)) => histogram
                            .data_points
                            .iter()
                            .map(|p| p.attributes.as_slice())
                            .collect(),
                        Some(Data::Summary(summary)) => summary
                            .data_points
                            .iter()
                            .map(|p| p.attributes.as_slice())
                            .collect(),
                        None => Vec::new(),
                    };
                    let entry = out.entry(metric.name.clone()).or_default();
                    for point in attributes {
                        for attribute in point {
                            entry
                                .entry(attribute.key.clone())
                                .or_default()
                                .insert(text(attribute));
                        }
                    }
                }
            }
        }
    }
    out
}

fn set(values: &[&str]) -> BTreeSet<String> {
    values.iter().map(|value| (*value).to_owned()).collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_fake_night_exports_the_batch_metrics_with_allowlisted_attributes() {
    let collector = Collector::start().await;
    let otel = Arc::new(Otel::init_with(&collector.url, "maverick").expect("engine otel"));
    let Some(db) = maverick_testdb::database(&SCHEMA).await else {
        return;
    };
    let pool = db.pool().await;
    seed(&pool).await;

    let worker = chain_worker(&pool).await;
    let args = NightlySmokeArgs {
        night: NIGHT.to_owned(),
    };
    let spec = JobArgs::NightlySmoke(args.clone())
        .job_spec()
        .expect("spec");
    worker
        .create_utils()
        .add_job(NightlySmokeJob(args), spec)
        .await
        .expect("enqueue");
    let mut drained = false;
    for _ in 0..12 {
        worker.run_once().await.expect("run");
        if queued(&pool).await == 0 {
            drained = true;
            break;
        }
    }
    assert!(drained, "{} jobs still queued", queued(&pool).await);
    let stamped: (bool, bool) = sqlx::query_as(
        "select completed_at is not null, drift_reported_at is not null from batches
         where kind = 'nightly_smoke'",
    )
    .fetch_one(&pool)
    .await
    .expect("batch");
    assert_eq!(stamped, (true, true), "the chain finished");

    let flushing = Arc::clone(&otel);
    tokio::task::spawn_blocking(move || flushing.shutdown())
        .await
        .expect("otel shutdown");
    let received = collector.received();
    let exported = decode(&received);

    // Each metric's attribute keys, sorted.
    let expected: [(&str, &[&str]); 5] = [
        ("maverick.batch.duration_seconds", &["kind", "status"]),
        ("maverick.batch.runs", &["kind", "status"]),
        ("maverick.batch.cells_skipped", &["kind"]),
        ("maverick.batch.spend_usd", &["component", "kind"]),
        ("maverick.batch.chain_lag_seconds", &["kind"]),
    ];
    for (name, keys) in expected {
        let attributes = exported
            .get(name)
            .unwrap_or_else(|| panic!("{name} was not exported: {:?}", exported.keys()));
        let found: Vec<&str> = attributes.keys().map(String::as_str).collect();
        assert_eq!(found, keys, "{name} attribute keys");
        assert_eq!(attributes["kind"], set(&["nightly_smoke"]), "{name} kind");
    }
    assert_eq!(
        exported["maverick.batch.duration_seconds"]["status"],
        set(&["completed"])
    );
    assert_eq!(
        exported["maverick.batch.runs"]["status"],
        set(&["ok", "parse_failure", "provider_error", "timeout"])
    );
    assert_eq!(
        exported["maverick.batch.spend_usd"]["component"],
        set(&["judge", "runs"])
    );

    // D19: no batch metric carries a key outside the allowlist.
    for (name, attributes) in &exported {
        if !name.starts_with("maverick.batch.") {
            continue;
        }
        for key in attributes.keys() {
            assert!(ALLOWED.contains(&key.as_str()), "{name} carries {key}");
        }
    }
    // G5: no task prompt reaches any export.
    for (_, _, prompt, _) in TASKS {
        for (path, body) in &received {
            assert!(
                !body
                    .windows(prompt.len())
                    .any(|window| window == prompt.as_bytes()),
                "a prompt reached {path}"
            );
        }
    }
    pool.close().await;
    db.close().await;
}
