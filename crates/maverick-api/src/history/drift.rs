//! `GET /v1/history/drift` and `GET /v1/history/drift/rank-changes` (gap plan §3.2, bead
//! model-maverick-y7zj.3.7): the nightly drift results that the `drift_report` job stores.
//!
//! Both are catalog-global, like the model series: every tenant reads the same rows. They
//! follow the history endpoints' contract (the parent module): the parameter order is an
//! unknown name, `limit`, `difficulty` (a decimal int16), `since` (nights on or after its
//! calendar date), then the endpoint's own values, then the cursor. The deltas endpoint
//! checks `capability`, the `difficulty` range 1 to 5, `dimension`, `direction`, and
//! `significant` (exactly `true` or `false`) in that order; the rank-changes endpoint checks
//! `capability` and the `difficulty` range. `column_id` is a plain filter: an unknown
//! column is an empty page. Values are on the stored raw scale, as in the model series
//! (quality and pass rate in [0,1], latency in ms, cost in USD).
//!
//! Deltas are newest night first, then `|z|` descending, then capability, tier, column, and
//! dimension. Rank changes are newest night first, then capability, tier, kind
//! (`leader_changed` before `rank_moved`), and column. The cursors are tagged for their
//! endpoint and carry the keyset position; the column id is base64url inside the token,
//! because a column id may hold any character.

use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::Response;
use chrono::NaiveDate;
use maverick_domain::gojson::{self, JsonValue};
use maverick_domain::history;
use maverick_store::drift::{
    self, DeltaCursor, DeltaPageQuery, DriftDelta, DriftRankChange, RankChangeCursor,
    RankChangePageQuery,
};
use sqlx::PgPool;

use super::{
    DIMENSIONS, Failure, Params, bad_cursor, check_capability, invalid, invalid_param, limit,
    listing, not_one_of, optional_string, page, query_of, serve, since, string,
};
use crate::ApiState;

/// The deltas cursor's kind tag.
const KIND_DELTA: &str = "dft";
/// The rank-changes cursor's kind tag.
const KIND_RANK_CHANGE: &str = "drk";

/// A delta's `direction` values, as the `drift_deltas` check constraint has them.
const DIRECTIONS: [&str; 3] = ["improved", "degraded", "none"];

/// `GET /v1/history/drift`.
pub(crate) async fn deltas_handler(
    State(api): State<ApiState>,
    request: Request,
) -> Response<Body> {
    let query = query_of(&request);
    serve(request.method(), &api, "/v1/history/drift", |pool| {
        deltas(pool, query, api.recommend().role)
    })
    .await
}

/// `GET /v1/history/drift/rank-changes`.
pub(crate) async fn rank_changes_handler(
    State(api): State<ApiState>,
    request: Request,
) -> Response<Body> {
    let query = query_of(&request);
    serve(
        request.method(),
        &api,
        "/v1/history/drift/rank-changes",
        |pool| rank_changes(pool, query, api.recommend().role),
    )
    .await
}

pub(crate) async fn deltas(
    pool: &PgPool,
    query: String,
    role: maverick_config::Role,
) -> Result<String, Failure> {
    let params = Params::parse(
        &query,
        &[
            "since",
            "capability",
            "difficulty",
            "column_id",
            "dimension",
            "direction",
            "significant",
            "limit",
            "cursor",
        ],
    )?;
    let limit = limit(params.get("limit"))?;
    let difficulty = difficulty(params.get("difficulty"))?;
    let since = since(params.get("since"))?;
    let capability = params.get("capability").unwrap_or_default();
    check_capability(capability)?;
    check_tier(difficulty)?;
    let dimension = params.get("dimension").unwrap_or_default();
    if !dimension.is_empty() && !DIMENSIONS.contains(&dimension) {
        return Err(not_one_of("dimension", dimension, &DIMENSIONS).into());
    }
    let direction = params.get("direction").unwrap_or_default();
    if !direction.is_empty() && !DIRECTIONS.contains(&direction) {
        return Err(not_one_of("direction", direction, &DIRECTIONS).into());
    }
    let significant = match params.get("significant") {
        None => None,
        Some("true") => Some(true),
        Some("false") => Some(false),
        Some(raw) => return Err(invalid_param("significant", raw, "true or false").into()),
    };
    let cursor = match params.get("cursor") {
        Some(token) => Some(decode_delta_cursor(token).ok_or_else(bad_cursor)?),
        None => None,
    };
    let rows = drift::list_deltas(
        pool,
        &DeltaPageQuery {
            // A timestamp's own calendar date, as the model series reads it.
            since: since.map(|at| at.date_naive()),
            night: None,
            capability,
            difficulty_tier: difficulty,
            model_column_id: params.get("column_id").unwrap_or_default(),
            dimension,
            direction,
            significant,
            cursor: cursor.as_ref(),
            page_limit: limit + 1,
        },
    )
    .await?;
    let (rows, next) = page(rows, limit, |last| {
        encode_delta_cursor(&DeltaCursor::after(last))
    });
    let items = rows
        .iter()
        .map(delta_entry)
        .collect::<Result<Vec<_>, _>>()
        .map_err(Failure::Internal)?;
    listing(pool, "drift", items, next, role).await
}

