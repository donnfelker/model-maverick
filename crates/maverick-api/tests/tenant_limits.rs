//! Per-tenant limits (v1.1 spec §4.2; D57; bead model-maverick-y7zj.5.2) on real
//! Postgres: `PUT /internal/v1/tenants/{id}/limits` with `rpm` and
//! `history_retention_days` beside the D4 classifier quota (set, keep, clear, each 422),
//! and the public rate limiter using a tenant's override for every key of that tenant.

use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, LazyLock};

use axum::Router;
use axum::body::Body;
use axum::http::Request;
use http_body_util::BodyExt;
use maverick_api::{
    ApiState, AuthState, Clock, HealthState, InternalSettings, PgAuthBackend, RateLimiter,
    internal_router_with, public_router_with,
};
use maverick_domain::keys;
use maverick_store::MIGRATOR;
use maverick_testdb::Schema;
use serde_json::Value;
use sqlx::PgPool;
use tower::ServiceExt;

static SCHEMA: LazyLock<Schema> = LazyLock::new(|| Schema::sqlx(&MIGRATOR));

const OPS: &str = "Bearer ops:alpha";

/// The limiter's configured limit in these tests: `ratelimit.rpm`.
const RPM: u32 = 1000;

/// A limiter clock that stays inside one minute, so no window resets mid-test.
struct Frozen(AtomicI64);

impl Clock for Frozen {
    fn unix_seconds(&self) -> i64 {
        self.0.load(Ordering::SeqCst)
    }
}

struct Routers {
    internal: Router,
    public: Router,
}

fn routers(pool: &PgPool) -> Routers {
    let auth = AuthState::new(
        Arc::new(PgAuthBackend::new(pool.clone())),
        keys::parse_internal_tokens("ops:alpha").unwrap(),
        RateLimiter::with_clock(RPM, Arc::new(Frozen(AtomicI64::new(1_764_756_000)))),
    );
    let api = ApiState::with_health(pool.clone(), HealthState::detached()).with_internal(
        InternalSettings {
            default_rpm: RPM,
            default_history_retention_days: 365,
            default_classification_quota: 1000,
            ..InternalSettings::default()
        },
    );
    Routers {
        internal: internal_router_with(auth.clone(), api.clone()),
        public: public_router_with(auth, api),
    }
}

/// Status, body, and the `X-RateLimit-Limit` and `X-RateLimit-Remaining` headers.
async fn send(
    router: &Router,
    method: &str,
    path: &str,
    authorization: &str,
    body: &str,
) -> (u16, String, Option<String>, Option<String>) {
    let request = Request::builder()
        .method(method)
        .uri(path)
        .header("authorization", authorization)
        .header("content-type", "application/json")
        .body(Body::from(body.to_owned()))
        .unwrap();
    let response = router.clone().oneshot(request).await.unwrap();
    let status = response.status().as_u16();
    let header = |name: &str| {
        response
            .headers()
            .get(name)
            .map(|value| value.to_str().unwrap().to_owned())
    };
    let (limit, remaining) = (header("x-ratelimit-limit"), header("x-ratelimit-remaining"));
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (
        status,
        String::from_utf8(bytes.to_vec()).unwrap(),
        limit,
        remaining,
    )
}

async fn ops(routers: &Routers, method: &str, path: &str, body: &str) -> (u16, String) {
    let (status, body, ..) = send(&routers.internal, method, path, OPS, body).await;
    (status, body)
}

