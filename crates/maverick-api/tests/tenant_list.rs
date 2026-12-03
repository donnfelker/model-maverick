//! `GET /internal/v1/tenants` (v1.1 spec §4.3; bead model-maverick-y7zj.5.3) on real
//! Postgres: the summary entries in id order, paging, the status filter, each 422, 401,
//! the plain 404 for another method, and a replica's one tenant.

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
use maverick_store::MIGRATOR;
use maverick_testdb::Schema;
use serde_json::Value;
use sqlx::PgPool;
use tower::ServiceExt;

static SCHEMA: LazyLock<Schema> = LazyLock::new(|| Schema::sqlx(&MIGRATOR));

const OPS: &str = "Bearer ops:alpha";

const LIST: &str = "/internal/v1/tenants";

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
    let ids = value["tenants"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tenant| tenant["id"].as_str().unwrap().to_owned())
        .collect();
    (ids, value["next_cursor"].as_str().map(str::to_owned))
}

/// A tenant row with a fixed id, status, and creation time.
async fn tenant(pool: &PgPool, id: &str, status: &str, created: &str) {
    sqlx::query(
        "insert into tenants (id, name, status, prompt_hmac_key, created_at, updated_at)
         values ($1, $2, $3, $4, $5::timestamptz, $5::timestamptz)",
    )
    .bind(id)
    .bind(format!("Tenant {id}"))
    .bind(status)
    .bind(vec![7_u8; 32])
    .bind(created)
    .execute(pool)
    .await
    .unwrap();
}

/// Five tenants, two of them suspended. Creation times run against id order, so the list
/// order can only come from the ids.
async fn seed(pool: &PgPool) {
    for (id, status, created) in [
        ("ten_a", "active", "2026-12-01T09:00:00Z"),
        ("ten_b", "suspended", "2026-12-01T08:00:00Z"),
        ("ten_c", "active", "2026-12-01T07:00:00Z"),
        ("ten_d", "suspended", "2026-12-01T06:00:00Z"),
        ("ten_e", "active", "2026-12-01T05:00:00.123456Z"),
    ] {
        tenant(pool, id, status, created).await;
    }
}

fn invalid(message: &str, details: &str) -> String {
    format!(
        r#"{{"error":{{"code":"invalid_request","message":{},"details":{details}}}}}"#,
        serde_json::to_string(message).unwrap()
    ) + "\n"
}

