//! DIVERGENCE: D58. The read-only drift tool shares REST results and errors over HTTP
//! and stdio. All rows below are public synthetic fixtures on real Postgres.

use std::sync::{Arc, LazyLock};

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use maverick_api::{
    ApiState, AuthState, HealthState, Identity, KeyScope, RateLimiter, StaticAuthBackend, mcp,
    public_router_with,
};
use maverick_domain::keys;
use maverick_store::catalog::{self, NewModelColumn};
use maverick_store::drift::{self, DriftNight, NewDriftDelta, NewDriftRankChange};
use maverick_store::{JsonRawValue, MIGRATOR, corpus};
use maverick_testdb::{Schema, TestDatabase};
use serde_json::{Value, json};
use sqlx::PgPool;
use tower::ServiceExt;

static SCHEMA: LazyLock<Schema> = LazyLock::new(|| Schema::sqlx(&MIGRATOR));
const ODD: &str = "col|c &+";
const INITIALIZE: &str = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"drift-test","version":"v1"}}}"#;

fn identity(scope: KeyScope) -> Identity {
    Identity {
        tenant_id: "ten_drift_mcp".to_owned(),
        api_key_id: "key_drift_mcp".to_owned(),
        scope,
        rpm_override: None,
    }
}

fn router(pool: &PgPool, scope: KeyScope) -> Router {
    let auth = AuthState::new(
        Arc::new(StaticAuthBackend::authenticated(identity(scope))),
        keys::parse_internal_tokens("ops:alpha").unwrap(),
        RateLimiter::new(10_000),
    );
    public_router_with(
        auth,
        ApiState::with_health(pool.clone(), HealthState::detached()),
    )
}