async fn create_tenant(routers: &Routers, name: &str) -> String {
    let (status, body) = ops(
        routers,
        "POST",
        "/internal/v1/tenants",
        &format!(r#"{{"name":"{name}"}}"#),
    )
    .await;
    assert_eq!(status, 201, "{body}");
    let created: Value = serde_json::from_str(&body).unwrap();
    created["tenant"]["id"].as_str().unwrap().to_owned()
}

/// A raw API key for the tenant.
async fn issue_key(routers: &Routers, tenant: &str) -> String {
    let (status, body) = ops(
        routers,
        "POST",
        &format!("/internal/v1/tenants/{tenant}/api-keys"),
        r#"{"name":"app"}"#,
    )
    .await;
    assert_eq!(status, 201, "{body}");
    let issued: Value = serde_json::from_str(&body).unwrap();
    issued["key"].as_str().unwrap().to_owned()
}

fn effective(rpm: u32, days: u32, quota: u32) -> String {
    format!(
        r#"{{"rpm":{rpm},"history_retention_days":{days},"classification_daily_quota":{quota}}}"#
    ) + "\n"
}

fn invalid(message: &str, details: &str) -> String {
    format!(
        r#"{{"error":{{"code":"invalid_request","message":{},"details":{details}}}}}"#,
        serde_json::to_string(message).unwrap()
    ) + "\n"
}

#[tokio::test]
async fn the_limits_put_sets_keeps_and_clears_each_override() {
    let Some(db) = maverick_testdb::database(&SCHEMA).await else {
        return;
    };
    let pool = db.pool().await;
    let routers = routers(&pool);
    let id = create_tenant(&routers, "Limits").await;
    let path = format!("/internal/v1/tenants/{id}/limits");

    for (body, want) in [
        // Nothing set: the config defaults.
        ("{}", effective(RPM, 365, 1000)),
        (
            r#"{"rpm":120,"history_retention_days":30}"#,
            effective(120, 30, 1000),
        ),
        // An absent field keeps its override.
        ("{}", effective(120, 30, 1000)),
        (r#"{"classification_daily_quota":0}"#, effective(120, 30, 0)),
        // null clears one override and leaves the others.
        (r#"{"rpm":null}"#, effective(RPM, 30, 0)),
        (
            r#"{"history_retention_days":null,"classification_daily_quota":null}"#,
            effective(RPM, 365, 1000),
        ),
        // The bounds are inclusive.
        (
            r#"{"rpm":1,"history_retention_days":3650}"#,
            effective(1, 3650, 1000),
        ),
        (
            r#"{"rpm":10000,"history_retention_days":30}"#,
            effective(10000, 30, 1000),
        ),
        // Go's decoder matches a field name without regard to case.
        (r#"{"RPM":7}"#, effective(7, 30, 1000)),
    ] {
        assert_eq!(
            ops(&routers, "PUT", &path, body).await,
            (200, want),
            "{body}"
        );
    }
    pool.close().await;
    db.close().await;
}

#[tokio::test]
async fn every_bad_limit_is_422_and_changes_nothing() {
    let Some(db) = maverick_testdb::database(&SCHEMA).await else {
        return;
    };
    let pool = db.pool().await;
    let routers = routers(&pool);
    let id = create_tenant(&routers, "Bounds").await;
    let path = format!("/internal/v1/tenants/{id}/limits");
    let (status, _) = ops(
        &routers,
        "PUT",
        &path,
        r#"{"rpm":60,"history_retention_days":90,"classification_daily_quota":10}"#,
    )
    .await;
    assert_eq!(status, 200);

    let rpm = invalid("rpm must be between 1 and 10000", r#"{"field":"rpm"}"#);
    let days = invalid(
        "history_retention_days must be between 30 and 3650",
        r#"{"field":"history_retention_days"}"#,
    );
    let quota = invalid(
        "classification_daily_quota must be at least 0",
        r#"{"field":"classification_daily_quota"}"#,
    );
    let malformed = |message: &str| invalid(&format!("malformed request body: {message}"), "{}");
    for (body, want) in [
        (r#"{"rpm":0}"#, rpm.clone()),
        (r#"{"rpm":10001}"#, rpm.clone()),
        (r#"{"rpm":-5}"#, rpm.clone()),
        (r#"{"history_retention_days":29}"#, days.clone()),
        (r#"{"history_retention_days":3651}"#, days.clone()),
        (r#"{"classification_daily_quota":-1}"#, quota.clone()),
        // The bounds are checked in the order rpm, history_retention_days, quota,
        // whatever the body's order.
        (
            r#"{"classification_daily_quota":-1,"history_retention_days":1,"rpm":0}"#,
            rpm.clone(),
        ),
        (
            r#"{"classification_daily_quota":-1,"history_retention_days":1}"#,
            days.clone(),
        ),
        // A value that is not an int32, or an unknown field, fails the decode first.
        (
            r#"{"rpm":"fast"}"#,
            malformed(
                "json: cannot unmarshal string into Go struct field limitsRequest.rpm of type int32",
            ),
        ),
        (
            r#"{"rpm":0,"history_retention_days":1.5}"#,
            malformed(
                "json: cannot unmarshal number 1.5 into Go struct field limitsRequest.history_retention_days of type int32",
            ),
        ),
        (
            r#"{"rpm":5,"burst":10}"#,
            malformed(r#"json: unknown field "burst""#),
        ),
    ] {
        assert_eq!(
            ops(&routers, "PUT", &path, body).await,
            (422, want),
            "{body}"
        );
    }
    // Nothing was written: the overrides are the ones set first.
    assert_eq!(
        ops(&routers, "PUT", &path, "{}").await,
        (200, effective(60, 90, 10))
    );
    pool.close().await;
    db.close().await;
}

#[tokio::test]
async fn a_tenant_rpm_override_limits_each_of_its_keys() {
    let Some(db) = maverick_testdb::database(&SCHEMA).await else {
        return;
    };
    let pool = db.pool().await;
    let routers = routers(&pool);
    let limited = create_tenant(&routers, "Limited").await;
    let other = create_tenant(&routers, "Other").await;
    let (first, second) = (
        issue_key(&routers, &limited).await,
        issue_key(&routers, &limited).await,
    );
    let unlimited = issue_key(&routers, &other).await;
    let (status, _) = ops(
        &routers,
        "PUT",
        &format!("/internal/v1/tenants/{limited}/limits"),
        r#"{"rpm":2}"#,
    )
    .await;
    assert_eq!(status, 200);

    let get = |key: String| {
        let public = routers.public.clone();
        async move {
            let (status, _, limit, remaining) =
                send(&public, "GET", "/v1/models", &format!("Bearer {key}"), "").await;
            (status, limit, remaining)
        }
    };
    let some = |text: &str| Some(text.to_owned());
    // Two requests a minute for each of the tenant's keys; the third is 429.
    assert_eq!(get(first.clone()).await, (200, some("2"), some("1")));
    assert_eq!(get(first.clone()).await, (200, some("2"), some("0")));
    assert_eq!(get(first.clone()).await, (429, some("2"), some("0")));
    assert_eq!(get(second.clone()).await, (200, some("2"), some("1")));
    // Another tenant keeps the configured limit.
    for left in ["999", "998", "997"] {
        assert_eq!(
            get(unlimited.clone()).await,
            (200, some("1000"), some(left))
        );
    }
    // Clearing the override restores the configured limit on the next request, and the
    // key's count for this minute carries over.
    let (status, _) = ops(
        &routers,
        "PUT",
        &format!("/internal/v1/tenants/{limited}/limits"),
        r#"{"rpm":null}"#,
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(get(first).await, (200, some("1000"), some("996")));
    pool.close().await;
    db.close().await;
}
