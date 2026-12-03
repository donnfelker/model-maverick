//! `X-Maverick-Acting-Party` on the seam (v1.1 spec §4.4, D54; bead model-maverick-y7zj.5.4).
//!
//! A seam request may name the person or system behind it. Each provisioning audit line
//! then carries the value verbatim as `acting_party`, right after `actor`. Without the
//! header the line is exactly what it was. A value over 200 characters is
//! `422 invalid_request` before the handler runs, so nothing is written. The value goes
//! nowhere else: no span attribute and no other log field carries it.

use std::sync::{Arc, LazyLock, Mutex};

use axum::Router;
use axum::body::Body;
use axum::http::Request;
use http_body_util::BodyExt;
use maverick_api::{
    ACTING_PARTY_HEADER, ApiState, AuthState, HealthState, PgAuthBackend, RateLimiter,
    internal_router_with,
};
use maverick_domain::keys;
use maverick_store::catalog::{NewModelColumn, create_model_column};
use maverick_store::{JsonRawValue, MIGRATOR};
use maverick_testdb::Schema;
use serde_json::Value;
use sqlx::PgPool;
use tower::ServiceExt;
use tracing::field::{Field, Visit};
use tracing::span::{Attributes, Id, Record};
use tracing::{Event, Subscriber};
use tracing_subscriber::layer::{Context, Layer, SubscriberExt};

static SCHEMA: LazyLock<Schema> = LazyLock::new(|| Schema::sqlx(&MIGRATOR));

const OPS: &str = "Bearer ops:alpha";
const PARTY: &str = "user_01JACTINGPARTYTEST@acct_01KACTINGPARTYTEST";

/// What a subscriber saw: one entry per event or span, with its fields in order.
#[derive(Debug, Clone)]
enum Seen {
    Event {
        message: String,
        fields: Vec<(String, String)>,
    },
    Span {
        name: String,
        fields: Vec<(String, String)>,
    },
}

#[derive(Clone, Default)]
struct Everything(Arc<Mutex<Vec<Seen>>>);

#[derive(Default)]
struct Fields {
    message: String,
    fields: Vec<(String, String)>,
}

impl Visit for Fields {
    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" {
            self.message = format!("{value:?}");
        } else {
            self.fields
                .push((field.name().to_owned(), format!("{value:?}")));
        }
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        if field.name() == "message" {
            self.message = value.to_owned();
        } else {
            self.fields
                .push((field.name().to_owned(), value.to_owned()));
        }
    }
}

impl<S: Subscriber> Layer<S> for Everything {
    fn on_new_span(&self, attrs: &Attributes<'_>, _id: &Id, _ctx: Context<'_, S>) {
        let mut fields = Fields::default();
        attrs.record(&mut fields);
        self.0.lock().unwrap().push(Seen::Span {
            name: attrs.metadata().name().to_owned(),
            fields: fields.fields,
        });
    }

    fn on_record(&self, _id: &Id, values: &Record<'_>, _ctx: Context<'_, S>) {
        let mut fields = Fields::default();
        values.record(&mut fields);
        self.0.lock().unwrap().push(Seen::Span {
            name: "(record)".to_owned(),
            fields: fields.fields,
        });
    }

    fn on_event(&self, event: &Event<'_>, _ctx: Context<'_, S>) {
        let mut fields = Fields::default();
        event.record(&mut fields);
        self.0.lock().unwrap().push(Seen::Event {
            message: fields.message,
            fields: fields.fields,
        });
    }
}

impl Everything {
    fn seen(&self) -> Vec<Seen> {
        self.0.lock().unwrap().clone()
    }

    /// Every audit line's fields, in order.
    fn audits(&self) -> Vec<Vec<(String, String)>> {
        self.seen()
            .into_iter()
            .filter_map(|seen| match seen {
                Seen::Event { message, fields } if message == "internal provisioning write" => {
                    Some(fields)
                }
                _ => None,
            })
            .collect()
    }
}

/// See `tests/internal.rs`: a global dispatcher keeps tracing from caching a callsite as
/// `never` before this test's scoped subscriber registers (bead 3bgl).
fn every_callsite_enabled() {
    static GLOBAL: std::sync::Once = std::sync::Once::new();
    GLOBAL.call_once(|| {
        let _ = tracing::subscriber::set_global_default(tracing_subscriber::registry());
    });
}

macro_rules! db {
    () => {{
        every_callsite_enabled();
        let Some(db) = maverick_testdb::database(&SCHEMA).await else {
            return;
        };
        db
    }};
}

fn seam(pool: &PgPool) -> Router {
    let auth = AuthState::new(
        Arc::new(PgAuthBackend::new(pool.clone())),
        keys::parse_internal_tokens("ops:alpha").unwrap(),
        RateLimiter::new(1000),
    );
    let api = ApiState::with_health(pool.clone(), HealthState::detached());
    internal_router_with(auth, api)
}