async fn send(
    router: &Router,
    path: &str,
    body: Option<&str>,
    session: Option<&str>,
) -> (StatusCode, String, Option<String>) {
    let mut request = Request::builder()
        .method(if body.is_some() { "POST" } else { "GET" })
        .uri(path)
        .header(header::AUTHORIZATION, "Bearer mk_live_test");
    if let Some(session) = session {
        request = request.header(mcp::SESSION_HEADER, session);
    }
    let response = router
        .clone()
        .oneshot(
            request
                .body(Body::from(body.unwrap_or_default().to_owned()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let session = response
        .headers()
        .get(mcp::SESSION_HEADER)
        .map(|value| value.to_str().unwrap().to_owned());
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    (status, String::from_utf8(bytes.to_vec()).unwrap(), session)
}

async fn open(router: &Router) -> String {
    let (status, body, session) = send(router, "/mcp", Some(INITIALIZE), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    session.unwrap()
}

fn call(arguments: &Value) -> String {
    json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"get_drift","arguments":arguments}}).to_string()
}

async fn tool(router: &Router, session: &str, arguments: &Value) -> Value {
    let (status, body, _) = send(router, "/mcp", Some(&call(arguments)), Some(session)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let frame: Value =
        serde_json::from_str(body.strip_prefix("event: message\ndata: ").unwrap().trim()).unwrap();
    assert!(frame["error"].is_null(), "{frame}");
    frame["result"].clone()
}

fn text(result: &Value) -> &str {
    result["content"][0]["text"].as_str().unwrap()
}

async fn rest(router: &Router, path: &str) -> Value {
    let (status, body, _) = send(router, path, None, None).await;
    assert_eq!(status, StatusCode::OK, "{path}: {body}");
    serde_json::from_str(&body).unwrap()
}

async fn same(router: &Router, session: &str, arguments: Value, path: &str) -> Value {
    let result = tool(router, session, &arguments).await;
    assert!(result["isError"].is_null(), "{arguments}: {result}");
    let expected = rest(router, path).await;
    assert_eq!(result["structuredContent"], expected, "{arguments}");
    assert_eq!(
        serde_json::from_str::<Value>(text(&result)).unwrap(),
        expected
    );
    let (_, body, _) = send(router, path, None, None).await;
    assert_eq!(text(&result), body.trim_end_matches('\n'), "REST bytes");
    expected
}

async fn database() -> Option<(TestDatabase, PgPool)> {
    let db = maverick_testdb::database(&SCHEMA).await?;
    let pool = db.pool().await;
    corpus::upsert_corpus_version(&pool, "2026-07-01", "", 0, false)
        .await
        .unwrap();
    corpus::activate_corpus_version(&pool, "2026-07-01")
        .await
        .unwrap();
    for id in ["col_a", ODD] {
        catalog::create_model_column(
            &pool,
            &NewModelColumn {
                id,
                provider: "anthropic",
                model_id: id,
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
    let delta =
        |column: &str, capability: &str, tier: i16, z: f32, significant: bool| NewDriftDelta {
            model_column_id: column.to_owned(),
            capability: capability.to_owned(),
            difficulty_tier: tier,
            dimension: "quality".to_owned(),
            prev: 0.5,
            curr: if significant { 0.75 } else { 0.5 },
            delta_prev: if significant { 0.25 } else { 0.0 },
            delta_7d: Some(0.125),
            delta_30d: None,
            z,
            direction: if significant { "improved" } else { "none" }.to_owned(),
            significant,
            matrix_version: "2026-07-01".to_owned(),
        };
    let rank = |column: &str| NewDriftRankChange {
        capability: "code_generation".to_owned(),
        difficulty_tier: 2,
        kind: "rank_moved".to_owned(),
        model_column_id: column.to_owned(),
        from_rank: Some(1),
        to_rank: Some(0),
        other_column_id: None,
        matrix_version: "2026-07-01".to_owned(),
    };
    let mut conn = pool.acquire().await.unwrap();
    for (night, deltas, ranks) in [
        (
            "2030-06-11",
            vec![
                delta("col_a", "code_generation", 2, 4.0, true),
                delta(ODD, "rewriting_editing", 1, 0.0, false),
            ],
            vec![rank("col_a"), rank(ODD)],
        ),
        (
            "2030-06-10",
            vec![delta("col_a", "code_generation", 2, 2.0, true)],
            vec![rank("col_a")],
        ),
    ] {
        drift::replace_night(
            &mut conn,
            &DriftNight {
                as_of: night.parse().unwrap(),
                batch_id: None,
                deltas: &deltas,
                rank_changes: &ranks,
            },
        )
        .await
        .unwrap();
    }
    drop(conn);
    Some((db, pool))
}

#[test]
fn drift_discovery_schema_is_read_only_and_has_every_filter() {
    let listed: Value = serde_json::from_str(mcp::TOOLS_LIST).unwrap();
    let tool = &listed["tools"][0];
    assert_eq!(tool["name"], "get_drift");
    assert_eq!(tool["inputSchema"]["type"], "object");
    assert_eq!(tool["inputSchema"]["additionalProperties"], false);
    assert!(tool["inputSchema"]["required"].is_null());
    let properties = tool["inputSchema"]["properties"].as_object().unwrap();
    assert_eq!(properties.len(), 10);
    for (name, kind) in [
        ("since", "string"),
        ("capability", "string"),
        ("difficulty", "integer"),
        ("column_id", "string"),
        ("dimension", "string"),
        ("direction", "string"),
        ("significant", "boolean"),
        ("limit", "integer"),
        ("cursor", "string"),
        ("rank_changes", "boolean"),
    ] {
        assert_eq!(properties[name]["type"], kind, "{name}");
    }
    assert!(
        tool["description"]
            .as_str()
            .unwrap()
            .contains("Read scope is sufficient")
    );
}

#[tokio::test]
async fn every_filter_matches_rest_with_read_and_full_keys() {
    let Some((_db, pool)) = database().await else {
        return;
    };
    for scope in [KeyScope::Read, KeyScope::Full] {
        let router = router(&pool, scope);
        let session = open(&router).await;
        for (arguments, query, count) in [
            (json!({}), "", 3),
            (json!({"rank_changes":false}), "", 3),
            (json!({"since":"2030-06-11"}), "since=2030-06-11", 2),
            (
                json!({"since":"2030-06-11T00:00:00+00:00"}),
                "since=2030-06-11T00%3A00%3A00%2B00%3A00",
                2,
            ),
            (
                json!({"capability":"rewriting_editing"}),
                "capability=rewriting_editing",
                1,
            ),
            (json!({"difficulty":2}), "difficulty=2", 2),
            (
                json!({"difficulty":2.0,"limit":1e0}),
                "difficulty=2&limit=1",
                1,
            ),
            (json!({"column_id":ODD}), "column_id=col%7Cc%20%26%2B", 1),
            (json!({"column_id":"missing"}), "column_id=missing", 0),
            (json!({"dimension":"quality"}), "dimension=quality", 3),
            (
                json!({"dimension":"latency_p50_ms"}),
                "dimension=latency_p50_ms",
                0,
            ),
            (json!({"direction":"none"}), "direction=none", 1),
            (json!({"significant":false}), "significant=false", 1),
            (
                json!({"significant":true,"direction":"improved","capability":"code_generation","difficulty":2}),
                "significant=true&direction=improved&capability=code_generation&difficulty=2",
                2,
            ),
        ] {
            let page = same(
                &router,
                &session,
                arguments,
                &format!("/v1/history/drift?{query}"),
            )
            .await;
            assert_eq!(page["drift"].as_array().unwrap().len(), count);
            assert_eq!(page["matrix_version"], "2026-07-01");
        }
        for (arguments, query, count) in [
            (json!({"rank_changes":true}), "", 3),
            (
                json!({"rank_changes":true,"since":"2030-06-11","capability":"code_generation","difficulty":2,"limit":2}),
                "since=2030-06-11&capability=code_generation&difficulty=2&limit=2",
                2,
            ),
        ] {
            let page = same(
                &router,
                &session,
                arguments,
                &format!("/v1/history/drift/rank-changes?{query}"),
            )
            .await;
            assert_eq!(page["rank_changes"].as_array().unwrap().len(), count);
        }
    }
}

#[tokio::test]
async fn both_kinds_page_without_gaps_and_reject_each_others_cursors() {
    let Some((_db, pool)) = database().await else {
        return;
    };
    let router = router(&pool, KeyScope::Read);
    let session = open(&router).await;
    for (rank_changes, endpoint, field) in [
        (false, "/v1/history/drift", "drift"),
        (true, "/v1/history/drift/rank-changes", "rank_changes"),
    ] {
        let all = rest(&router, endpoint).await;
        let mut seen = Vec::new();
        let mut cursor = String::new();
        for _ in 0..3 {
            let mut arguments = json!({"rank_changes":rank_changes,"limit":1});
            arguments["cursor"] = json!(cursor);
            let page = same(
                &router,
                &session,
                arguments,
                &format!("{endpoint}?limit=1&cursor={cursor}"),
            )
            .await;
            seen.extend(page[field].as_array().unwrap().iter().cloned());
            cursor = page["next_cursor"].as_str().unwrap_or_default().to_owned();
            if !cursor.is_empty() {
                let wrong_kind = tool(
                    &router,
                    &session,
                    &json!({"rank_changes":!rank_changes,"cursor":cursor}),
                )
                .await;
                assert_eq!(wrong_kind["isError"], true);
                assert!(text(&wrong_kind).contains("cursor"), "{wrong_kind}");
            }
        }
        assert!(cursor.is_empty());
        assert_eq!(seen, *all[field].as_array().unwrap());
    }
}

#[tokio::test]
async fn every_argument_type_error_is_a_tool_error() {
    let Some((_db, pool)) = database().await else {
        return;
    };
    let router = router(&pool, KeyScope::Read);
    let session = open(&router).await;
    for (name, bad) in [
        ("since", json!(12)),
        ("capability", json!(true)),
        ("difficulty", json!("2")),
        ("difficulty", json!(1.5)),
        ("column_id", json!([])),
        ("dimension", json!(false)),
        ("direction", json!(false)),
        ("significant", json!("true")),
        ("limit", json!("1")),
        ("limit", json!(1.5)),
        ("cursor", json!(false)),
        ("rank_changes", json!("yes")),
        ("unknown", json!(true)),
    ] {
        let mut arguments = json!({});
        arguments[name] = bad;
        let result = tool(&router, &session, &arguments).await;
        assert_eq!(result["isError"], true, "{arguments}: {result}");
        assert!(
            text(&result).starts_with("validating \"arguments\": "),
            "{result}"
        );
        assert!(text(&result).contains(name), "{result}");
    }
    for arguments in [json!([]), json!(null), json!({"since":null})] {
        let result = tool(&router, &session, &arguments).await;
        assert_eq!(result["isError"], true, "{arguments}: {result}");
        assert!(text(&result).starts_with("validating \"arguments\": "));
    }
}

#[tokio::test]
async fn invalid_values_keep_the_rest_code_message_and_validation_order() {
    let Some((_db, pool)) = database().await else {
        return;
    };
    let router = router(&pool, KeyScope::Read);
    let session = open(&router).await;
    for (arguments, query) in [
        (json!({"since":"yesterday"}), "since=yesterday"),
        (json!({"capability":"unknown"}), "capability=unknown"),
        (json!({"difficulty":0}), "difficulty=0"),
        (json!({"difficulty":6}), "difficulty=6"),
        (json!({"difficulty":32768}), "difficulty=32768"),
        (json!({"dimension":"unknown"}), "dimension=unknown"),
        (json!({"direction":"up"}), "direction=up"),
        (json!({"limit":0}), "limit=0"),
        (json!({"limit":201}), "limit=201"),
        (json!({"cursor":"broken"}), "cursor=broken"),
        (
            json!({"limit":0,"difficulty":0,"since":"bad","capability":"bad"}),
            "limit=0&difficulty=0&since=bad&capability=bad",
        ),
        (json!({"rank_changes":true,"since":"bad"}), "since=bad"),
        (
            json!({"rank_changes":true,"capability":"bad"}),
            "capability=bad",
        ),
        (json!({"rank_changes":true,"difficulty":6}), "difficulty=6"),
        (json!({"rank_changes":true,"limit":0}), "limit=0"),
        (
            json!({"rank_changes":true,"cursor":"broken"}),
            "cursor=broken",
        ),
        (
            json!({"rank_changes":true,"column_id":"col_a"}),
            "column_id=col_a",
        ),
        (
            json!({"rank_changes":true,"dimension":"quality"}),
            "dimension=quality",
        ),
        (
            json!({"rank_changes":true,"direction":"none"}),
            "direction=none",
        ),
        (
            json!({"rank_changes":true,"significant":false}),
            "significant=false",
        ),
    ] {
        let suffix = if arguments["rank_changes"] == true {
            "/rank-changes"
        } else {
            ""
        };
        let (status, body, _) = send(
            &router,
            &format!("/v1/history/drift{suffix}?{query}"),
            None,
            None,
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        let expected: Value = serde_json::from_str(&body).unwrap();
        let result = tool(&router, &session, &arguments).await;
        assert_eq!(result["isError"], true);
        assert_eq!(
            text(&result),
            format!(
                "{}: {}",
                expected["error"]["code"].as_str().unwrap(),
                expected["error"]["message"].as_str().unwrap()
            ),
            "{arguments}"
        );
    }
}

#[tokio::test]
async fn stdio_reads_both_kinds_with_a_read_key_and_writes_no_recommendations() {
    let Some((_db, pool)) = database().await else {
        return;
    };
    let api = ApiState::with_health(pool.clone(), HealthState::detached());
    let router = router(&pool, KeyScope::Read);
    let input = format!(
        "{INITIALIZE}\n{}\n{}\n{}\n",
        call(&json!({"significant":false})),
        call(&json!({"rank_changes":true})),
        call(&json!({"limit":0}))
    );
    let mut output = Vec::new();
    mcp::serve_lines(
        &api,
        &identity(KeyScope::Read),
        input.as_bytes(),
        &mut output,
    )
    .await
    .unwrap();
    let lines: Vec<Value> = String::from_utf8(output)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(lines.len(), 4);
    assert_eq!(
        lines[1]["result"]["structuredContent"],
        rest(&router, "/v1/history/drift?significant=false").await
    );
    assert_eq!(
        lines[2]["result"]["structuredContent"],
        rest(&router, "/v1/history/drift/rank-changes").await
    );
    assert_eq!(lines[3]["result"]["isError"], true);
    let written: i64 = sqlx::query_scalar("select count(*) from recommendations")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(written, 0);
    let deltas: i64 = sqlx::query_scalar("select count(*) from drift_deltas")
        .fetch_one(&pool)
        .await
        .unwrap();
    let ranks: i64 = sqlx::query_scalar("select count(*) from drift_rank_changes")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!((deltas, ranks), (3, 3));
}

#[tokio::test]
async fn database_failures_are_generic_tool_errors_in_both_modes() {
    let Some((_db, pool)) = database().await else {
        return;
    };
    pool.close().await;
    let router = router(&pool, KeyScope::Read);
    let session = open(&router).await;
    for rank_changes in [false, true] {
        let result = tool(&router, &session, &json!({"rank_changes":rank_changes})).await;
        assert_eq!(result["isError"], true);
        assert_eq!(text(&result), "internal error");
        assert!(result["structuredContent"].is_null());
    }
}
