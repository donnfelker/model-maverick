//! The additive migrations on top of the baseline (D37, spec v1 §3).
//!
//! The catalog after all migrations, minus the catalog after the baseline alone, must be
//! exactly the objects listed here. The baseline itself is proven equal to the Go schema
//! in `schema_parity.rs`. Nothing is dropped or renamed except the widened outcomes CHECK.

use std::collections::BTreeSet;
use std::sync::LazyLock;

use maverick_store::{BASELINE_VERSION, MIGRATOR};
use maverick_testdb::{Schema, TestDatabase};
use sqlx::postgres::{PgPool, PgPoolOptions};
use sqlx::{Connection, PgConnection};

static ALL: LazyLock<Schema> = LazyLock::new(|| Schema::sqlx(&MIGRATOR));

static BASELINE: LazyLock<Schema> = LazyLock::new(|| {
    let baseline = MIGRATOR
        .iter()
        .find(|migration| migration.version == BASELINE_VERSION)
        .expect("the baseline migration is embedded");
    let key = format!("maverick-store baseline {:?}", baseline.checksum);
    Schema::custom(key, |url| async move {
        let pool = PgPoolOptions::new()
            .max_connections(1)
            .connect(&url)
            .await?;
        MIGRATOR.run_to(BASELINE_VERSION, &pool).await?;
        pool.close().await;
        Ok(())
    })
});

