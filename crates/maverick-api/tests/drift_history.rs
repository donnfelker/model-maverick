//! `GET /v1/history/drift` and `GET /v1/history/drift/rank-changes` on real Postgres
//! (bead model-maverick-y7zj.3.7): bodies, order, every filter, pagination across nights,
//! and each 422. The shared 401, 403, 413, 429, and 500 checks run in `contract.rs`.
//!
//! Two nights of hand-ordered rows. Deltas list newest night first, then `|z|`
//! descending, then capability, tier, column, and dimension:
//!
//! | # | night | column | cell | dimension | z |
//! |---|---|---|---|---|---|
//! | d1 | 06-11 | col_a | code_generation 2 | quality | -4 |
//! | d2 | 06-11 | col_b | code_generation 2 | quality | 4 |
//! | d5 | 06-11 | col_b | rewriting_editing 1 | pass_rate | 4 |
//! | d4 | 06-11 | col_a | code_generation 2 | latency_p95_ms | 2.5 |
//! | d3 | 06-11 | col\|c | code_generation 2 | quality | 0 |
//! | d6 | 06-10 | col_a | code_generation 2 | quality | 4 |
//! | d7 | 06-10 | col_b | code_generation 2 | cost_per_run_usd | 1.5 |
//!
//! Rank changes list newest night first, then capability, tier, kind, and column: r1, r2,
//! r3 on 06-11 and r5, r4 on 06-10. The column id `col|c` holds the cursor separator.

use std::sync::{Arc, LazyLock};

use axum::Router;
use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use chrono::NaiveDate;
use maverick_api::{
    ApiState, AuthState, HealthState, Identity, KeyScope, RateLimiter, StaticAuthBackend,
    public_router_with,
};
use maverick_domain::history::{KIND_CALIBRATION, encode_cursor};
use maverick_domain::keys;
use maverick_store::catalog::{self, NewModelColumn};
use maverick_store::drift::{self, DriftNight, NewDriftDelta, NewDriftRankChange};
use maverick_store::{JsonRawValue, MIGRATOR, corpus};
use maverick_testdb::{Schema, TestDatabase};
use serde_json::{Value, json};
use sqlx::PgPool;
use tower::ServiceExt;

static SCHEMA: LazyLock<Schema> = LazyLock::new(|| Schema::sqlx(&MIGRATOR));

const CORPUS: &str = "2026-07-01";
const NIGHT_1: &str = "2030-06-10";
const NIGHT_2: &str = "2030-06-11";
const ODD: &str = "col|c";

/// The public router for a key of `scope`. Every read here uses a read-scope key, which
/// is enough for the drift endpoints.
fn router(pool: &PgPool, scope: KeyScope) -> Router {
    let auth = AuthState::new(
        Arc::new(StaticAuthBackend::authenticated(Identity {
            tenant_id: "ten_drift".to_owned(),
            api_key_id: "key_drift".to_owned(),
            scope,
            rpm_override: None,
        })),
        keys::parse_internal_tokens("ops:alpha").unwrap(),
        RateLimiter::new(10_000),
    );
    let api = ApiState::with_health(
        pool.clone(),
        HealthState::with_providers(pool.clone(), Vec::new()),
    );
    public_router_with(auth, api)
}

async fn send(pool: &PgPool, scope: KeyScope, method: Method, path: &str) -> (StatusCode, String) {
    let request = Request::builder()
        .method(method)
        .uri(path)
        .header(header::AUTHORIZATION, "Bearer mk_live_test")
        .body(Body::empty())
        .unwrap();
    let response = router(pool, scope).oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let text = String::from_utf8(bytes.to_vec()).unwrap();
    eprintln!("{path} -> {status} {text}");
    (status, text)
}

async fn get(pool: &PgPool, path: &str) -> (StatusCode, String) {
    send(pool, KeyScope::Read, Method::GET, path).await
}

async fn get_json(pool: &PgPool, path: &str) -> Value {
    let (status, text) = get(pool, path).await;
    assert_eq!(status, StatusCode::OK, "{path}: {text}");
    serde_json::from_str(&text).unwrap()
}

