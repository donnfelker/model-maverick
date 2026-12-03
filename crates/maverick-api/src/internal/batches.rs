//! `GET /internal/v1/batches` and `GET /internal/v1/batches/{id}` (gap plan §3.1, bead
//! model-maverick-y7zj.2.2): the nightly batch ledger on the operator listener.
//!
//! Only the benchmark kinds are batches: `nightly_smoke` and `weekly_sweep`
//! ([`JobKind::is_batch`]). Every other job kind leases rows in the same table, and the
//! endpoints never list or show those rows. A replica runs no batches, so its list is an
//! empty page.
//!
//! The list follows the pagination contract (`docs/api.md`): `limit` 1 to 200 (default
//! 50), `since`, and an opaque cursor tagged for this endpoint, so a cursor from another
//! endpoint is refused. Its parameters are checked in the history endpoints' order: an
//! unknown name, `limit`, `since`, `kind`, `status`, then `cursor`. A repeated name keeps
//! its first value, and an empty value is not supplied.
//!
//! The detail is a list entry plus, once the batch's drift report has run, a `drift`
//! block with that night's significant changes and leader changes (bead y7zj.3.7).

use axum::body::Body;
use axum::extract::{Path, Request, State};
use axum::http::{Method, Response, StatusCode};
use chrono::{DateTime, SecondsFormat, Utc};
use maverick_domain::gofmt::quote;
use maverick_domain::gojson::JsonValue;
use maverick_domain::history::{self, INVALID_CURSOR, INVALID_CURSOR_PARAMETER};
use maverick_jobs::JobKind;
use maverick_store::batches::{self, Batch, BatchCursor, BatchPageQuery};
use maverick_store::{Decimal, drift, is_not_found};
use sqlx::PgPool;

use super::{
    Handled, form_pairs, json, object, optional_string, optional_time, parse_since, pool_of,
    respond, string, time,
};
use crate::strict::invalid;
use crate::{ApiError, ApiState, ErrorCode, not_found};

/// The cursor's kind tag. A token minted by another endpoint does not decode here.
const CURSOR_KIND: &str = "bat";

/// The page size when `limit` is not supplied.
const DEFAULT_LIMIT: i32 = 50;

/// The largest `limit`.
const MAX_LIMIT: i32 = 200;

/// A batch's `status` values (the `batches` check constraint).
const STATUSES: [&str; 3] = ["running", "completed", "skipped"];

/// The benchmark kinds, in the jobs crate's order.
fn batch_kinds() -> Vec<&'static str> {
    JobKind::ALL
        .iter()
        .filter(|kind| kind.is_batch())
        .map(|kind| kind.as_str())
        .collect()
}

/// `GET /internal/v1/batches`: the ledger, newest first. Any other method is the plain 404.
pub(crate) async fn list(State(api): State<ApiState>, request: Request) -> Response<Body> {
    if request.method() != Method::GET {
        return not_found();
    }
    let query = request.uri().query().unwrap_or("").to_owned();
    respond("batch list", list_page(&api, &query).await)
}

/// `GET /internal/v1/batches/{id}`: one batch. Any other method is the plain 404.
pub(crate) async fn one(
    State(api): State<ApiState>,
    Path(id): Path<String>,
    request: Request,
) -> Response<Body> {
    if request.method() != Method::GET {
        return not_found();
    }
    respond("batch detail", detail(&api, &id).await)
}

async fn list_page(api: &ApiState, query: &str) -> Handled {
    let params = ListParams::parse(query)?;
    let db = pool_of(api)?;
    let kinds = match params.kind.as_deref() {
        Some(kind) => vec![kind],
        None => batch_kinds(),
    };
    let rows = batches::list_batches(
        db,
        &BatchPageQuery {
            kinds: &kinds,
            status: &params.status,
            since: params.since,
            cursor: params.cursor.as_ref(),
            page_limit: params.limit + 1,
        },
    )
    .await?;
    let (rows, next) = page(rows, params.limit);
    Ok(json(
        StatusCode::OK,
        &object(vec![
            (
                "batches",
                JsonValue::Array(rows.iter().map(entry).collect()),
            ),
            ("next_cursor", next),
        ]),
    ))
}