/// Catalog entries that the additive migrations create.
const ADDED: &[&str] = &[
    // 0002_batches.sql
    "table batches",
    "column batches.id text not null",
    "column batches.kind text not null",
    "column batches.batch_window text not null",
    "column batches.status text not null default 'running'::text",
    "column batches.lease_owner text null",
    "column batches.lease_expires_at timestamp with time zone null",
    "column batches.heartbeat_at timestamp with time zone null",
    "column batches.attempt integer not null default 1",
    "column batches.completed_at timestamp with time zone null",
    "column batches.created_at timestamp with time zone not null default now()",
    "column batches.updated_at timestamp with time zone not null default now()",
    "constraint batches.batches_pkey PRIMARY KEY (id)",
    "constraint batches.batches_kind_batch_window_key UNIQUE (kind, batch_window)",
    "constraint batches.batches_status_check CHECK ((status = ANY (ARRAY['running'::text, \
     'completed'::text, 'skipped'::text])))",
    "index batches_pkey CREATE UNIQUE INDEX batches_pkey ON public.batches USING btree (id)",
    "index batches_kind_batch_window_key CREATE UNIQUE INDEX batches_kind_batch_window_key \
     ON public.batches USING btree (kind, batch_window)",
    // 0013_batch_ledger.sql
    "column batches.started_at timestamp with time zone null",
    "column batches.cells_planned integer not null default 0",
    "column batches.cells_skipped integer not null default 0",
    "column batches.runs_ok integer not null default 0",
    "column batches.runs_failed integer not null default 0",
    "column batches.runs_timeout integer not null default 0",
    "column batches.runs_parse_failure integer not null default 0",
    "column batches.projected_usd numeric(12,6) null",
    "column batches.actual_usd numeric(12,6) not null default 0",
    "column batches.judge_usd numeric(12,6) not null default 0",
    "column batches.refusal_reason text null",
    "column batches.rebuilt_at timestamp with time zone null",
    "column batches.regression_scanned_at timestamp with time zone null",
    "column batches.calibrated_at timestamp with time zone null",
    "column batches.drift_reported_at timestamp with time zone null",
    "column batches.exported_at timestamp with time zone null",
    // 0003_model_columns_retention.sql
    "column model_columns.retention_mode text not null default 'unknown'::text",
    "column model_columns.retention_verified_at timestamp with time zone null",
    "column model_columns.retention_valid_until timestamp with time zone null",
    "column model_columns.retention_source text null",
    "column model_columns.execution_alias_retention jsonb not null default '{}'::jsonb",
    "constraint model_columns.model_columns_retention_mode_check CHECK ((retention_mode = \
     ANY (ARRAY['unknown'::text, 'standard'::text, 'zero'::text])))",
    // 0004_model_columns_param_constraints.sql
    "column model_columns.param_constraints jsonb not null default '{}'::jsonb",
    // 0005_debug_captures_capture_key_version.sql
    "column debug_captures.capture_key_version integer not null",
    // 0006_outcomes_completed_unchecked.sql (the widened set; the old one is in REMOVED)
    "constraint outcomes.outcomes_outcome_check CHECK ((outcome = ANY (ARRAY['success'::text, \
     'parse_failure'::text, 'quality_insufficient'::text, 'latency_exceeded'::text, \
     'provider_error'::text, 'completed_unchecked'::text, 'other'::text])))",
    // 0007_tenants_classification_quota_override.sql
    "column tenants.classification_quota_override integer null",
    // 0008_classifier_usage.sql
    "table classifier_usage",
    "column classifier_usage.usage_date date not null",
    "column classifier_usage.tenant_id text not null",
    "column classifier_usage.calls integer not null default 0",
    "column classifier_usage.spend_usd numeric(12,6) not null default 0",
    "column classifier_usage.updated_at timestamp with time zone not null default now()",
    "constraint classifier_usage.classifier_usage_pkey PRIMARY KEY (usage_date, tenant_id)",
    "constraint classifier_usage.classifier_usage_tenant_id_fkey FOREIGN KEY (tenant_id) \
     REFERENCES tenants(id)",
    "index classifier_usage_pkey CREATE UNIQUE INDEX classifier_usage_pkey ON \
     public.classifier_usage USING btree (usage_date, tenant_id)",
    // 0009_tenant_constraints_telemetry_opt_out.sql
    "column tenant_constraints.telemetry_opt_out boolean not null default false",
    // 0010_conversation_affinity.sql (D44)
    "table conversation_affinity",
    "column conversation_affinity.tenant_id text not null",
    "column conversation_affinity.affinity_hash text not null",
    "column conversation_affinity.column_id text not null",
    "column conversation_affinity.recommendation_id text not null",
    "column conversation_affinity.last_used_at timestamp with time zone not null",
    "column conversation_affinity.expires_at timestamp with time zone not null",
    "constraint conversation_affinity.conversation_affinity_pkey PRIMARY KEY (tenant_id, \
     affinity_hash)",
    "constraint conversation_affinity.conversation_affinity_tenant_id_fkey FOREIGN KEY \
     (tenant_id) REFERENCES tenants(id)",
    "constraint conversation_affinity.conversation_affinity_column_id_fkey FOREIGN KEY \
     (column_id) REFERENCES model_columns(id)",
    "index conversation_affinity_pkey CREATE UNIQUE INDEX conversation_affinity_pkey ON \
     public.conversation_affinity USING btree (tenant_id, affinity_hash)",
    "index conversation_affinity_expires_at CREATE INDEX conversation_affinity_expires_at ON \
     public.conversation_affinity USING btree (expires_at)",
    "column tenant_constraints.affinity_cost_aware boolean not null default false",
    "column recommendations.affinity jsonb null",
    // 0011_matrix_imports.sql (D49)
    "table matrix_imports",
    "column matrix_imports.manifest_sha256 bytea not null",
    "column matrix_imports.format text not null",
    "column matrix_imports.matrix_version text not null",
    "column matrix_imports.published_at timestamp with time zone not null",
    "column matrix_imports.origin_release text not null",
    "column matrix_imports.signing_kids text[] not null",
    "column matrix_imports.active boolean not null default false",
    "column matrix_imports.created_at timestamp with time zone not null default now()",
    "constraint matrix_imports.matrix_imports_pkey PRIMARY KEY (manifest_sha256)",
    "index matrix_imports_pkey CREATE UNIQUE INDEX matrix_imports_pkey ON \
     public.matrix_imports USING btree (manifest_sha256)",
    "index matrix_imports_one_active CREATE UNIQUE INDEX matrix_imports_one_active ON \
     public.matrix_imports USING btree (active) WHERE active",
    // 0012_upgrades.sql (D50)
    "table upgrades",
    "column upgrades.id text not null",
    "column upgrades.from_release text null",
    "column upgrades.to_release text not null",
    "column upgrades.operator text not null",
    "column upgrades.migrations text[] not null default '{}'::text[]",
    "column upgrades.started_at timestamp with time zone not null",
    "column upgrades.finished_at timestamp with time zone null",
    "column upgrades.verify_failed text null",
    "column upgrades.created_at timestamp with time zone not null default now()",
    "constraint upgrades.upgrades_pkey PRIMARY KEY (id)",
    "index upgrades_pkey CREATE UNIQUE INDEX upgrades_pkey ON public.upgrades USING btree (id)",
    "table serve_heartbeats",
    "column serve_heartbeats.process_id text not null",
    "column serve_heartbeats.release text not null",
    "column serve_heartbeats.host_label text not null",
    "column serve_heartbeats.last_seen_at timestamp with time zone not null",
    "column serve_heartbeats.created_at timestamp with time zone not null default now()",
    "constraint serve_heartbeats.serve_heartbeats_pkey PRIMARY KEY (process_id)",
    "index serve_heartbeats_pkey CREATE UNIQUE INDEX serve_heartbeats_pkey ON \
     public.serve_heartbeats USING btree (process_id)",
    // 0014_api_key_scope.sql (D53)
    "column api_keys.scope text not null default 'full'::text",
    "constraint api_keys.api_keys_scope_check CHECK ((scope = ANY (ARRAY['full'::text, \
     'read'::text])))",
    // 0016_drift.sql (bead y7zj.3.5)
    "table drift_deltas",
    "column drift_deltas.as_of date not null",
    "column drift_deltas.model_column_id text not null",
    "column drift_deltas.capability text not null",
    "column drift_deltas.difficulty_tier smallint not null",
    "column drift_deltas.dimension text not null",
    "column drift_deltas.prev real not null",
    "column drift_deltas.curr real not null",
    "column drift_deltas.delta_prev real not null",
    "column drift_deltas.delta_7d real null",
    "column drift_deltas.delta_30d real null",
    "column drift_deltas.z real not null",
    "column drift_deltas.direction text not null",
    "column drift_deltas.significant boolean not null",
    "column drift_deltas.batch_id text null",
    "column drift_deltas.matrix_version text not null",
    "column drift_deltas.created_at timestamp with time zone not null default now()",
    "constraint drift_deltas.drift_deltas_direction_check CHECK ((direction = ANY \
     (ARRAY['improved'::text, 'degraded'::text, 'none'::text])))",
    "constraint drift_deltas.drift_deltas_model_column_id_fkey FOREIGN KEY (model_column_id) \
     REFERENCES model_columns(id)",
    "constraint drift_deltas.drift_deltas_pkey PRIMARY KEY (model_column_id, capability, \
     difficulty_tier, dimension, as_of)",
    "index drift_deltas_pkey CREATE UNIQUE INDEX drift_deltas_pkey ON public.drift_deltas \
     USING btree (model_column_id, capability, difficulty_tier, dimension, as_of)",
    "index drift_deltas_as_of_significant CREATE INDEX drift_deltas_as_of_significant ON \
     public.drift_deltas USING btree (as_of DESC, significant)",
    "table drift_rank_changes",
    "column drift_rank_changes.as_of date not null",
    "column drift_rank_changes.capability text not null",
    "column drift_rank_changes.difficulty_tier smallint not null",
    "column drift_rank_changes.kind text not null",
    "column drift_rank_changes.model_column_id text not null",
    "column drift_rank_changes.from_rank integer null",
    "column drift_rank_changes.to_rank integer null",
    "column drift_rank_changes.other_column_id text null",
    "column drift_rank_changes.matrix_version text not null",
    "column drift_rank_changes.created_at timestamp with time zone not null default now()",
    "constraint drift_rank_changes.drift_rank_changes_kind_check CHECK ((kind = ANY \
     (ARRAY['leader_changed'::text, 'rank_moved'::text])))",
    "constraint drift_rank_changes.drift_rank_changes_model_column_id_fkey FOREIGN KEY \
     (model_column_id) REFERENCES model_columns(id)",
    "constraint drift_rank_changes.drift_rank_changes_other_column_id_fkey FOREIGN KEY \
     (other_column_id) REFERENCES model_columns(id)",
    "constraint drift_rank_changes.drift_rank_changes_pkey PRIMARY KEY (as_of, capability, \
     difficulty_tier, kind, model_column_id)",
    "index drift_rank_changes_pkey CREATE UNIQUE INDEX drift_rank_changes_pkey ON \
     public.drift_rank_changes USING btree (as_of, capability, difficulty_tier, kind, \
     model_column_id)",
    "index drift_rank_changes_as_of_capability CREATE INDEX \
     drift_rank_changes_as_of_capability ON public.drift_rank_changes USING btree (as_of \
     DESC, capability)",
    // 0017_batch_drift_night.sql (bead y7zj.3.7)
    "column batches.drift_night date null",
    // 0018_tenant_limits.sql (spec v1.1 §4.2, D57)
    "column tenants.rpm_override integer null",
    "column tenants.retention_days_override integer null",
];