#[tokio::test]
async fn the_list_pages_every_tenant_in_id_order() {
    let Some(db) = maverick_testdb::database(&SCHEMA).await else {
        return;
    };
    let pool = db.pool().await;
    seed(&pool).await;
    let seam = seam(&pool, Role::Origin);

    // The whole body: four members per tenant, in this order, and never the HMAC key.
    assert_eq!(
        get(&seam, &format!("{LIST}?limit=2")).await,
        (
            200,
            format!(
                r#"{{"tenants":[{},{}],"next_cursor":{}}}"#,
                r#"{"id":"ten_a","name":"Tenant ten_a","status":"active","created_at":"2026-12-01T09:00:00Z"}"#,
                r#"{"id":"ten_b","name":"Tenant ten_b","status":"suspended","created_at":"2026-12-01T08:00:00Z"}"#,
                serde_json::to_string(&history::encode_cursor("ten", &["ten_b"])).unwrap()
            ) + "\n"
        )
    );
    let (status, body) = get(&seam, LIST).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(
        ids(&body),
        (
            ["ten_a", "ten_b", "ten_c", "ten_d", "ten_e"]
                .map(str::to_owned)
                .to_vec(),
            None
        )
    );
    let value: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(
        value["tenants"][4]["created_at"],
        "2026-12-01T05:00:00.123456Z"
    );

    // Pages of two, following each cursor, give the same order with no gap or repeat.
    for (filter, limit, want_pages, want) in [
        ("", 2, 3, vec!["ten_a", "ten_b", "ten_c", "ten_d", "ten_e"]),
        ("", 5, 1, vec!["ten_a", "ten_b", "ten_c", "ten_d", "ten_e"]),
        ("&status=active", 1, 3, vec!["ten_a", "ten_c", "ten_e"]),
        ("&status=suspended", 1, 2, vec!["ten_b", "ten_d"]),
    ] {
        let mut seen = Vec::new();
        let mut path = format!("{LIST}?limit={limit}{filter}");
        let mut pages = 0;
        loop {
            let (status, body) = get(&seam, &path).await;
            assert_eq!(status, 200, "{path}: {body}");
            let (page, next) = ids(&body);
            assert!(page.len() <= limit, "{path}");
            seen.extend(page);
            pages += 1;
            let Some(next) = next else { break };
            path = format!("{LIST}?limit={limit}{filter}&cursor={next}");
            assert!(pages < 10, "the cursor does not advance: {path}");
        }
        assert_eq!(seen, want, "{filter} limit {limit}");
        assert_eq!(pages, want_pages, "{filter} limit {limit}");
    }

    for (query, expected) in [
        ("status=active", vec!["ten_a", "ten_c", "ten_e"]),
        ("status=suspended", vec!["ten_b", "ten_d"]),
        // A repeated name keeps its first value; an empty value is not supplied.
        ("status=suspended&status=active", vec!["ten_b", "ten_d"]),
        (
            "status=&limit=&cursor=",
            vec!["ten_a", "ten_b", "ten_c", "ten_d", "ten_e"],
        ),
        (
            "limit=200",
            vec!["ten_a", "ten_b", "ten_c", "ten_d", "ten_e"],
        ),
    ] {
        let (status, body) = get(&seam, &format!("{LIST}?{query}")).await;
        assert_eq!(status, 200, "{query}: {body}");
        let (got, next) = ids(&body);
        assert_eq!(got, expected, "{query}");
        assert_eq!(next, None, "{query}");
    }
    pool.close().await;
    db.close().await;
}