async fn detail(api: &ApiState, id: &str) -> Handled {
    let db = pool_of(api)?;
    match batches::get_batch_by_id(db, id).await {
        Ok(batch) if batch_kinds().contains(&batch.kind.as_str()) => {
            let mut body = entry(&batch);
            if let (Some(block), JsonValue::Object(members)) =
                (drift_block(db, &batch).await?, &mut body)
            {
                members.push(("drift".to_owned(), block));
            }
            Ok(json(StatusCode::OK, &body))
        }
        Ok(_) => Err(missing(id).into()),
        Err(error) if is_not_found(&error) => Err(missing(id).into()),
        Err(error) => Err(error.into()),
    }
}

/// The detail's `drift` block (bead y7zj.3.7): the counts of the night that the batch's
/// drift report covered. `None` until that report has stamped the batch, and for a batch
/// stamped before the night was recorded (migration 0017).
async fn drift_block(db: &PgPool, batch: &Batch) -> Result<Option<JsonValue>, sqlx::Error> {
    if batch.drift_reported_at.is_none() {
        return Ok(None);
    }
    let Some(night) = drift::batch_night(db, &batch.id).await? else {
        return Ok(None);
    };
    let summary = drift::night_summary(db, night).await?;
    let count = |value: i64| JsonValue::Number(value.to_string());
    Ok(Some(object(vec![
        ("night", string(&night.format("%Y-%m-%d").to_string())),
        ("significant_improved", count(summary.significant_improved)),
        ("significant_degraded", count(summary.significant_degraded)),
        ("leader_changes", count(summary.leader_changes)),
    ])))
}

/// `404 not_found`, `batch <id> does not exist`. A lease row of another job kind is the
/// same 404.
fn missing(id: &str) -> ApiError {
    ApiError::new(
        StatusCode::NOT_FOUND,
        ErrorCode::NotFound,
        format!("batch {id} does not exist"),
    )
    .detail("batch_id", id)
}

// ---- parameters ----

/// The list parameters. `kind` is `None` for both batch kinds; `status` is empty for every
/// status.
#[derive(Debug, PartialEq)]
struct ListParams {
    limit: i32,
    since: Option<DateTime<Utc>>,
    kind: Option<String>,
    status: String,
    cursor: Option<BatchCursor>,
}

impl ListParams {
    fn parse(query: &str) -> Result<Self, ApiError> {
        let mut kind = None;
        let mut status = None;
        let mut since = None;
        let mut limit = None;
        let mut cursor = None;
        for (key, value) in form_pairs(query) {
            let slot = match key.as_str() {
                "kind" => &mut kind,
                "status" => &mut status,
                "since" => &mut since,
                "limit" => &mut limit,
                "cursor" => &mut cursor,
                other => {
                    return Err(invalid(format!("unknown query parameter {}", quote(other)))
                        .detail("parameter", other));
                }
            };
            slot.get_or_insert(value);
        }
        let supplied = |value: Option<String>| value.filter(|value| !value.is_empty());
        let (kind, status) = (supplied(kind), supplied(status));
        let limit = parse_limit(supplied(limit).as_deref())?;
        let since = match supplied(since) {
            Some(raw) => Some(parse_since(&raw).ok_or_else(|| {
                invalid_param("since", &raw, "an RFC 3339 timestamp or YYYY-MM-DD date")
            })?),
            None => None,
        };
        let kinds = batch_kinds();
        if let Some(kind) = &kind
            && !kinds.contains(&kind.as_str())
        {
            return Err(not_one_of("kind", kind, &kinds));
        }
        if let Some(status) = &status
            && !STATUSES.contains(&status.as_str())
        {
            return Err(not_one_of("status", status, &STATUSES));
        }
        let cursor = match supplied(cursor) {
            Some(token) => Some(decode_cursor(&token).ok_or_else(bad_cursor)?),
            None => None,
        };
        Ok(Self {
            limit,
            since,
            kind,
            status: status.unwrap_or_default(),
            cursor,
        })
    }
}