/// Catalog entries that the additive migrations replace.
const REMOVED: &[&str] = &[
    "constraint outcomes.outcomes_outcome_check CHECK ((outcome = ANY (ARRAY['success'::text, \
     'parse_failure'::text, 'quality_insufficient'::text, 'latency_exceeded'::text, \
     'provider_error'::text, 'other'::text])))",
];

/// Every table, column, constraint, and index in schema `public`, one line each.
async fn catalog(conn: &mut PgConnection) -> BTreeSet<String> {
    let tables: Vec<(String,)> = sqlx::query_as(
        "SELECT c.relname::text FROM pg_class c \
         JOIN pg_namespace n ON n.oid = c.relnamespace \
         WHERE n.nspname = 'public' AND c.relkind = 'r'",
    )
    .fetch_all(&mut *conn)
    .await
    .expect("tables");
    let columns: Vec<(String, String, String, bool, Option<String>)> = sqlx::query_as(
        "SELECT c.relname::text, a.attname::text, format_type(a.atttypid, a.atttypmod), \
                a.attnotnull, pg_get_expr(d.adbin, d.adrelid) \
         FROM pg_attribute a \
         JOIN pg_class c ON c.oid = a.attrelid \
         JOIN pg_namespace n ON n.oid = c.relnamespace \
         LEFT JOIN pg_attrdef d ON d.adrelid = a.attrelid AND d.adnum = a.attnum \
         WHERE n.nspname = 'public' AND c.relkind = 'r' AND a.attnum > 0 \
           AND NOT a.attisdropped",
    )
    .fetch_all(&mut *conn)
    .await
    .expect("columns");
    let constraints: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT c.relname::text, k.conname::text, pg_get_constraintdef(k.oid) \
         FROM pg_constraint k \
         JOIN pg_class c ON c.oid = k.conrelid \
         JOIN pg_namespace n ON n.oid = c.relnamespace \
         WHERE n.nspname = 'public'",
    )
    .fetch_all(&mut *conn)
    .await
    .expect("constraints");
    let indexes: Vec<(String, String)> = sqlx::query_as(
        "SELECT indexname::text, indexdef FROM pg_indexes WHERE schemaname = 'public'",
    )
    .fetch_all(&mut *conn)
    .await
    .expect("indexes");

    let mut lines = BTreeSet::new();
    lines.extend(tables.into_iter().map(|(table,)| format!("table {table}")));
    lines.extend(
        columns
            .into_iter()
            .map(|(table, column, kind, not_null, default)| {
                let null = if not_null { "not null" } else { "null" };
                match default {
                    Some(default) => {
                        format!("column {table}.{column} {kind} {null} default {default}")
                    }
                    None => format!("column {table}.{column} {kind} {null}"),
                }
            }),
    );
    lines.extend(
        constraints
            .into_iter()
            .map(|(table, name, def)| format!("constraint {table}.{name} {def}")),
    );
    lines.extend(
        indexes
            .into_iter()
            .map(|(name, def)| format!("index {name} {def}")),
    );
    lines.retain(|line| !line.contains("_sqlx_migrations"));
    lines
}