fn day(text: &str) -> NaiveDate {
    text.parse().unwrap()
}

async fn seed_column(pool: &PgPool, id: &str, provider: &str, model: &str) {
    catalog::create_model_column(
        pool,
        &NewModelColumn {
            id,
            provider,
            model_id: model,
            endpoint: "direct",
            settings: &JsonRawValue::from_string("{}".to_owned()).unwrap(),
            status: "active",
            pricing: &JsonRawValue::from_string("{}".to_owned()).unwrap(),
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

#[allow(clippy::too_many_arguments)]
fn delta(
    column: &str,
    capability: &str,
    tier: i16,
    dimension: &str,
    (prev, curr, delta_prev): (f32, f32, f32),
    (delta_7d, delta_30d): (Option<f32>, Option<f32>),
    z: f32,
    direction: &str,
    significant: bool,
) -> NewDriftDelta {
    NewDriftDelta {
        model_column_id: column.to_owned(),
        capability: capability.to_owned(),
        difficulty_tier: tier,
        dimension: dimension.to_owned(),
        prev,
        curr,
        delta_prev,
        delta_7d,
        delta_30d,
        z,
        direction: direction.to_owned(),
        significant,
        matrix_version: "v1".to_owned(),
    }
}

fn rank(
    capability: &str,
    tier: i16,
    kind: &str,
    column: &str,
    (from, to): (Option<i32>, Option<i32>),
    other: Option<&str>,
) -> NewDriftRankChange {
    NewDriftRankChange {
        capability: capability.to_owned(),
        difficulty_tier: tier,
        kind: kind.to_owned(),
        model_column_id: column.to_owned(),
        from_rank: from,
        to_rank: to,
        other_column_id: other.map(str::to_owned),
        matrix_version: "v1".to_owned(),
    }
}

/// The module doc's rows, and an active corpus for the top-level `matrix_version`.
async fn database() -> Option<(TestDatabase, PgPool)> {
    let db = maverick_testdb::database(&SCHEMA).await?;
    let pool = db.pool().await;
    seed_column(&pool, "col_a", "anthropic", "model-a").await;
    seed_column(&pool, "col_b", "openai", "model-b").await;
    seed_column(&pool, ODD, "google", "model-c").await;
    corpus::upsert_corpus_version(&pool, CORPUS, "", 0, false)
        .await
        .unwrap();
    corpus::activate_corpus_version(&pool, CORPUS)
        .await
        .unwrap();
    let night_2 = [
        delta(
            "col_a",
            "code_generation",
            2,
            "quality",
            (0.75, 0.5, -0.25),
            (Some(-0.25), Some(-0.125)),
            -4.0,
            "degraded",
            true,
        ),
        delta(
            "col_b",
            "code_generation",
            2,
            "quality",
            (0.625, 0.875, 0.25),
            (Some(0.25), None),
            4.0,
            "improved",
            true,
        ),
        delta(
            ODD,
            "code_generation",
            2,
            "quality",
            (0.5, 0.5, 0.0),
            (Some(0.0), Some(0.0)),
            0.0,
            "none",
            false,
        ),
        delta(
            "col_a",
            "code_generation",
            2,
            "latency_p95_ms",
            (1000.0, 1250.0, 250.0),
            (Some(250.0), Some(250.0)),
            2.5,
            "degraded",
            true,
        ),
        delta(
            "col_b",
            "rewriting_editing",
            1,
            "pass_rate",
            (0.5, 0.75, 0.25),
            (None, None),
            4.0,
            "improved",
            true,
        ),
    ];
    let night_1 = [
        delta(
            "col_a",
            "code_generation",
            2,
            "quality",
            (0.5, 0.75, 0.25),
            (None, None),
            4.0,
            "improved",
            true,
        ),
        delta(
            "col_b",
            "code_generation",
            2,
            "cost_per_run_usd",
            (0.01, 0.0125, 0.0025),
            (Some(0.0025), None),
            1.5,
            "degraded",
            false,
        ),
    ];
    let ranks_2 = [
        rank(
            "code_generation",
            2,
            "leader_changed",
            "col_b",
            (Some(1), Some(0)),
            Some("col_a"),
        ),
        rank(
            "code_generation",
            2,
            "rank_moved",
            ODD,
            (Some(2), Some(3)),
            None,
        ),
        rank(
            "rewriting_editing",
            1,
            "leader_changed",
            "col_b",
            (None, Some(0)),
            None,
        ),
    ];
    let ranks_1 = [
        rank(
            "code_generation",
            2,
            "rank_moved",
            "col_a",
            (None, Some(0)),
            None,
        ),
        rank(
            "code_generation",
            2,
            "leader_changed",
            "col_a",
            (None, Some(0)),
            None,
        ),
    ];
    let mut conn = pool.acquire().await.unwrap();
    for (night, deltas, rank_changes) in [
        (NIGHT_1, &night_1[..], &ranks_1[..]),
        (NIGHT_2, &night_2[..], &ranks_2[..]),
    ] {
        drift::replace_night(
            &mut conn,
            &DriftNight {
                as_of: day(night),
                batch_id: Some("bat_x"),
                deltas,
                rank_changes,
            },
        )
        .await
        .unwrap();
    }
    drop(conn);
    Some((db, pool))
}

/// The deltas in list order, by the module doc's names.
fn deltas_by_name() -> Vec<(&'static str, Value)> {
    let item = |night: &str,
                column: &str,
                (provider, model): (&str, &str),
                (capability, tier, dimension): (&str, i16, &str),
                values: Value,
                (direction, significant): (&str, bool)| {
        let mut object = json!({
            "as_of": night, "column_id": column, "provider": provider, "model": model,
            "endpoint": "direct", "capability": capability, "difficulty": tier,
            "dimension": dimension,
        });
        for (key, value) in values.as_object().unwrap() {
            object[key] = value.clone();
        }
        object["direction"] = json!(direction);
        object["significant"] = json!(significant);
        object["matrix_version"] = json!("v1");
        object
    };
    let a = ("anthropic", "model-a");
    let b = ("openai", "model-b");
    vec![
        (
            "d1",
            item(
                NIGHT_2,
                "col_a",
                a,
                ("code_generation", 2, "quality"),
                json!({"prev": 0.75, "curr": 0.5, "delta_prev": -0.25, "delta_7d": -0.25, "delta_30d": -0.125, "z": -4}),
                ("degraded", true),
            ),
        ),
        (
            "d2",
            item(
                NIGHT_2,
                "col_b",
                b,
                ("code_generation", 2, "quality"),
                json!({"prev": 0.625, "curr": 0.875, "delta_prev": 0.25, "delta_7d": 0.25, "delta_30d": null, "z": 4}),
                ("improved", true),
            ),
        ),
        (
            "d5",
            item(
                NIGHT_2,
                "col_b",
                b,
                ("rewriting_editing", 1, "pass_rate"),
                json!({"prev": 0.5, "curr": 0.75, "delta_prev": 0.25, "delta_7d": null, "delta_30d": null, "z": 4}),
                ("improved", true),
            ),
        ),
        (
            "d4",
            item(
                NIGHT_2,
                "col_a",
                a,
                ("code_generation", 2, "latency_p95_ms"),
                json!({"prev": 1000, "curr": 1250, "delta_prev": 250, "delta_7d": 250, "delta_30d": 250, "z": 2.5}),
                ("degraded", true),
            ),
        ),
        (
            "d3",
            item(
                NIGHT_2,
                ODD,
                ("google", "model-c"),
                ("code_generation", 2, "quality"),
                json!({"prev": 0.5, "curr": 0.5, "delta_prev": 0, "delta_7d": 0, "delta_30d": 0, "z": 0}),
                ("none", false),
            ),
        ),
        (
            "d6",
            item(
                NIGHT_1,
                "col_a",
                a,
                ("code_generation", 2, "quality"),
                json!({"prev": 0.5, "curr": 0.75, "delta_prev": 0.25, "delta_7d": null, "delta_30d": null, "z": 4}),
                ("improved", true),
            ),
        ),
        (
            "d7",
            item(
                NIGHT_1,
                "col_b",
                b,
                ("code_generation", 2, "cost_per_run_usd"),
                json!({"prev": 0.01, "curr": 0.0125, "delta_prev": 0.0025, "delta_7d": 0.0025, "delta_30d": null, "z": 1.5}),
                ("degraded", false),
            ),
        ),
    ]
}

fn deltas(names: &[&str]) -> Vec<Value> {
    let all = deltas_by_name();
    names
        .iter()
        .map(|name| all.iter().find(|(n, _)| n == name).unwrap().1.clone())
        .collect()
}

fn rank_changes_by_name() -> Vec<(&'static str, Value)> {
    let item = |night: &str,
                (capability, tier): (&str, i16),
                kind: &str,
                column: &str,
                ranks: (Value, Value),
                other: Value| {
        json!({
            "as_of": night, "capability": capability, "difficulty": tier, "kind": kind,
            "column_id": column, "from_rank": ranks.0, "to_rank": ranks.1,
            "other_column_id": other,
        })
    };
    vec![
        (
            "r1",
            item(
                NIGHT_2,
                ("code_generation", 2),
                "leader_changed",
                "col_b",
                (json!(1), json!(0)),
                json!("col_a"),
            ),
        ),
        (
            "r2",
            item(
                NIGHT_2,
                ("code_generation", 2),
                "rank_moved",
                ODD,
                (json!(2), json!(3)),
                Value::Null,
            ),
        ),
        (
            "r3",
            item(
                NIGHT_2,
                ("rewriting_editing", 1),
                "leader_changed",
                "col_b",
                (Value::Null, json!(0)),
                Value::Null,
            ),
        ),
        (
            "r5",
            item(
                NIGHT_1,
                ("code_generation", 2),
                "leader_changed",
                "col_a",
                (Value::Null, json!(0)),
                Value::Null,
            ),
        ),
        (
            "r4",
            item(
                NIGHT_1,
                ("code_generation", 2),
                "rank_moved",
                "col_a",
                (Value::Null, json!(0)),
                Value::Null,
            ),
        ),
    ]
}

fn rank_changes(names: &[&str]) -> Vec<Value> {
    let all = rank_changes_by_name();
    names
        .iter()
        .map(|name| all.iter().find(|(n, _)| n == name).unwrap().1.clone())
        .collect()
}

const ALL_DELTAS: [&str; 7] = ["d1", "d2", "d5", "d4", "d3", "d6", "d7"];
const ALL_RANKS: [&str; 5] = ["r1", "r2", "r3", "r5", "r4"];

/// Every page of `path` (which has its own `?`), following `next_cursor`.
async fn walk(pool: &PgPool, path: &str, key: &str, limit: usize) -> (Vec<Value>, usize) {
    let mut items = Vec::new();
    let mut pages = 0;
    let mut cursor: Option<String> = None;
    loop {
        let url = match &cursor {
            Some(token) => format!("{path}&limit={limit}&cursor={token}"),
            None => format!("{path}&limit={limit}"),
        };
        let body = get_json(pool, &url).await;
        let page = body[key].as_array().unwrap().clone();
        assert!(page.len() <= limit && !page.is_empty(), "{url}");
        pages += 1;
        items.extend(page);
        match &body["next_cursor"] {
            Value::Null => break,
            Value::String(token) => cursor = Some(token.clone()),
            other => panic!("next_cursor {other}"),
        }
        assert!(pages <= 10, "the walk did not end");
    }
    (items, pages)
}

#[tokio::test]
async fn deltas_list_newest_night_first_then_by_z_with_the_raw_values() {
    let Some((db, pool)) = database().await else {
        return;
    };
    let body = get_json(&pool, "/v1/history/drift").await;
    assert_eq!(
        body,
        json!({"drift": deltas(&ALL_DELTAS), "next_cursor": null, "matrix_version": CORPUS})
    );
    // The exact bytes: member order, the float32 spelling, and the trailing newline.
    assert_eq!(
        get(&pool, "/v1/history/drift?column_id=col%7Cc").await,
        (
            StatusCode::OK,
            "{\"drift\":[{\"as_of\":\"2030-06-11\",\"column_id\":\"col|c\",\"provider\":\"google\",\"model\":\"model-c\",\"endpoint\":\"direct\",\"capability\":\"code_generation\",\"difficulty\":2,\"dimension\":\"quality\",\"prev\":0.5,\"curr\":0.5,\"delta_prev\":0,\"delta_7d\":0,\"delta_30d\":0,\"z\":0,\"direction\":\"none\",\"significant\":false,\"matrix_version\":\"v1\"}],\"next_cursor\":null,\"matrix_version\":\"2026-07-01\"}\n".to_owned()
        )
    );
    db.close().await;
}

#[tokio::test]
async fn delta_filters_combine() {
    let Some((db, pool)) = database().await else {
        return;
    };
    for (query, expected) in [
        ("capability=rewriting_editing", vec!["d5"]),
        ("difficulty=1", vec!["d5"]),
        ("column_id=col_a", vec!["d1", "d4", "d6"]),
        ("column_id=col_unknown", vec![]),
        ("dimension=latency_p95_ms", vec!["d4"]),
        ("direction=improved", vec!["d2", "d5", "d6"]),
        ("direction=none", vec!["d3"]),
        ("significant=false", vec!["d3", "d7"]),
        ("significant=true", vec!["d1", "d2", "d5", "d4", "d6"]),
        ("since=2030-06-11", vec!["d1", "d2", "d5", "d4", "d3"]),
        // A timestamp's own calendar date: 2030-06-11 at UTC-5 is still the 11th.
        (
            "since=2030-06-11T23:00:00-05:00",
            vec!["d1", "d2", "d5", "d4", "d3"],
        ),
        ("since=2030-06-12", vec![]),
        (
            "capability=code_generation&difficulty=2&significant=true&direction=degraded",
            vec!["d1", "d4"],
        ),
        // A repeated name keeps its first value, and an empty value is not supplied.
        (
            "dimension=quality&dimension=pass_rate&direction=",
            vec!["d1", "d2", "d3", "d6"],
        ),
    ] {
        let body = get_json(&pool, &format!("/v1/history/drift?{query}")).await;
        assert_eq!(body["drift"], json!(deltas(&expected)), "{query}");
        assert_eq!(body["next_cursor"], Value::Null, "{query}");
    }
    db.close().await;
}

#[tokio::test]
async fn delta_pages_walk_across_nights_for_every_page_size() {
    let Some((db, pool)) = database().await else {
        return;
    };
    for limit in 1..=8 {
        let (items, pages) = walk(&pool, "/v1/history/drift?", "drift", limit).await;
        assert_eq!(items, deltas(&ALL_DELTAS), "limit {limit}");
        assert_eq!(pages, ALL_DELTAS.len().div_ceil(limit), "limit {limit}");
    }
    // A filter carries through the pages.
    let (items, _) = walk(&pool, "/v1/history/drift?significant=true", "drift", 2).await;
    assert_eq!(items, deltas(&["d1", "d2", "d5", "d4", "d6"]));
    db.close().await;
}

#[tokio::test]
async fn rank_changes_list_newest_night_first_then_by_cell_kind_and_column() {
    let Some((db, pool)) = database().await else {
        return;
    };
    assert_eq!(
        get_json(&pool, "/v1/history/drift/rank-changes").await,
        json!({"rank_changes": rank_changes(&ALL_RANKS), "next_cursor": null, "matrix_version": CORPUS})
    );
    assert_eq!(
        get(&pool, "/v1/history/drift/rank-changes?capability=rewriting_editing").await,
        (
            StatusCode::OK,
            "{\"rank_changes\":[{\"as_of\":\"2030-06-11\",\"capability\":\"rewriting_editing\",\"difficulty\":1,\"kind\":\"leader_changed\",\"column_id\":\"col_b\",\"from_rank\":null,\"to_rank\":0,\"other_column_id\":null}],\"next_cursor\":null,\"matrix_version\":\"2026-07-01\"}\n".to_owned()
        )
    );
    for (query, expected) in [
        ("difficulty=2", vec!["r1", "r2", "r5", "r4"]),
        ("since=2030-06-11", vec!["r1", "r2", "r3"]),
        ("since=2030-06-12", vec![]),
        (
            "capability=code_generation&since=2030-06-10&difficulty=2",
            vec!["r1", "r2", "r5", "r4"],
        ),
    ] {
        let body = get_json(&pool, &format!("/v1/history/drift/rank-changes?{query}")).await;
        assert_eq!(
            body["rank_changes"],
            json!(rank_changes(&expected)),
            "{query}"
        );
    }
    for limit in 1..=6 {
        let (items, pages) = walk(
            &pool,
            "/v1/history/drift/rank-changes?",
            "rank_changes",
            limit,
        )
        .await;
        assert_eq!(items, rank_changes(&ALL_RANKS), "limit {limit}");
        assert_eq!(pages, ALL_RANKS.len().div_ceil(limit), "limit {limit}");
    }
    db.close().await;
}

fn unprocessable(message: &str, details: Value) -> (StatusCode, Value) {
    (
        StatusCode::UNPROCESSABLE_ENTITY,
        json!({"error": {"code": "invalid_request", "message": message, "details": details}}),
    )
}

async fn get_value(pool: &PgPool, path: &str) -> (StatusCode, Value) {
    let (status, text) = get(pool, path).await;
    (status, serde_json::from_str(&text).unwrap())
}

/// Each 422, in the history endpoints' order: an unknown name, `limit`, `difficulty`,
/// `since`, the endpoint's own values, then the cursor. Each request in the chain also
/// carries every later mistake, so the first one wins.
#[tokio::test]
async fn bad_parameters_are_422_invalid_request_in_the_history_order() {
    let Some((db, pool)) = database().await else {
        return;
    };
    let cursor = || {
        unprocessable(
            "cursor is not a valid pagination token",
            json!({"parameter": "cursor"}),
        )
    };
    let chain = [
        (
            "offset=1",
            unprocessable(
                "unknown query parameter \"offset\"",
                json!({"parameter": "offset"}),
            ),
        ),
        (
            "limit=0",
            unprocessable(
                "limit \"0\" must be an integer between 1 and 200",
                json!({"parameter": "limit", "value": "0"}),
            ),
        ),
        (
            "difficulty=x",
            unprocessable(
                "difficulty \"x\" must be an integer difficulty tier",
                json!({"parameter": "difficulty", "value": "x"}),
            ),
        ),
        (
            "since=soon",
            unprocessable(
                "since \"soon\" must be an RFC 3339 timestamp or YYYY-MM-DD date",
                json!({"parameter": "since", "value": "soon"}),
            ),
        ),
        (
            "capability=nope",
            unprocessable(
                "capability \"nope\" is not a v1 capability",
                json!({"capability": "nope"}),
            ),
        ),
        (
            "dimension=vibes",
            unprocessable(
                "dimension \"vibes\" is not one of [quality pass_rate ambiguity latency_p50_ms latency_p95_ms cost_per_run_usd]",
                json!({"field": "dimension", "value": "vibes"}),
            ),
        ),
        (
            "direction=up",
            unprocessable(
                "direction \"up\" is not one of [improved degraded none]",
                json!({"field": "direction", "value": "up"}),
            ),
        ),
        (
            "significant=yes",
            unprocessable(
                "significant \"yes\" must be true or false",
                json!({"parameter": "significant", "value": "yes"}),
            ),
        ),
        ("cursor=bad", cursor()),
    ];
    for start in 0..chain.len() {
        let query: Vec<&str> = chain[start..].iter().map(|(pair, _)| *pair).collect();
        let path = format!("/v1/history/drift?{}", query.join("&"));
        assert_eq!(get_value(&pool, &path).await, chain[start].1, "{path}");
    }
    // The difficulty range sits after the capability and before the dimension.
    let range = unprocessable("difficulty 6 is out of range 1-5", json!({"difficulty": 6}));
    for (query, expected) in [
        ("difficulty=6&dimension=vibes&cursor=bad", range.clone()),
        (
            "difficulty=0",
            unprocessable("difficulty 0 is out of range 1-5", json!({"difficulty": 0})),
        ),
        ("capability=nope&difficulty=6", chain[4].1.clone()),
        (
            "limit=201",
            unprocessable(
                "limit \"201\" must be an integer between 1 and 200",
                json!({"parameter": "limit", "value": "201"}),
            ),
        ),
        (
            "significant=1",
            unprocessable(
                "significant \"1\" must be true or false",
                json!({"parameter": "significant", "value": "1"}),
            ),
        ),
        (
            "significant=TRUE",
            unprocessable(
                "significant \"TRUE\" must be true or false",
                json!({"parameter": "significant", "value": "TRUE"}),
            ),
        ),
    ] {
        assert_eq!(
            get_value(&pool, &format!("/v1/history/drift?{query}")).await,
            expected,
            "{query}"
        );
    }
    // A cursor minted by another endpoint, or by the other drift endpoint, is refused.
    let calibration = encode_cursor(KIND_CALIBRATION, &["bat_1", "code_generation"]);
    let rank_token = get_json(&pool, "/v1/history/drift/rank-changes?limit=1").await["next_cursor"]
        .as_str()
        .unwrap()
        .to_owned();
    let delta_token = get_json(&pool, "/v1/history/drift?limit=1").await["next_cursor"]
        .as_str()
        .unwrap()
        .to_owned();
    for path in [
        format!("/v1/history/drift?cursor={calibration}"),
        format!("/v1/history/drift?cursor={rank_token}"),
        format!("/v1/history/drift/rank-changes?cursor={calibration}"),
        format!("/v1/history/drift/rank-changes?cursor={delta_token}"),
    ] {
        assert_eq!(get_value(&pool, &path).await, cursor(), "{path}");
    }
    // The rank-changes endpoint takes only its own five names, in the same order.
    for (query, expected) in [
        (
            "column_id=col_a&limit=0",
            unprocessable(
                "unknown query parameter \"column_id\"",
                json!({"parameter": "column_id"}),
            ),
        ),
        (
            "dimension=quality",
            unprocessable(
                "unknown query parameter \"dimension\"",
                json!({"parameter": "dimension"}),
            ),
        ),
        (
            "limit=abc&difficulty=x",
            unprocessable(
                "limit \"abc\" must be an integer between 1 and 200",
                json!({"parameter": "limit", "value": "abc"}),
            ),
        ),
        ("difficulty=x&since=soon", chain[2].1.clone()),
        ("since=soon&capability=nope", chain[3].1.clone()),
        ("capability=nope&difficulty=0", chain[4].1.clone()),
        ("difficulty=6&cursor=bad", range.clone()),
        ("cursor=bad", cursor()),
    ] {
        assert_eq!(
            get_value(&pool, &format!("/v1/history/drift/rank-changes?{query}")).await,
            expected,
            "{query}"
        );
    }
    db.close().await;
}

/// GET only: any other method is the plain 404, as on the other history endpoints.
#[tokio::test]
async fn other_methods_are_the_plain_404() {
    let Some((db, pool)) = database().await else {
        return;
    };
    let (_, plain) = get(&pool, "/v1/no-such-route").await;
    for path in ["/v1/history/drift", "/v1/history/drift/rank-changes"] {
        for method in [Method::POST, Method::PUT, Method::DELETE] {
            // A full-scope key reaches the handler, which serves GET only.
            assert_eq!(
                send(&pool, KeyScope::Full, method.clone(), path).await,
                (StatusCode::NOT_FOUND, plain.clone()),
                "{method} {path}"
            );
            // A read-scope key stops at the scope check first (v1.1 spec §4.1).
            assert_eq!(
                send(&pool, KeyScope::Read, method.clone(), path).await.0,
                StatusCode::FORBIDDEN,
                "{method} {path}"
            );
        }
    }
    db.close().await;
}