/// `limit`: a decimal int32 in 1..=200, default 50.
pub(super) fn parse_limit(raw: Option<&str>) -> Result<i32, ApiError> {
    let Some(raw) = raw else {
        return Ok(DEFAULT_LIMIT);
    };
    raw.parse::<i32>()
        .ok()
        .filter(|limit| (1..=MAX_LIMIT).contains(limit))
        .ok_or_else(|| invalid_param("limit", raw, "an integer between 1 and 200"))
}

/// `<param> "<raw>" must be <want>`, details `{"parameter","value"}`.
fn invalid_param(param: &str, raw: &str, want: &str) -> ApiError {
    invalid(format!("{param} {} must be {want}", quote(raw)))
        .detail("parameter", param)
        .detail("value", raw)
}

/// `<field> "<value>" is not one of [a b]`, details `{"field","value"}`.
pub(super) fn not_one_of(field: &str, value: &str, allowed: &[&str]) -> ApiError {
    invalid(format!(
        "{field} {} is not one of [{}]",
        quote(value),
        allowed.join(" ")
    ))
    .detail("field", field)
    .detail("value", value)
}

pub(super) fn bad_cursor() -> ApiError {
    invalid(INVALID_CURSOR).detail("parameter", INVALID_CURSOR_PARAMETER)
}

// ---- cursor ----

/// The keyset after `batch`: its creation time (microseconds, as Postgres stores it) and
/// its id.
fn encode_cursor(batch: &Batch) -> String {
    let created_at = batch
        .created_at
        .to_rfc3339_opts(SecondsFormat::Micros, true);
    history::encode_cursor(CURSOR_KIND, &[&created_at, &batch.id])
}

fn decode_cursor(token: &str) -> Option<BatchCursor> {
    let fields = history::decode_cursor(token, CURSOR_KIND, 2).ok()?;
    let created_at = DateTime::parse_from_rfc3339(&fields[0]).ok()?;
    Some(BatchCursor {
        created_at: created_at.with_timezone(&Utc),
        id: fields[1].clone(),
    })
}

/// At most `limit` rows from `limit + 1`, and the cursor of the last one when the extra
/// row came back (else `null`).
fn page(mut rows: Vec<Batch>, limit: i32) -> (Vec<Batch>, JsonValue) {
    let limit = usize::try_from(limit).unwrap_or(0);
    if rows.len() <= limit {
        return (rows, JsonValue::Null);
    }
    rows.truncate(limit);
    let next = rows.last().map_or(JsonValue::Null, |last| {
        JsonValue::String(encode_cursor(last))
    });
    (rows, next)
}

// ---- body ----

