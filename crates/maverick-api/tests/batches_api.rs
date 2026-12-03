//! `GET /internal/v1/batches` and `GET /internal/v1/batches/{id}` (gap plan §3.1; bead
//! model-maverick-y7zj.2.2) on real Postgres: paging, filters, the rendered ledger, each
//! 422, the 404s, a replica's empty page, and the detail's drift block (bead y7zj.3.7).

use std::sync::{Arc, LazyLock};

use axum::Router;
use axum::body::Body;
use axum::http::Request;
use http_body_util::BodyExt;
use maverick_api::{
    ApiState, AuthState, HealthState, InternalSettings, PgAuthBackend, RateLimiter,
    internal_router_with,
};
use maverick_config::Role;
use maverick_domain::history;
use maverick_domain::keys;
use maverick_store::batches::{self, ChainStage};
use maverick_store::catalog::{self, NewModelColumn};
use maverick_store::drift::{self, DriftNight, NewDriftDelta, NewDriftRankChange};
use maverick_store::{JsonRawValue, MIGRATOR};
use maverick_testdb::Schema;
use serde_json::Value;
use sqlx::PgPool;
use tower::ServiceExt;

static SCHEMA: LazyLock<Schema> = LazyLock::new(|| Schema::sqlx(&MIGRATOR));

const OPS: &str = "Bearer ops:alpha";

fn seam(pool: &PgPool, role: Role) -> Router {
    let auth = AuthState::new(
        Arc::new(PgAuthBackend::new(pool.clone())),
        keys::parse_internal_tokens("ops:alpha").unwrap(),
        RateLimiter::new(1000),
    );
    let api = ApiState::with_health(pool.clone(), HealthState::detached()).with_internal(
        InternalSettings {
            role,
            ..InternalSettings::default()
        },
    );
    internal_router_with(auth, api)
}

