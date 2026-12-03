//! `GET /internal/v1/tenants` (v1.1 spec §4.3, bead model-maverick-y7zj.5.3): every tenant
//! on the install, for the web app's daily reconciliation (v1.1 §3.4).
//!
//! The list is summary-only: each entry is `{id, name, status, created_at}`. Pools,
//! weights, constraints, and keys stay on `GET /internal/v1/tenants/{id}`, and the
//! prompt-HMAC key is never read. Tenants come in id order. Ids are `ten_<ulid>`, so this
//! is creation order, and a tenant created during a walk shows up on a later page. A
//! replica lists its one tenant.
//!
//! The list follows the pagination contract (`docs/api.md`): `limit` 1 to 200 (default
//! 50) and an opaque cursor tagged for this endpoint, so a cursor from another endpoint is
//! refused. `status` is `active` or `suspended`. The parameters are checked in the batch
//! list's order: an unknown name, `limit`, `status`, then `cursor`. A repeated name keeps
//! its first value, and an empty value is not supplied.

use axum::http::StatusCode;
use maverick_domain::gofmt::quote;
use maverick_domain::gojson::JsonValue;
use maverick_domain::history;
use maverick_store::tenancy::{self, TenantListing};

use super::batches::{bad_cursor, not_one_of, parse_limit};
use super::{Handled, form_pairs, json, object, pool_of, string, time};
use crate::strict::invalid;
use crate::{ApiError, ApiState};

/// The cursor's kind tag. A token minted by another endpoint does not decode here.
const CURSOR_KIND: &str = "ten";

/// A tenant's `status` values (the `tenants` check constraint).
const STATUSES: [&str; 2] = ["active", "suspended"];

/// One page of tenants: `{"tenants": [...], "next_cursor": token or null}`.
pub(super) async fn list(api: &ApiState, query: &str) -> Handled {
    let params = ListParams::parse(query)?;
    let db = pool_of(api)?;
    let rows = tenancy::list_tenant_page(
        db,
        &params.status,
        params.after.as_deref(),
        params.limit + 1,
    )
    .await?;
    let (rows, next) = page(rows, params.limit);
    Ok(json(
        StatusCode::OK,
        &object(vec![
            (
                "tenants",
                JsonValue::Array(rows.iter().map(entry).collect()),
            ),
            ("next_cursor", next),
        ]),
    ))
}

/// The list parameters. `status` is empty for every status; `after` is the decoded
/// cursor, the last id of the previous page.
#[derive(Debug, PartialEq)]
struct ListParams {
    limit: i32,
    status: String,
    after: Option<String>,
}

impl ListParams {
    fn parse(query: &str) -> Result<Self, ApiError> {
        let mut status = None;
        let mut limit = None;
        let mut cursor = None;
        for (key, value) in form_pairs(query) {
            let slot = match key.as_str() {
                "status" => &mut status,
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
        let status = supplied(status);
        let limit = parse_limit(supplied(limit).as_deref())?;
        if let Some(status) = &status
            && !STATUSES.contains(&status.as_str())
        {
            return Err(not_one_of("status", status, &STATUSES));
        }
        let after = match supplied(cursor) {
            Some(token) => Some(decode_cursor(&token).ok_or_else(bad_cursor)?),
            None => None,
        };
        Ok(Self {
            limit,
            status: status.unwrap_or_default(),
            after,
        })
    }
}

/// The keyset after `tenant`: its id.
fn encode_cursor(tenant: &TenantListing) -> String {
    history::encode_cursor(CURSOR_KIND, &[&tenant.id])
}

fn decode_cursor(token: &str) -> Option<String> {
    let mut fields = history::decode_cursor(token, CURSOR_KIND, 1).ok()?;
    fields.pop()
}

/// At most `limit` rows from `limit + 1`, and the cursor of the last one when the extra
/// row came back (else `null`).
fn page(mut rows: Vec<TenantListing>, limit: i32) -> (Vec<TenantListing>, JsonValue) {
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

/// One entry: the v1.1 §4.3 summary.
fn entry(tenant: &TenantListing) -> JsonValue {
    object(vec![
        ("id", string(&tenant.id)),
        ("name", string(&tenant.name)),
        ("status", string(&tenant.status)),
        ("created_at", time(tenant.created_at)),
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn listing(id: &str) -> TenantListing {
        TenantListing {
            id: id.to_owned(),
            name: format!("name of {id}"),
            status: "active".to_owned(),
            created_at: chrono::DateTime::parse_from_rfc3339("2026-12-03T10:00:00Z")
                .unwrap()
                .to_utc(),
        }
    }

    #[test]
    fn defaults_and_a_round_tripped_cursor() {
        assert_eq!(
            ListParams::parse("").unwrap(),
            ListParams {
                limit: 50,
                status: String::new(),
                after: None,
            }
        );
        let token = encode_cursor(&listing("ten_01KB"));
        assert_eq!(
            ListParams::parse(&format!("limit=200&status=suspended&cursor={token}")).unwrap(),
            ListParams {
                limit: 200,
                status: "suspended".to_owned(),
                after: Some("ten_01KB".to_owned()),
            }
        );
        // Another endpoint's tag, or another field count, does not decode.
        assert_eq!(
            decode_cursor(&history::encode_cursor("bat", &["ten_01KB"])),
            None
        );
        assert_eq!(
            decode_cursor(&history::encode_cursor(CURSOR_KIND, &["a", "b"])),
            None
        );
    }

    #[test]
    fn a_page_keeps_limit_rows_and_points_at_the_last() {
        let rows = || vec![listing("ten_a"), listing("ten_b"), listing("ten_c")];
        let (kept, next) = page(rows(), 3);
        assert_eq!(kept.len(), 3);
        assert_eq!(next, JsonValue::Null);
        let (kept, next) = page(rows(), 2);
        assert_eq!(
            kept.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(),
            ["ten_a", "ten_b"]
        );
        assert_eq!(next, JsonValue::String(encode_cursor(&listing("ten_b"))));
        assert_eq!(
            decode_cursor(&encode_cursor(&listing("ten_b"))),
            Some("ten_b".to_owned())
        );
    }

    #[test]
    fn an_entry_is_the_four_summary_members_in_order() {
        let text = maverick_domain::gojson::marshal(&entry(&listing("ten_a")));
        assert_eq!(
            text,
            r#"{"id":"ten_a","name":"name of ten_a","status":"active","created_at":"2026-12-03T10:00:00Z"}"#
        );
    }
}