/// One batch: identity and status, then the lease, the ledger counts and spend, the
/// refusal reason, and each chain stage's time (`null` until the stage ran). The list and
/// the detail return this object, and `maverick batch status --json` prints it.
pub fn entry(batch: &Batch) -> JsonValue {
    object(vec![
        ("id", string(&batch.id)),
        ("kind", string(&batch.kind)),
        ("window", string(&batch.batch_window)),
        ("status", string(&batch.status)),
        ("attempt", integer(batch.attempt)),
        ("created_at", time(batch.created_at)),
        ("started_at", optional_time(batch.started_at)),
        ("completed_at", optional_time(batch.completed_at)),
        ("updated_at", time(batch.updated_at)),
        (
            "lease",
            object(vec![
                ("owner", optional_string(batch.lease_owner.as_deref())),
                ("expires_at", optional_time(batch.lease_expires_at)),
                ("heartbeat_at", optional_time(batch.heartbeat_at)),
            ]),
        ),
        (
            "cells",
            object(vec![
                ("planned", integer(batch.cells_planned)),
                ("skipped", integer(batch.cells_skipped)),
            ]),
        ),
        (
            "runs",
            object(vec![
                ("ok", integer(batch.runs_ok)),
                ("failed", integer(batch.runs_failed)),
                ("timeout", integer(batch.runs_timeout)),
                ("parse_failure", integer(batch.runs_parse_failure)),
            ]),
        ),
        (
            "spend",
            object(vec![
                (
                    "projected_usd",
                    batch.projected_usd.map_or(JsonValue::Null, usd),
                ),
                ("actual_usd", usd(batch.actual_usd)),
                ("judge_usd", usd(batch.judge_usd)),
            ]),
        ),
        (
            "refusal_reason",
            optional_string(batch.refusal_reason.as_deref()),
        ),
        (
            "chain",
            object(vec![
                ("rebuilt_at", optional_time(batch.rebuilt_at)),
                (
                    "regression_scanned_at",
                    optional_time(batch.regression_scanned_at),
                ),
                ("calibrated_at", optional_time(batch.calibrated_at)),
                ("drift_reported_at", optional_time(batch.drift_reported_at)),
                ("exported_at", optional_time(batch.exported_at)),
            ]),
        ),
    ])
}

fn integer(value: i32) -> JsonValue {
    JsonValue::Number(value.to_string())
}