async fn send(
    seam: &Router,
    method: &str,
    path: &str,
    party: Option<&str>,
    body: &str,
) -> (u16, String) {
    let mut request = Request::builder()
        .method(method)
        .uri(path)
        .header("authorization", OPS);
    if let Some(party) = party {
        request = request.header(ACTING_PARTY_HEADER, party);
    }
    let response = seam
        .clone()
        .oneshot(request.body(Body::from(body.to_owned())).unwrap())
        .await
        .unwrap();
    let status = response.status().as_u16();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (status, String::from_utf8(bytes.to_vec()).unwrap())
}

async fn active_column(pool: &PgPool) {
    let empty = JsonRawValue::from_string("{}".to_owned()).unwrap();
    create_model_column(
        pool,
        &NewModelColumn {
            id: "col_a",
            provider: "anthropic",
            model_id: "model-a",
            endpoint: "direct",
            settings: &empty,
            status: "active",
            pricing: &empty,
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

/// Runs one of each kind of seam write as `party`: the provision paths (tenant create,
/// key issue and revoke) and the handler paths (suspend, activate, limits). Returns the
/// audit lines they wrote, in order.
async fn writes(seam: &Router, name: &str, party: Option<&str>) -> Vec<Vec<(String, String)>> {
    let everything = Everything::default();
    let _guard =
        tracing::subscriber::set_default(tracing_subscriber::registry().with(everything.clone()));

    let body = serde_json::json!({ "name": name }).to_string();
    let (status, text) = send(seam, "POST", "/internal/v1/tenants", party, &body).await;
    assert_eq!(status, 201, "{text}");
    let tenant: Value = serde_json::from_str(&text).unwrap();
    let id = tenant["tenant"]["id"].as_str().unwrap().to_owned();
    let (status, text) = send(
        seam,
        "POST",
        &format!("/internal/v1/tenants/{id}/api-keys"),
        party,
        r#"{"name":"app"}"#,
    )
    .await;
    assert_eq!(status, 201, "{text}");
    let key: Value = serde_json::from_str(&text).unwrap();
    let key_id = key["id"].as_str().unwrap().to_owned();
    for (method, path, body) in [
        ("POST", format!("/internal/v1/tenants/{id}/suspend"), ""),
        ("POST", format!("/internal/v1/tenants/{id}/activate"), ""),
        (
            "PUT",
            format!("/internal/v1/tenants/{id}/limits"),
            r#"{"classification_daily_quota":5}"#,
        ),
        ("DELETE", format!("/internal/v1/api-keys/{key_id}"), ""),
    ] {
        let (status, text) = send(seam, method, &path, party, body).await;
        assert_eq!(status, 200, "{method} {path}: {text}");
    }
    everything.audits()
}

fn names(fields: &[(String, String)]) -> Vec<&str> {
    fields.iter().map(|(name, _)| name.as_str()).collect()
}

/// DIVERGENCE: D54. Every audit line records the acting party verbatim, right after
/// `actor`. Without the header, or with an empty one, the line has no such field.
#[tokio::test]
async fn every_seam_write_audits_the_acting_party_beside_the_actor() {
    let db = db!();
    let pool = db.pool().await;
    active_column(&pool).await;
    let seam = seam(&pool);

    let named = writes(&seam, "Named", Some(PARTY)).await;
    let plain = writes(&seam, "Plain", None).await;
    let empty = writes(&seam, "Blank", Some("")).await;

    assert_eq!(named.len(), 6, "{named:?}");
    assert_eq!(plain.len(), 6, "{plain:?}");
    assert_eq!(empty.len(), 6, "{empty:?}");
    for (with, without) in named.iter().zip(&plain) {
        // The same line, with `acting_party` inserted after `audit` and `actor`.
        let mut expected = names(without);
        expected.insert(2, "acting_party");
        assert_eq!(names(with), expected);
        assert_eq!(&with[..2], &without[..2]);
        assert_eq!(with[2], ("acting_party".to_owned(), PARTY.to_owned()));
        assert_eq!(with[1], ("actor".to_owned(), "ops".to_owned()));
        assert!(!names(without).contains(&"acting_party"), "{without:?}");
    }
    // An empty header is no header.
    for (blank, without) in empty.iter().zip(&plain) {
        assert_eq!(names(blank), names(without));
    }
    let named_actions: Vec<&str> = named
        .iter()
        .map(|fields| {
            fields
                .iter()
                .find(|(name, _)| name == "action")
                .map(|(_, value)| value.as_str())
                .unwrap()
        })
        .collect();
    assert_eq!(
        named_actions,
        [
            "tenant.create",
            "api_key.issue",
            "tenant.suspend",
            "tenant.activate",
            "tenant.limits.replace",
            "api_key.revoke",
        ]
    );
}

/// DIVERGENCE: D54. Over 200 characters is `422 invalid_request` on every route, after the
/// token check and before the handler, so nothing is written or audited. 200 characters
/// pass, however many bytes they take.
#[tokio::test]
async fn an_overlong_acting_party_is_refused_and_writes_nothing() {
    let db = db!();
    let pool = db.pool().await;
    active_column(&pool).await;
    let seam = seam(&pool);
    let everything = Everything::default();
    let _guard =
        tracing::subscriber::set_default(tracing_subscriber::registry().with(everything.clone()));

    let refused = "{\"error\":{\"code\":\"invalid_request\",\"message\":\"X-Maverick-Acting-Party must be text of at most 200 characters\",\"details\":{\"header\":\"X-Maverick-Acting-Party\"}}}\n";
    let too_long = "x".repeat(201);
    for (method, path, body) in [
        ("POST", "/internal/v1/tenants", r#"{"name":"Acme"}"#),
        ("GET", "/internal/v1/alerts", ""),
        ("GET", "/internal/v1/tenants/ten_missing", ""),
        ("POST", "/internal/v1/no-such-route", ""),
    ] {
        assert_eq!(
            send(&seam, method, path, Some(&too_long), body).await,
            (422, refused.to_owned()),
            "{method} {path}"
        );
    }
    let tenants: i64 = sqlx::query_scalar("select count(*) from tenants")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(tenants, 0);
    assert!(everything.audits().is_empty());

    let longest = "ü".repeat(200);
    let (status, text) = send(
        &seam,
        "POST",
        "/internal/v1/tenants",
        Some(&longest),
        r#"{"name":"Acme"}"#,
    )
    .await;
    assert_eq!(status, 201, "{text}");
    let audits = everything.audits();
    assert_eq!(audits.len(), 1);
    assert_eq!(audits[0][2], ("acting_party".to_owned(), longest.clone()));
}

/// DIVERGENCE: D54. The acting party appears in the audit line's `acting_party` field and
/// nowhere else: no span attribute (the request span keeps its allowlist) and no other
/// event field.
#[tokio::test]
async fn the_acting_party_reaches_only_the_audit_field() {
    let db = db!();
    let pool = db.pool().await;
    active_column(&pool).await;
    let seam = seam(&pool);
    let everything = Everything::default();
    let _guard =
        tracing::subscriber::set_default(tracing_subscriber::registry().with(everything.clone()));

    let (status, text) = send(
        &seam,
        "POST",
        "/internal/v1/tenants",
        Some(PARTY),
        r#"{"name":"Acme"}"#,
    )
    .await;
    assert_eq!(status, 201, "{text}");

    let seen = everything.seen();
    let mut carried = Vec::new();
    for entry in &seen {
        match entry {
            Seen::Span { name, fields } => {
                for (field, value) in fields {
                    assert!(
                        !value.contains(PARTY),
                        "span {name} field {field} carries the acting party"
                    );
                }
            }
            Seen::Event { message, fields } => {
                assert!(!message.contains(PARTY), "{message}");
                for (field, value) in fields {
                    if value.contains(PARTY) {
                        carried.push((message.clone(), field.clone(), value.clone()));
                    }
                }
            }
        }
    }
    assert_eq!(
        carried,
        [(
            "internal provisioning write".to_owned(),
            "acting_party".to_owned(),
            PARTY.to_owned()
        )]
    );
    assert!(
        seen.iter().any(|entry| matches!(entry, Seen::Span { .. })),
        "the request span was seen, so the span check ran"
    );
}

/// DIVERGENCE: D54. The rendered JSON audit line (the test-support capture renders the
/// engine's log shape, with sorted keys) carries `acting_party` verbatim, quotes and
/// backslashes included. The `request` line for the same call does not carry it, and no
/// other line does. The field order is checked by the first test here and by
/// `maverick::logging`'s `audit_lines_carry_counts_and_json_fields`.
#[tokio::test]
async fn the_rendered_audit_line_carries_the_acting_party_verbatim() {
    let db = db!();
    let pool = db.pool().await;
    active_column(&pool).await;
    let seam = seam(&pool);
    let party = r#"user_01J "quoted" \ back@acct_01K"#;
    let capture = test_support::init_test_tracing();

    let (status, text) = send(
        &seam,
        "POST",
        "/internal/v1/tenants",
        Some(party),
        r#"{"name":"Acme"}"#,
    )
    .await;
    assert_eq!(status, 201, "{text}");

    let lines = capture.captured_lines();
    let audit: Vec<&String> = lines
        .iter()
        .filter(|line| line.contains(r#""msg":"internal provisioning write""#))
        .collect();
    assert_eq!(audit.len(), 1, "{lines:#?}");
    let line: Value = serde_json::from_str(audit[0]).unwrap();
    assert_eq!(line["audit"], true);
    assert_eq!(line["actor"], "ops");
    assert_eq!(line["acting_party"], party);
    assert_eq!(line["action"], "tenant.create");

    let request: Vec<&String> = lines
        .iter()
        .filter(|line| line.contains(r#""msg":"request""#))
        .collect();
    assert_eq!(request.len(), 1, "{lines:#?}");
    assert!(!request[0].contains("acting_party"), "{}", request[0]);
    assert!(!request[0].contains("user_01J"), "{}", request[0]);
    assert_eq!(
        lines
            .iter()
            .filter(|line| line.contains("user_01J"))
            .count(),
        1,
        "{lines:#?}"
    );
}