async fn call(seam: &Router, method: &str, path: &str, token: Option<&str>) -> (u16, String) {
    let mut request = Request::builder().method(method).uri(path);
    if let Some(token) = token {
        request = request.header("authorization", token);
    }
    let response = seam
        .clone()
        .oneshot(request.body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = response.status().as_u16();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (status, String::from_utf8(bytes.to_vec()).unwrap())
}

async fn get(seam: &Router, path: &str) -> (u16, String) {
    call(seam, "GET", path, Some(OPS)).await
}

/// The ids of a list body, in order, and its `next_cursor`.
fn ids(body: &str) -> (Vec<String>, Option<String>) {
    let value: Value = serde_json::from_str(body).unwrap();
    let ids = value["batches"]
        .as_array()
        .unwrap()
        .iter()
        .map(|batch| batch["id"].as_str().unwrap().to_owned())
        .collect();
    (ids, value["next_cursor"].as_str().map(str::to_owned))
}

/// A lease row with the ledger columns at their defaults.
async fn lease(pool: &PgPool, id: &str, kind: &str, window: &str, status: &str, created: &str) {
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
    .unwrap();
}

/// Five benchmark batches and two leases of other job kinds (one is the newest row).
async fn seed(pool: &PgPool) {
    for (id, kind, window, status, created) in [
        (
            "bat_a",
            "nightly_smoke",
            "2026-11-29",
            "completed",
            "2026-11-29T07:00:00Z",
        ),
        (
            "bat_b",
            "nightly_smoke",
            "2026-11-30",
            "skipped",
            "2026-11-30T07:00:00Z",
        ),
        (
            "bat_c",
            "weekly_sweep",
            "2026-W48",
            "completed",
            "2026-11-30T09:00:00Z",
        ),
        (
            "bat_d",
            "nightly_smoke",
            "2026-12-01",
            "completed",
            "2026-12-01T07:00:00Z",
        ),
        // Same creation time as bat_d: the id breaks the tie.
        (
            "bat_e",
            "nightly_smoke",
            "2026-12-02",
            "running",
            "2026-12-01T07:00:00Z",
        ),
        (
            "job_r",
            "aggregate_rebuild",
            "bat_d",
            "completed",
            "2026-12-03T00:00:00Z",
        ),
        (
            "job_p",
            "price_sync",
            "2026-12-01",
            "completed",
            "2026-11-30T08:00:00Z",
        ),
    ] {
        lease(pool, id, kind, window, status, created).await;
    }
}

#[tokio::test]
async fn the_list_pages_newest_first_and_shows_only_batch_kinds() {
    let Some(db) = maverick_testdb::database(&SCHEMA).await else {
        return;
    };
    let pool = db.pool().await;
    seed(&pool).await;
    let seam = seam(&pool, Role::Origin);

    let (status, body) = get(&seam, "/internal/v1/batches").await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(
        ids(&body),
        (
            vec![
                "bat_e".to_owned(),
                "bat_d".to_owned(),
                "bat_c".to_owned(),
                "bat_b".to_owned(),
                "bat_a".to_owned(),
            ],
            None
        )
    );

    // Pages of two, following each cursor, give the same order with no gap or repeat.
    let mut seen = Vec::new();
    let mut path = "/internal/v1/batches?limit=2".to_owned();
    let mut pages = 0;
    loop {
        let (status, body) = get(&seam, &path).await;
        assert_eq!(status, 200, "{body}");
        let (page, next) = ids(&body);
        assert!(page.len() <= 2);
        seen.extend(page);
        pages += 1;
        let Some(next) = next else { break };
        path = format!("/internal/v1/batches?limit=2&cursor={next}");
        assert!(pages < 5, "the cursor does not advance");
    }
    assert_eq!(pages, 3);
    assert_eq!(seen, ["bat_e", "bat_d", "bat_c", "bat_b", "bat_a"]);

    for (query, expected) in [
        ("kind=weekly_sweep", vec!["bat_c"]),
        (
            "kind=nightly_smoke",
            vec!["bat_e", "bat_d", "bat_b", "bat_a"],
        ),
        ("status=completed", vec!["bat_d", "bat_c", "bat_a"]),
        ("status=running", vec!["bat_e"]),
        ("kind=nightly_smoke&status=skipped", vec!["bat_b"]),
        (
            "since=2026-11-30T08:00:00Z",
            vec!["bat_e", "bat_d", "bat_c"],
        ),
        ("since=2026-12-01", vec!["bat_e", "bat_d"]),
        ("since=2026-12-02", vec![]),
        // A repeated name keeps its first value; an empty value is not supplied.
        ("kind=weekly_sweep&kind=nightly_smoke", vec!["bat_c"]),
        (
            "kind=&status=&limit=&since=&cursor=",
            vec!["bat_e", "bat_d", "bat_c", "bat_b", "bat_a"],
        ),
    ] {
        let (status, body) = get(&seam, &format!("/internal/v1/batches?{query}")).await;
        assert_eq!(status, 200, "{query}: {body}");
        assert_eq!(ids(&body).0, expected, "{query}");
    }
    pool.close().await;
    db.close().await;
}

#[tokio::test]
async fn a_batch_renders_its_ledger_lease_and_chain() {
    let Some(db) = maverick_testdb::database(&SCHEMA).await else {
        return;
    };
    let pool = db.pool().await;
    sqlx::query(
        "insert into batches (id, kind, batch_window, status, lease_owner, lease_expires_at,
             heartbeat_at, attempt, completed_at, created_at, updated_at, started_at,
             cells_planned, cells_skipped, runs_ok, runs_failed, runs_timeout,
             runs_parse_failure, projected_usd, actual_usd, judge_usd, refusal_reason,
             rebuilt_at, regression_scanned_at, calibrated_at, drift_reported_at, exported_at)
         values ('bat_full', 'nightly_smoke', '2026-12-02', 'completed', 'worker-1',
             '2026-12-02T07:40:00Z', '2026-12-02T07:30:00Z', 2, '2026-12-02T07:35:00.5Z',
             '2026-12-02T07:00:00Z', '2026-12-02T08:10:00Z', '2026-12-02T07:01:00Z',
             120, 3, 110, 4, 2, 1, 1.25, 1.1, 0.05, null,
             '2026-12-02T07:40:00Z', '2026-12-02T07:45:00Z', null, null, null),
             ('bat_refused', 'weekly_sweep', '2026-W49', 'skipped', null, null, null, 1,
             '2026-12-02T09:00:01Z', '2026-12-02T09:00:00Z', '2026-12-02T09:00:01Z', null,
             0, 0, 0, 0, 0, 0, 250, 0, 0, 'spend_refusal',
             null, null, null, null, null)",
    )
    .execute(&pool)
    .await
    .unwrap();
    let seam = seam(&pool, Role::Origin);

    let full = concat!(
        r#"{"id":"bat_full","kind":"nightly_smoke","window":"2026-12-02","status":"completed","attempt":2,"#,
        r#""created_at":"2026-12-02T07:00:00Z","started_at":"2026-12-02T07:01:00Z","completed_at":"2026-12-02T07:35:00.5Z","updated_at":"2026-12-02T08:10:00Z","#,
        r#""lease":{"owner":"worker-1","expires_at":"2026-12-02T07:40:00Z","heartbeat_at":"2026-12-02T07:30:00Z"},"#,
        r#""cells":{"planned":120,"skipped":3},"runs":{"ok":110,"failed":4,"timeout":2,"parse_failure":1},"#,
        r#""spend":{"projected_usd":1.25,"actual_usd":1.1,"judge_usd":0.05},"refusal_reason":null,"#,
        r#""chain":{"rebuilt_at":"2026-12-02T07:40:00Z","regression_scanned_at":"2026-12-02T07:45:00Z","calibrated_at":null,"drift_reported_at":null,"exported_at":null}}"#,
    );
    let refused = concat!(
        r#"{"id":"bat_refused","kind":"weekly_sweep","window":"2026-W49","status":"skipped","attempt":1,"#,
        r#""created_at":"2026-12-02T09:00:00Z","started_at":null,"completed_at":"2026-12-02T09:00:01Z","updated_at":"2026-12-02T09:00:01Z","#,
        r#""lease":{"owner":null,"expires_at":null,"heartbeat_at":null},"#,
        r#""cells":{"planned":0,"skipped":0},"runs":{"ok":0,"failed":0,"timeout":0,"parse_failure":0},"#,
        r#""spend":{"projected_usd":250,"actual_usd":0,"judge_usd":0},"refusal_reason":"spend_refusal","#,
        r#""chain":{"rebuilt_at":null,"regression_scanned_at":null,"calibrated_at":null,"drift_reported_at":null,"exported_at":null}}"#,
    );
    assert_eq!(
        get(&seam, "/internal/v1/batches/bat_full").await,
        (200, format!("{full}\n"))
    );
    assert_eq!(
        get(&seam, "/internal/v1/batches/bat_refused").await,
        (200, format!("{refused}\n"))
    );
    // A list entry is the same object as the detail.
    assert_eq!(
        get(&seam, "/internal/v1/batches").await,
        (
            200,
            format!(r#"{{"batches":[{refused},{full}],"next_cursor":null}}"#) + "\n"
        )
    );
    pool.close().await;
    db.close().await;
}

/// The exact `422 invalid_request` body for a message and its details.
fn invalid(message: &str, details: &str) -> String {
    format!(
        r#"{{"error":{{"code":"invalid_request","message":{},"details":{details}}}}}"#,
        serde_json::to_string(message).unwrap()
    ) + "\n"
}

#[tokio::test]
async fn every_bad_parameter_is_422_invalid_request() {
    let Some(db) = maverick_testdb::database(&SCHEMA).await else {
        return;
    };
    let pool = db.pool().await;
    let seam = seam(&pool, Role::Origin);
    let cursor = invalid(
        "cursor is not a valid pagination token",
        r#"{"parameter":"cursor"}"#,
    );
    let history_cursor = history::encode_cursor(history::KIND_RECOMMENDATION, &["rec_1"]);
    for (query, body) in [
        (
            "page=2".to_owned(),
            invalid(
                r#"unknown query parameter "page""#,
                r#"{"parameter":"page"}"#,
            ),
        ),
        (
            "limit=0".to_owned(),
            invalid(
                r#"limit "0" must be an integer between 1 and 200"#,
                r#"{"parameter":"limit","value":"0"}"#,
            ),
        ),
        (
            "limit=201".to_owned(),
            invalid(
                r#"limit "201" must be an integer between 1 and 200"#,
                r#"{"parameter":"limit","value":"201"}"#,
            ),
        ),
        (
            "since=yesterday".to_owned(),
            invalid(
                r#"since "yesterday" must be an RFC 3339 timestamp or YYYY-MM-DD date"#,
                r#"{"parameter":"since","value":"yesterday"}"#,
            ),
        ),
        (
            "kind=price_sync".to_owned(),
            invalid(
                r#"kind "price_sync" is not one of [nightly_smoke weekly_sweep]"#,
                r#"{"field":"kind","value":"price_sync"}"#,
            ),
        ),
        (
            "status=failed".to_owned(),
            invalid(
                r#"status "failed" is not one of [running completed skipped]"#,
                r#"{"field":"status","value":"failed"}"#,
            ),
        ),
        ("cursor=not-a-token".to_owned(), cursor.clone()),
        // A cursor from another endpoint is refused.
        (format!("cursor={history_cursor}"), cursor.clone()),
        // The first failing check wins: unknown name, limit, since, kind, status, cursor.
        (
            "cursor=x&status=x&kind=x&since=x&limit=x".to_owned(),
            invalid(
                r#"limit "x" must be an integer between 1 and 200"#,
                r#"{"parameter":"limit","value":"x"}"#,
            ),
        ),
        (
            "cursor=x&status=x&kind=x".to_owned(),
            invalid(
                r#"kind "x" is not one of [nightly_smoke weekly_sweep]"#,
                r#"{"field":"kind","value":"x"}"#,
            ),
        ),
    ] {
        assert_eq!(
            get(&seam, &format!("/internal/v1/batches?{query}")).await,
            (422, body),
            "{query}"
        );
    }
    pool.close().await;
    db.close().await;
}

#[tokio::test]
async fn an_unknown_id_or_another_job_kind_is_404() {
    let Some(db) = maverick_testdb::database(&SCHEMA).await else {
        return;
    };
    let pool = db.pool().await;
    seed(&pool).await;
    let seam = seam(&pool, Role::Origin);
    for id in ["bat_missing", "job_r", "job_p"] {
        assert_eq!(
            get(&seam, &format!("/internal/v1/batches/{id}")).await,
            (
                404,
                format!(
                    r#"{{"error":{{"code":"not_found","message":"batch {id} does not exist","details":{{"batch_id":"{id}"}}}}}}"#
                ) + "\n"
            ),
            "{id}"
        );
    }
    assert_eq!(get(&seam, "/internal/v1/batches/bat_a").await.0, 200);
    // Another method is the plain 404 on both routes, and a missing token is 401.
    let (plain_status, plain) = call(&seam, "GET", "/internal/v1/no-such-route", Some(OPS)).await;
    assert_eq!(plain_status, 404);
    for (method, path) in [
        ("POST", "/internal/v1/batches"),
        ("DELETE", "/internal/v1/batches/bat_a"),
    ] {
        assert_eq!(
            call(&seam, method, path, Some(OPS)).await,
            (404, plain.clone()),
            "{method} {path}"
        );
    }
    for path in ["/internal/v1/batches", "/internal/v1/batches/bat_a"] {
        assert_eq!(call(&seam, "GET", path, None).await.0, 401, "{path}");
    }
    pool.close().await;
    db.close().await;
}

#[tokio::test]
async fn a_replica_lists_an_empty_page() {
    let Some(db) = maverick_testdb::database(&SCHEMA).await else {
        return;
    };
    let pool = db.pool().await;
    // A replica leases its own jobs (a matrix pull), and runs no benchmark batch.
    lease(
        &pool,
        "job_pull",
        "matrix_pull",
        "2026-12-02",
        "completed",
        "2026-12-02T08:00:00Z",
    )
    .await;
    let seam = seam(&pool, Role::Replica);
    assert_eq!(
        get(&seam, "/internal/v1/batches").await,
        (200, "{\"batches\":[],\"next_cursor\":null}\n".to_owned())
    );
    assert_eq!(get(&seam, "/internal/v1/batches/job_pull").await.0, 404);
    pool.close().await;
    db.close().await;
}

async fn seed_column(pool: &PgPool, id: &str) {
    let empty = || JsonRawValue::from_string("{}".to_owned()).unwrap();
    catalog::create_model_column(
        pool,
        &NewModelColumn {
            id,
            provider: "anthropic",
            model_id: id,
            endpoint: "direct",
            settings: &empty(),
            status: "active",
            pricing: &empty(),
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
    .unwrap();
}

fn delta(column: &str, dimension: &str, direction: &str, significant: bool) -> NewDriftDelta {
    NewDriftDelta {
        model_column_id: column.to_owned(),
        capability: "factual_qa".to_owned(),
        difficulty_tier: 2,
        dimension: dimension.to_owned(),
        prev: 0.5,
        curr: 0.5,
        delta_prev: 0.0,
        delta_7d: None,
        delta_30d: None,
        z: 0.0,
        direction: direction.to_owned(),
        significant,
        matrix_version: "v1".to_owned(),
    }
}

fn rank(kind: &str, column: &str) -> NewDriftRankChange {
    NewDriftRankChange {
        capability: "factual_qa".to_owned(),
        difficulty_tier: 2,
        kind: kind.to_owned(),
        model_column_id: column.to_owned(),
        from_rank: None,
        to_rank: Some(0),
        other_column_id: None,
        matrix_version: "v1".to_owned(),
    }
}

/// Stamps `drift_reported_at` the way the drift_report job does, with the night when the
/// row is newer than migration 0017.
async fn report(pool: &PgPool, id: &str, night: Option<&str>) {
    let mut tx = pool.begin().await.unwrap();
    assert!(
        batches::stamp_chain(&mut *tx, id, ChainStage::DriftReport)
            .await
            .unwrap()
    );
    if let Some(night) = night {
        assert!(
            drift::set_batch_night(&mut *tx, id, night.parse().unwrap())
                .await
                .unwrap()
        );
    }
    tx.commit().await.unwrap();
}

async fn detail(seam: &Router, id: &str) -> (Value, String) {
    let (status, body) = get(seam, &format!("/internal/v1/batches/{id}")).await;
    assert_eq!(status, 200, "{id}: {body}");
    (serde_json::from_str(&body).unwrap(), body)
}

/// Bead y7zj.3.7: the detail's `drift` block has the counts of the night the batch's drift
/// report covered, after `chain`. It is absent until the report has run, and on a row
/// stamped before the night was recorded. A list entry never has it.
#[tokio::test]
async fn the_detail_has_the_drift_counts_of_the_reported_night() {
    let Some(db) = maverick_testdb::database(&SCHEMA).await else {
        return;
    };
    let pool = db.pool().await;
    for column in ["col_a", "col_b"] {
        seed_column(&pool, column).await;
    }
    // Sunday 2026-12-06: the nightly and the weekly batch report the same night. Its
    // significant changes are one improvement and one degradation (the third delta is
    // not significant), with one leader change and one move. The night before has one
    // significant improvement and one leader change.
    let mut conn = pool.acquire().await.unwrap();
    for (night, deltas, rank_changes) in [
        (
            "2026-12-06",
            vec![
                delta("col_a", "quality", "improved", true),
                delta("col_b", "quality", "degraded", true),
                delta("col_a", "pass_rate", "degraded", false),
            ],
            vec![rank("leader_changed", "col_a"), rank("rank_moved", "col_b")],
        ),
        (
            "2026-12-05",
            vec![delta("col_b", "quality", "improved", true)],
            vec![rank("leader_changed", "col_b")],
        ),
    ] {
        drift::replace_night(
            &mut conn,
            &DriftNight {
                as_of: night.parse().unwrap(),
                batch_id: None,
                deltas: &deltas,
                rank_changes: &rank_changes,
            },
        )
        .await
        .unwrap();
    }
    drop(conn);
    for (id, kind, window, created) in [
        (
            "bat_sun",
            "nightly_smoke",
            "2026-12-06",
            "2026-12-06T07:00:00Z",
        ),
        // A weekly window is a week: only the stored night says which night it counts.
        (
            "bat_week",
            "weekly_sweep",
            "2026-W49",
            "2026-12-06T09:00:00Z",
        ),
        (
            "bat_sat",
            "nightly_smoke",
            "2026-12-05",
            "2026-12-05T07:00:00Z",
        ),
        (
            "bat_old",
            "nightly_smoke",
            "2026-12-04",
            "2026-12-04T07:00:00Z",
        ),
        (
            "bat_new",
            "nightly_smoke",
            "2026-12-07",
            "2026-12-07T07:00:00Z",
        ),
    ] {
        lease(&pool, id, kind, window, "completed", created).await;
    }
    report(&pool, "bat_sun", Some("2026-12-06")).await;
    report(&pool, "bat_week", Some("2026-12-06")).await;
    report(&pool, "bat_sat", Some("2026-12-05")).await;
    // A rerun keeps the first night, as the chain stamp keeps its first time.
    report(&pool, "bat_sat", Some("2026-12-06")).await;
    // Stamped before the night was recorded.
    report(&pool, "bat_old", None).await;
    let seam = seam(&pool, Role::Origin);

    let sunday = r#","drift":{"night":"2026-12-06","significant_improved":1,"significant_degraded":1,"leader_changes":1}}"#;
    for id in ["bat_sun", "bat_week"] {
        let (value, body) = detail(&seam, id).await;
        assert!(body.ends_with(&format!("{sunday}\n")), "{id}: {body}");
        assert!(value["chain"]["drift_reported_at"].is_string(), "{id}");
    }
    let (_, body) = detail(&seam, "bat_sat").await;
    assert!(
        body.ends_with(
            "\"drift\":{\"night\":\"2026-12-05\",\"significant_improved\":1,\"significant_degraded\":0,\"leader_changes\":1}}\n"
        ),
        "{body}"
    );
    for id in ["bat_old", "bat_new"] {
        let (value, body) = detail(&seam, id).await;
        assert!(value.get("drift").is_none(), "{id}: {body}");
        assert!(
            body.ends_with("}}\n") && !body.contains("\"drift\""),
            "{id}"
        );
    }
    let (status, list) = get(&seam, "/internal/v1/batches").await;
    assert_eq!(status, 200);
    let list: Value = serde_json::from_str(&list).unwrap();
    let entries = list["batches"].as_array().unwrap();
    assert_eq!(entries.len(), 5);
    assert!(entries.iter().all(|entry| entry.get("drift").is_none()));
    pool.close().await;
    db.close().await;
}