pub(crate) async fn rank_changes(
    pool: &PgPool,
    query: String,
    role: maverick_config::Role,
) -> Result<String, Failure> {
    let params = Params::parse(
        &query,
        &["since", "capability", "difficulty", "limit", "cursor"],
    )?;
    let limit = limit(params.get("limit"))?;
    let difficulty = difficulty(params.get("difficulty"))?;
    let since = since(params.get("since"))?;
    let capability = params.get("capability").unwrap_or_default();
    check_capability(capability)?;
    check_tier(difficulty)?;
    let cursor = match params.get("cursor") {
        Some(token) => Some(decode_rank_change_cursor(token).ok_or_else(bad_cursor)?),
        None => None,
    };
    let rows = drift::list_rank_changes(
        pool,
        &RankChangePageQuery {
            since: since.map(|at| at.date_naive()),
            night: None,
            capability,
            difficulty_tier: difficulty,
            cursor: cursor.as_ref(),
            page_limit: limit + 1,
        },
    )
    .await?;
    let (rows, next) = page(rows, limit, |last| {
        encode_rank_change_cursor(&RankChangeCursor::after(last))
    });
    let items = rows.iter().map(rank_change_entry).collect();
    listing(pool, "rank_changes", items, next, role).await
}

// ---- parameters ----

/// `difficulty`: a decimal int16, as on the model series. Its range is checked later.
fn difficulty(raw: Option<&str>) -> Result<Option<i16>, crate::ApiError> {
    raw.map(|raw| {
        raw.parse::<i16>()
            .map_err(|_| invalid_param("difficulty", raw, "an integer difficulty tier"))
    })
    .transpose()
}

/// The difficulty range 1 to 5, with the model series' message.
fn check_tier(difficulty: Option<i16>) -> Result<(), crate::ApiError> {
    match difficulty.filter(|tier| !(1..=5).contains(tier)) {
        Some(tier) => {
            Err(invalid(format!("difficulty {tier} is out of range 1-5"))
                .detail("difficulty", tier))
        }
        None => Ok(()),
    }
}

// ---- cursors ----

fn night_text(night: NaiveDate) -> String {
    night.format("%Y-%m-%d").to_string()
}

fn parse_night(text: &str) -> Option<NaiveDate> {
    NaiveDate::parse_from_str(text, "%Y-%m-%d").ok()
}

/// `|z|` in the token is Rust's shortest decimal for the f32, which parses back to the
/// same value, so the keyset comparison in the store is exact.
fn encode_delta_cursor(position: &DeltaCursor) -> String {
    history::encode_cursor(
        KIND_DELTA,
        &[
            &night_text(position.as_of),
            &position.abs_z.to_string(),
            &position.capability,
            &position.difficulty_tier.to_string(),
            &history::base64url_encode(position.model_column_id.as_bytes()),
            &position.dimension,
        ],
    )
}