async fn catalog_of(db: &TestDatabase) -> BTreeSet<String> {
    let mut conn = db.connect().await;
    let lines = catalog(&mut conn).await;
    conn.close().await.expect("close");
    lines
}

/// Prints each expected and actual entry that disagree.
fn assert_same(label: &str, actual: &BTreeSet<String>, expected: &BTreeSet<String>) {
    let missing: Vec<&String> = expected.difference(actual).collect();
    let unexpected: Vec<&String> = actual.difference(expected).collect();
    assert!(
        missing.is_empty() && unexpected.is_empty(),
        "{label}\n\nexpected but missing ({}):\n{}\n\npresent but not expected ({}):\n{}",
        missing.len(),
        missing
            .iter()
            .map(|s| s.as_str())
            .collect::<Vec<_>>()
            .join("\n"),
        unexpected.len(),
        unexpected
            .iter()
            .map(|s| s.as_str())
            .collect::<Vec<_>>()
            .join("\n"),
    );
}

// parity: store.TestMigrationsUpDownUpClean
// D37: migrations are up only. This test and the next replace the Go up/down/up test.
#[tokio::test]
async fn the_additive_migrations_add_exactly_the_spec_objects() {
    let Some(baseline) = maverick_testdb::database(&BASELINE).await else {
        return;
    };
    let full = maverick_testdb::database(&ALL)
        .await
        .expect("server already running");
    let before = catalog_of(&baseline).await;
    let after = catalog_of(&full).await;
    baseline.close().await;
    full.close().await;

    let added: BTreeSet<String> = after.difference(&before).cloned().collect();
    let removed: BTreeSet<String> = before.difference(&after).cloned().collect();
    let expected_added = ADDED.iter().map(|s| (*s).to_owned()).collect();
    let expected_removed = REMOVED.iter().map(|s| (*s).to_owned()).collect();
    assert_same("objects added after the baseline", &added, &expected_added);
    assert_same(
        "objects removed after the baseline",
        &removed,
        &expected_removed,
    );

    let tables = after
        .iter()
        .filter(|line| line.starts_with("table "))
        .count();
    assert_eq!(
        tables, 28,
        "20 Go tables plus batches, classifier_usage, conversation_affinity, matrix_imports \
         (D49), upgrades, and serve_heartbeats (D50), drift_deltas and drift_rank_changes"
    );
}