/// A ledger amount as an exact JSON number, without trailing zeros (`numeric` keeps them).
fn usd(value: Decimal) -> JsonValue {
    JsonValue::Number(value.normalize().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    /// The refusal's message, after checking it is `422 invalid_request`.
    fn refused(query: &str) -> String {
        let error = ListParams::parse(query).unwrap_err();
        assert_eq!(error.status, StatusCode::UNPROCESSABLE_ENTITY, "{query}");
        assert_eq!(error.code, ErrorCode::InvalidRequest, "{query}");
        error.message
    }

    #[test]
    fn the_batch_kinds_come_from_the_jobs_crate() {
        assert_eq!(batch_kinds(), ["nightly_smoke", "weekly_sweep"]);
    }

    #[test]
    fn defaults_and_filters() {
        assert_eq!(
            ListParams::parse("").unwrap(),
            ListParams {
                limit: 50,
                since: None,
                kind: None,
                status: String::new(),
                cursor: None,
            }
        );
        let params = ListParams::parse(
            "kind=weekly_sweep&status=completed&since=2026-12-01&limit=200&kind=nightly_smoke",
        )
        .unwrap();
        assert_eq!(params.kind.as_deref(), Some("weekly_sweep"));
        assert_eq!(params.status, "completed");
        assert_eq!(
            params.since,
            Some(Utc.with_ymd_and_hms(2026, 12, 1, 0, 0, 0).unwrap())
        );
        assert_eq!(params.limit, 200);
        // An empty value is not supplied.
        assert_eq!(
            ListParams::parse("kind=&status=&limit=&since=&cursor=").unwrap(),
            ListParams::parse("").unwrap()
        );
        assert_eq!(ListParams::parse("limit=1").unwrap().limit, 1);
    }

    #[test]
    fn checks_run_in_the_history_order() {
        // Unknown name first, then limit, since, kind, status, cursor.
        let all_bad = "cursor=x&status=x&kind=x&since=x&limit=0";
        let first = refused;
        assert_eq!(
            first(&format!("{all_bad}&extra=1")),
            r#"unknown query parameter "extra""#
        );
        assert_eq!(
            first(all_bad),
            r#"limit "0" must be an integer between 1 and 200"#
        );
        assert_eq!(
            first("cursor=x&status=x&kind=x&since=x"),
            r#"since "x" must be an RFC 3339 timestamp or YYYY-MM-DD date"#
        );
        assert_eq!(
            first("cursor=x&status=x&kind=x"),
            r#"kind "x" is not one of [nightly_smoke weekly_sweep]"#
        );
        assert_eq!(
            first("cursor=x&status=x"),
            r#"status "x" is not one of [running completed skipped]"#
        );
        assert_eq!(first("cursor=x"), INVALID_CURSOR);
        for limit in ["201", "-1", "abc", "1.5", "2147483648"] {
            assert_eq!(
                refused(&format!("limit={limit}")),
                format!(r#"limit "{limit}" must be an integer between 1 and 200"#)
            );
        }
        // Another job kind is not a batch kind.
        assert_eq!(
            refused("kind=aggregate_rebuild"),
            r#"kind "aggregate_rebuild" is not one of [nightly_smoke weekly_sweep]"#
        );
        let error = ListParams::parse("status=failed").unwrap_err();
        assert_eq!(error.details["field"], "status");
        assert_eq!(error.details["value"], "failed");
    }

    fn batch(id: &str, created_at: DateTime<Utc>) -> Batch {
        Batch {
            id: id.to_owned(),
            kind: "nightly_smoke".to_owned(),
            batch_window: "2026-12-02".to_owned(),
            status: "completed".to_owned(),
            lease_owner: None,
            lease_expires_at: None,
            heartbeat_at: None,
            attempt: 1,
            completed_at: None,
            created_at,
            updated_at: created_at,
            started_at: None,
            cells_planned: 0,
            cells_skipped: 0,
            runs_ok: 0,
            runs_failed: 0,
            runs_timeout: 0,
            runs_parse_failure: 0,
            projected_usd: None,
            actual_usd: Decimal::ZERO,
            judge_usd: Decimal::ZERO,
            refusal_reason: None,
            rebuilt_at: None,
            regression_scanned_at: None,
            calibrated_at: None,
            drift_reported_at: None,
            exported_at: None,
        }
    }

    #[test]
    fn the_cursor_round_trips_to_the_microsecond_and_is_endpoint_tagged() {
        let at = Utc.with_ymd_and_hms(2026, 12, 2, 7, 0, 1).unwrap()
            + chrono::Duration::microseconds(123_456);
        let token = encode_cursor(&batch("bat_01J", at));
        let cursor = decode_cursor(&token).unwrap();
        assert_eq!(cursor.created_at, at);
        assert_eq!(cursor.id, "bat_01J");
        assert_eq!(
            ListParams::parse(&format!("cursor={token}"))
                .unwrap()
                .cursor,
            Some(cursor)
        );
        // A history cursor, a bare id, and a short token are all refused.
        for token in [
            history::encode_cursor(history::KIND_RECOMMENDATION, &["rec_1"]),
            history::encode_cursor(CURSOR_KIND, &["bat_01J"]),
            history::encode_cursor(CURSOR_KIND, &["yesterday", "bat_01J"]),
            "bat_01J".to_owned(),
        ] {
            assert!(decode_cursor(&token).is_none(), "{token}");
        }
    }

    #[test]
    fn a_page_mints_a_cursor_only_when_the_extra_row_came_back() {
        let at = Utc.with_ymd_and_hms(2026, 12, 2, 0, 0, 0).unwrap();
        let rows = |n: usize| (0..n).map(|i| batch(&format!("bat_{i}"), at)).collect();
        let (kept, next) = page(rows(2), 2);
        assert_eq!(kept.len(), 2);
        assert_eq!(next, JsonValue::Null);
        let (kept, next) = page(rows(3), 2);
        assert_eq!(kept.len(), 2);
        let JsonValue::String(token) = next else {
            panic!("no cursor");
        };
        assert_eq!(decode_cursor(&token).unwrap().id, "bat_1");
    }

    #[test]
    fn amounts_are_exact_numbers_without_trailing_zeros() {
        use std::str::FromStr;
        let number = |text: &str| usd(Decimal::from_str(text).unwrap());
        assert_eq!(number("1.2300000"), JsonValue::Number("1.23".to_owned()));
        assert_eq!(
            number("0.0000001"),
            JsonValue::Number("0.0000001".to_owned())
        );
        assert_eq!(number("0.000000"), JsonValue::Number("0".to_owned()));
        assert_eq!(number("12"), JsonValue::Number("12".to_owned()));
    }
}