fn decode_delta_cursor(token: &str) -> Option<DeltaCursor> {
    let fields = history::decode_cursor(token, KIND_DELTA, 6).ok()?;
    let [as_of, abs_z, capability, tier, column, dimension] =
        <[String; 6]>::try_from(fields).ok()?;
    let abs_z: f32 = abs_z.parse().ok()?;
    if !abs_z.is_finite() || abs_z < 0.0 {
        return None;
    }
    Some(DeltaCursor {
        as_of: parse_night(&as_of)?,
        abs_z,
        capability,
        difficulty_tier: tier.parse().ok()?,
        model_column_id: column_id(&column)?,
        dimension,
    })
}

fn encode_rank_change_cursor(position: &RankChangeCursor) -> String {
    history::encode_cursor(
        KIND_RANK_CHANGE,
        &[
            &night_text(position.as_of),
            &position.capability,
            &position.difficulty_tier.to_string(),
            &position.kind,
            &history::base64url_encode(position.model_column_id.as_bytes()),
        ],
    )
}

fn decode_rank_change_cursor(token: &str) -> Option<RankChangeCursor> {
    let fields = history::decode_cursor(token, KIND_RANK_CHANGE, 5).ok()?;
    let [as_of, capability, tier, kind, column] = <[String; 5]>::try_from(fields).ok()?;
    Some(RankChangeCursor {
        as_of: parse_night(&as_of)?,
        capability,
        difficulty_tier: tier.parse().ok()?,
        kind,
        model_column_id: column_id(&column)?,
    })
}

/// A base64url column id from a cursor field.
fn column_id(field: &str) -> Option<String> {
    String::from_utf8(history::base64url_decode(field)?)
        .ok()
        .filter(|id| !id.is_empty())
}

// ---- bodies ----

fn number(value: f32) -> Result<JsonValue, String> {
    gojson::encode_f32(value).map(JsonValue::Number)
}

fn optional_number(value: Option<f32>) -> Result<JsonValue, String> {
    value.map_or(Ok(JsonValue::Null), number)
}

/// A `GET /v1/history/drift` item. `maverick drift report --format json` prints the same
/// object (bead y7zj.3.8).
pub fn delta_entry(row: &DriftDelta) -> Result<JsonValue, String> {
    Ok(JsonValue::Object(vec![
        string("as_of", &night_text(row.as_of)),
        string("column_id", &row.model_column_id),
        string("provider", &row.provider),
        string("model", &row.model_id),
        string("endpoint", &row.endpoint),
        string("capability", &row.capability),
        (
            "difficulty".to_owned(),
            JsonValue::Number(row.difficulty_tier.to_string()),
        ),
        string("dimension", &row.dimension),
        ("prev".to_owned(), number(row.prev)?),
        ("curr".to_owned(), number(row.curr)?),
        ("delta_prev".to_owned(), number(row.delta_prev)?),
        ("delta_7d".to_owned(), optional_number(row.delta_7d)?),
        ("delta_30d".to_owned(), optional_number(row.delta_30d)?),
        ("z".to_owned(), number(row.z)?),
        string("direction", &row.direction),
        ("significant".to_owned(), JsonValue::Bool(row.significant)),
        string("matrix_version", &row.matrix_version),
    ]))
}

fn rank(value: Option<i32>) -> JsonValue {
    value.map_or(JsonValue::Null, |rank| JsonValue::Number(rank.to_string()))
}