async fn history(pool: &PgPool) -> Vec<(i64, Vec<u8>)> {
    sqlx::query_as("SELECT version, checksum FROM _sqlx_migrations ORDER BY version")
        .fetch_all(pool)
        .await
        .expect("migration history")
}

// parity: store.TestMigrationsUpDownUpClean (D37, second half)
#[tokio::test]
async fn a_second_run_applies_nothing_and_changes_nothing() {
    let Some(db) = maverick_testdb::database(&ALL).await else {
        return;
    };
    let pool = db.pool().await;
    let applied = history(&pool).await;
    assert_eq!(applied.len(), MIGRATOR.iter().count());
    let before = catalog_of(&db).await;

    MIGRATOR.run(&pool).await.expect("second run");

    assert_eq!(history(&pool).await, applied);
    assert_same(
        "catalog after a second run",
        &catalog_of(&db).await,
        &before,
    );
    pool.close().await;
    db.close().await;
}

/// Seeds a tenant, an API key, and a recommendation, and returns the recommendation id.
async fn seed_recommendation(conn: &mut PgConnection) -> String {
    sqlx::raw_sql(
        "INSERT INTO tenants (id, name, prompt_hmac_key) VALUES ('ten_1', 'Acme', '\\x00');
         INSERT INTO api_keys (id, tenant_id, key_hash, last4) VALUES ('key_1', 'ten_1', '\\x01', 'abcd');
         INSERT INTO recommendations (id, tenant_id, api_key_id, request, classification, \
             candidates, response, matrix_version)
           VALUES ('rec_1', 'ten_1', 'key_1', '{}', '{}', '[]', '{}', '2026-07-01');",
    )
    .execute(&mut *conn)
    .await
    .expect("seed");
    "rec_1".to_owned()
}