#[tokio::test]
async fn a_tenant_made_through_the_seam_lists_as_its_summary_shows_it() {
    let Some(db) = maverick_testdb::database(&SCHEMA).await else {
        return;
    };
    let pool = db.pool().await;
    let seam = seam(&pool, Role::Origin);
    assert_eq!(
        get(&seam, LIST).await,
        (200, "{\"tenants\":[],\"next_cursor\":null}\n".to_owned())
    );

    let request = Request::builder()
        .method("POST")
        .uri(LIST)
        .header("authorization", OPS)
        .body(Body::from(r#"{"name":"Acme"}"#))
        .unwrap();
    let response = seam.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status().as_u16(), 201);
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let created: Value = serde_json::from_slice(&bytes).unwrap();
    let id = created["tenant"]["id"].as_str().unwrap().to_owned();
    assert!(id.starts_with("ten_"), "{id}");

    // The entry is the summary's tenant member without updated_at.
    let (status, body) = get(&seam, LIST).await;
    assert_eq!(status, 200, "{body}");
    let mut want = created["tenant"].clone();
    want.as_object_mut().unwrap().remove("updated_at");
    let listed: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(listed["tenants"], Value::Array(vec![want]));

    let (status, body) = call(&seam, "POST", &format!("{LIST}/{id}/suspend"), Some(OPS)).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(
        ids(&get(&seam, &format!("{LIST}?status=suspended")).await.1).0,
        [id]
    );
    assert_eq!(
        ids(&get(&seam, &format!("{LIST}?status=active")).await.1).0,
        Vec::<String>::new()
    );
    pool.close().await;
    db.close().await;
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
    let batch_cursor = history::encode_cursor("bat", &["2026-12-01T00:00:00Z", "ten_a"]);
    let history_cursor = history::encode_cursor(history::KIND_RECOMMENDATION, &["ten_a"]);
    let two_fields = history::encode_cursor("ten", &["ten_a", "ten_b"]);
    for (query, body) in [
        (
            "page=2".to_owned(),
            invalid(
                r#"unknown query parameter "page""#,
                r#"{"parameter":"page"}"#,
            ),
        ),
        // The list has no since filter.
        (
            "since=2026-12-01".to_owned(),
            invalid(
                r#"unknown query parameter "since""#,
                r#"{"parameter":"since"}"#,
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
            "limit=ten".to_owned(),
            invalid(
                r#"limit "ten" must be an integer between 1 and 200"#,
                r#"{"parameter":"limit","value":"ten"}"#,
            ),
        ),
        (
            "status=deleted".to_owned(),
            invalid(
                r#"status "deleted" is not one of [active suspended]"#,
                r#"{"field":"status","value":"deleted"}"#,
            ),
        ),
        ("cursor=not-a-token".to_owned(), cursor.clone()),
        // A cursor from another endpoint, or with the wrong field count, is refused.
        (format!("cursor={batch_cursor}"), cursor.clone()),
        (format!("cursor={history_cursor}"), cursor.clone()),
        (format!("cursor={two_fields}"), cursor.clone()),
        // The first failing check wins: unknown name, limit, status, cursor.
        (
            "cursor=x&status=x&limit=x&page=1".to_owned(),
            invalid(
                r#"unknown query parameter "page""#,
                r#"{"parameter":"page"}"#,
            ),
        ),
        (
            "cursor=x&status=x&limit=x".to_owned(),
            invalid(
                r#"limit "x" must be an integer between 1 and 200"#,
                r#"{"parameter":"limit","value":"x"}"#,
            ),
        ),
        (
            "cursor=x&status=x".to_owned(),
            invalid(
                r#"status "x" is not one of [active suspended]"#,
                r#"{"field":"status","value":"x"}"#,
            ),
        ),
    ] {
        assert_eq!(
            get(&seam, &format!("{LIST}?{query}")).await,
            (422, body),
            "{query}"
        );
    }
    pool.close().await;
    db.close().await;
}

#[tokio::test]
async fn a_missing_token_is_401_and_another_method_is_the_plain_404() {
    let Some(db) = maverick_testdb::database(&SCHEMA).await else {
        return;
    };
    let pool = db.pool().await;
    seed(&pool).await;
    let seam = seam(&pool, Role::Origin);
    for token in [None, Some("Bearer ops:wrong"), Some("Bearer mm_live_x")] {
        let (status, body) = call(&seam, "GET", LIST, token).await;
        assert_eq!(status, 401, "{token:?}: {body}");
        assert!(!body.contains("ten_a"), "{body}");
    }
    let (plain_status, plain) = call(&seam, "GET", "/internal/v1/no-such-route", Some(OPS)).await;
    assert_eq!(plain_status, 404);
    for method in ["PUT", "PATCH", "DELETE"] {
        assert_eq!(
            call(&seam, method, LIST, Some(OPS)).await,
            (404, plain.clone()),
            "{method}"
        );
    }
    pool.close().await;
    db.close().await;
}

#[tokio::test]
async fn a_replica_lists_its_one_tenant() {
    let Some(db) = maverick_testdb::database(&SCHEMA).await else {
        return;
    };
    let pool = db.pool().await;
    tenant(&pool, "ten_only", "active", "2026-12-01T00:00:00Z").await;
    let seam = seam(&pool, Role::Replica);
    assert_eq!(
        get(&seam, LIST).await,
        (
            200,
            r#"{"tenants":[{"id":"ten_only","name":"Tenant ten_only","status":"active","created_at":"2026-12-01T00:00:00Z"}],"next_cursor":null}"#.to_owned()
                + "\n"
        )
    );
    // Creating a tenant is still refused on a replica.
    let (status, body) = call(&seam, "POST", LIST, Some(OPS)).await;
    assert_eq!(status, 409, "{body}");
    pool.close().await;
    db.close().await;
}