/// A `GET /v1/history/drift/rank-changes` item. `maverick drift report --format json`
/// prints the same object (bead y7zj.3.8).
pub fn rank_change_entry(row: &DriftRankChange) -> JsonValue {
    JsonValue::Object(vec![
        string("as_of", &night_text(row.as_of)),
        string("capability", &row.capability),
        (
            "difficulty".to_owned(),
            JsonValue::Number(row.difficulty_tier.to_string()),
        ),
        string("kind", &row.kind),
        string("column_id", &row.model_column_id),
        ("from_rank".to_owned(), rank(row.from_rank)),
        ("to_rank".to_owned(), rank(row.to_rank)),
        (
            "other_column_id".to_owned(),
            optional_string(row.other_column_id.as_deref()),
        ),
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn delta_position(column: &str, abs_z: f32) -> DeltaCursor {
        DeltaCursor {
            as_of: parse_night("2030-06-11").unwrap(),
            abs_z,
            capability: "coding".to_owned(),
            difficulty_tier: 2,
            model_column_id: column.to_owned(),
            dimension: "latency_p95_ms".to_owned(),
        }
    }

    #[test]
    fn delta_cursors_round_trip_exactly_and_are_endpoint_tagged() {
        // A column id with the cursor separator, and a |z| with no short decimal.
        for (column, abs_z) in [
            ("col|odd", 0.1_f32),
            ("col_a", 2.5),
            ("x", f32::MAX),
            ("y", 0.0),
            ("z", 1.0 / 3.0),
        ] {
            let position = delta_position(column, abs_z);
            let token = encode_delta_cursor(&position);
            let decoded = decode_delta_cursor(&token).unwrap();
            assert_eq!(decoded, position, "{column} {abs_z}");
            assert_eq!(decoded.abs_z.to_bits(), abs_z.to_bits());
            assert!(decode_rank_change_cursor(&token).is_none());
        }
    }

    #[test]
    fn rank_change_cursors_round_trip_and_are_endpoint_tagged() {
        let position = RankChangeCursor {
            as_of: parse_night("2030-06-11").unwrap(),
            capability: "coding".to_owned(),
            difficulty_tier: 5,
            kind: "rank_moved".to_owned(),
            model_column_id: "col|b".to_owned(),
        };
        let token = encode_rank_change_cursor(&position);
        assert_eq!(decode_rank_change_cursor(&token).unwrap(), position);
        assert!(decode_delta_cursor(&token).is_none());
        let calibration = history::encode_cursor(history::KIND_CALIBRATION, &["bat_1", "coding"]);
        assert!(decode_rank_change_cursor(&calibration).is_none());
    }

    #[test]
    fn a_damaged_cursor_does_not_decode() {
        let fields = |as_of: &str, abs_z: &str, tier: &str, column: &str| {
            history::encode_cursor(
                KIND_DELTA,
                &[as_of, abs_z, "coding", tier, column, "quality"],
            )
        };
        let column = history::base64url_encode(b"col_a");
        assert!(decode_delta_cursor(&fields("2030-06-11", "2.5", "2", &column)).is_some());
        for token in [
            fields("2030-02-30", "2.5", "2", &column),
            fields("2030-06-11", "-1", "2", &column),
            fields("2030-06-11", "NaN", "2", &column),
            fields("2030-06-11", "inf", "2", &column),
            fields("2030-06-11", "z", "2", &column),
            fields("2030-06-11", "2.5", "x", &column),
            fields("2030-06-11", "2.5", "70000", &column),
            fields("2030-06-11", "2.5", "2", "!!"),
            history::encode_cursor(KIND_DELTA, &["2030-06-11", "2.5"]),
            "not a cursor".to_owned(),
        ] {
            assert!(decode_delta_cursor(&token).is_none(), "{token}");
        }
    }

    #[test]
    fn the_tier_range_and_significant_errors_read_as_the_series_ones() {
        let message = |error: crate::ApiError| {
            (
                error.message.clone(),
                serde_json::to_value(&error.details).unwrap(),
            )
        };
        assert_eq!(difficulty(None).unwrap(), None);
        assert_eq!(difficulty(Some("3")).unwrap(), Some(3));
        assert_eq!(
            message(difficulty(Some("hard")).unwrap_err()),
            (
                "difficulty \"hard\" must be an integer difficulty tier".to_owned(),
                serde_json::json!({"parameter": "difficulty", "value": "hard"})
            )
        );
        assert!(check_tier(None).is_ok());
        assert!(check_tier(Some(1)).is_ok() && check_tier(Some(5)).is_ok());
        for tier in [0, 6, -1] {
            assert_eq!(
                message(check_tier(Some(tier)).unwrap_err()),
                (
                    format!("difficulty {tier} is out of range 1-5"),
                    serde_json::json!({"difficulty": tier})
                )
            );
        }
        assert_eq!(
            message(invalid_param("significant", "yes", "true or false")),
            (
                "significant \"yes\" must be true or false".to_owned(),
                serde_json::json!({"parameter": "significant", "value": "yes"})
            )
        );
    }
}