fn sqlstate(err: &sqlx::Error) -> Option<String> {
    err.as_database_error()
        .and_then(|db| db.code())
        .map(|code| code.into_owned())
}

#[tokio::test]
async fn outcomes_accept_completed_unchecked_and_still_reject_unknown_values() {
    let Some(db) = maverick_testdb::database(&ALL).await else {
        return;
    };
    let mut conn = db.connect().await;
    let rec = seed_recommendation(&mut conn).await;
    let insert = "INSERT INTO outcomes (id, recommendation_id, model_used, outcome) \
                  VALUES ($1, $2, 'col_1', $3)";

    sqlx::query(insert)
        .bind("out_1")
        .bind(&rec)
        .bind("completed_unchecked")
        .execute(&mut conn)
        .await
        .expect("completed_unchecked is allowed (D16)");
    let endpoint: String =
        sqlx::query_scalar("SELECT endpoint_used FROM outcomes WHERE id = 'out_1'")
            .fetch_one(&mut conn)
            .await
            .expect("read back");
    assert_eq!(endpoint, "direct");

    let err = sqlx::query(insert)
        .bind("out_2")
        .bind(&rec)
        .bind("completed")
        .execute(&mut conn)
        .await
        .expect_err("an unknown outcome is rejected");
    assert_eq!(sqlstate(&err).as_deref(), Some("23514"), "{err}");

    conn.close().await.expect("close");
    db.close().await;
}

#[tokio::test]
async fn batches_reject_a_second_row_for_the_same_kind_and_window() {
    let Some(db) = maverick_testdb::database(&ALL).await else {
        return;
    };
    let mut conn = db.connect().await;
    let insert = "INSERT INTO batches (id, kind, batch_window) VALUES ($1, $2, $3)";
    sqlx::query(insert)
        .bind("bat_1")
        .bind("nightly_smoke")
        .bind("2026-09-28")
        .execute(&mut conn)
        .await
        .expect("first claim");
    let (status, attempt): (String, i32) =
        sqlx::query_as("SELECT status, attempt FROM batches WHERE id = 'bat_1'")
            .fetch_one(&mut conn)
            .await
            .expect("read back");
    assert_eq!((status.as_str(), attempt), ("running", 1));

    let err = sqlx::query(insert)
        .bind("bat_2")
        .bind("nightly_smoke")
        .bind("2026-09-28")
        .execute(&mut conn)
        .await
        .expect_err("same kind and window");
    assert_eq!(sqlstate(&err).as_deref(), Some("23505"), "{err}");

    sqlx::query(insert)
        .bind("bat_3")
        .bind("nightly_smoke")
        .bind("2026-09-29")
        .execute(&mut conn)
        .await
        .expect("the next window is a new batch");

    conn.close().await.expect("close");
    db.close().await;
}

#[tokio::test]
async fn the_classifier_quota_upsert_stops_at_the_quota() {
    let Some(db) = maverick_testdb::database(&ALL).await else {
        return;
    };
    let mut conn = db.connect().await;
    seed_recommendation(&mut conn).await;
    // The counting pattern that 0008_classifier_usage.sql documents.
    let count = "INSERT INTO classifier_usage (usage_date, tenant_id, calls) \
                 VALUES ('2026-09-28', 'ten_1', 1) \
                 ON CONFLICT (usage_date, tenant_id) \
                 DO UPDATE SET calls = classifier_usage.calls + 1, updated_at = now() \
                 WHERE classifier_usage.calls < $1 \
                 RETURNING calls";
    let quota = 2_i32;
    let mut granted = Vec::new();
    for _ in 0..3 {
        let calls: Option<i32> = sqlx::query_scalar(count)
            .bind(quota)
            .fetch_optional(&mut conn)
            .await
            .expect("count");
        granted.push(calls);
    }
    assert_eq!(granted, vec![Some(1), Some(2), None]);

    conn.close().await.expect("close");
    db.close().await;
}
