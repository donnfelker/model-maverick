//! Drift results: `drift_deltas` and `drift_rank_changes` (bead y7zj.3.5, gap plan §3.2).
//!
//! New in the Rust port. The `drift_report` job computes a night with the pure math in
//! `maverick_domain::drift` and writes it with [`replace_night`]: one transaction that
//! deletes the night's rows in both tables and inserts the new ones, so a rerun of a night
//! leaves the same rows. Neither table is ever pruned (`history_prune` leaves them, like
//! aggregates and calibration).
//!
//! Reads page with a keyset, like [`crate::batches::list_batches`]: the caller asks for
//! limit + 1 rows to see whether a next page exists, builds the next position from the
//! last row it returns ([`DeltaCursor::after`], [`RankChangeCursor::after`]), and the API
//! wraps that position in an opaque cursor (docs/api.md, "Pagination contract").

use chrono::{DateTime, NaiveDate, Utc};
use sqlx::{Connection, PgConnection, PgExecutor};

/// A delta to write: one measured cell's dimension on the night.
#[derive(Debug, Clone, PartialEq)]
pub struct NewDriftDelta {
    pub model_column_id: String,
    pub capability: String,
    pub difficulty_tier: i16,
    /// A scoring dimension (`maverick_domain::drift::Dimension::as_str`).
    pub dimension: String,
    pub prev: f32,
    pub curr: f32,
    pub delta_prev: f32,
    pub delta_7d: Option<f32>,
    pub delta_30d: Option<f32>,
    pub z: f32,
    /// `improved`, `degraded`, or `none` (the table checks it).
    pub direction: String,
    pub significant: bool,
    pub matrix_version: String,
}

/// A rank change to write: one event for a capability and tier on the night.
///
/// Ranks are zero based over the full ranking (`maverick_domain::drift::rank_changes`).
/// A `rank_moved` row is the column that moved, with no other column. A `leader_changed`
/// row is the new leader, with the earlier leader as `other_column_id` (`None` when no
/// column led before). When no column leads now, the row is the earlier leader instead,
/// with `to_rank` `None` and no other column.
#[derive(Debug, Clone, PartialEq)]
pub struct NewDriftRankChange {
    pub capability: String,
    pub difficulty_tier: i16,
    /// `leader_changed` or `rank_moved` (the table checks it). A night has at most one
    /// event of each kind per column, capability, and tier (the primary key).
    pub kind: String,
    pub model_column_id: String,
    /// `None` when the column was not ranked on the earlier night.
    pub from_rank: Option<i32>,
    /// `None` when the column is not ranked on this night.
    pub to_rank: Option<i32>,
    /// The earlier leader of a `leader_changed` row.
    pub other_column_id: Option<String>,
    pub matrix_version: String,
}

/// Every drift row of one night.
#[derive(Debug, Clone, Copy)]
pub struct DriftNight<'a> {
    pub as_of: NaiveDate,
    /// The benchmark batch the night came from. `None` on a replica, where the night comes
    /// from a matrix import.
    pub batch_id: Option<&'a str>,
    pub deltas: &'a [NewDriftDelta],
    pub rank_changes: &'a [NewDriftRankChange],
}

/// What [`replace_night`] changed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ReplacedNight {
    pub deleted_deltas: u64,
    pub deleted_rank_changes: u64,
    pub inserted_deltas: u64,
    pub inserted_rank_changes: u64,
}

/// Replaces every drift row of `night.as_of` in both tables with the given rows.
///
/// It runs in its own transaction, or in a savepoint when `conn` is already in one (so the
/// job can stamp `batches.drift_reported_at` in the same transaction). Any error rolls the
/// whole night back, and the earlier rows stay.
pub async fn replace_night(
    conn: &mut PgConnection,
    night: &DriftNight<'_>,
) -> sqlx::Result<ReplacedNight> {
    let mut tx = conn.begin().await?;
    let deleted_deltas = sqlx::query!("delete from drift_deltas where as_of = $1", night.as_of)
        .execute(&mut *tx)
        .await?
        .rows_affected();
    let deleted_rank_changes = sqlx::query!(
        "delete from drift_rank_changes where as_of = $1",
        night.as_of
    )
    .execute(&mut *tx)
    .await?
    .rows_affected();
    let inserted_deltas = insert_deltas(&mut tx, night).await?;
    let inserted_rank_changes = insert_rank_changes(&mut tx, night).await?;
    tx.commit().await?;
    Ok(ReplacedNight {
        deleted_deltas,
        deleted_rank_changes,
        inserted_deltas,
        inserted_rank_changes,
    })
}

async fn insert_deltas(conn: &mut PgConnection, night: &DriftNight<'_>) -> sqlx::Result<u64> {
    let rows = night.deltas;
    if rows.is_empty() {
        return Ok(0);
    }
    let text = |field: fn(&NewDriftDelta) -> &str| rows.iter().map(field).collect::<Vec<_>>();
    let real = |field: fn(&NewDriftDelta) -> f32| rows.iter().map(field).collect::<Vec<_>>();
    let optional =
        |field: fn(&NewDriftDelta) -> Option<f32>| rows.iter().map(field).collect::<Vec<_>>();
    let column_ids = text(|row| &row.model_column_id);
    let capabilities = text(|row| &row.capability);
    let tiers: Vec<i16> = rows.iter().map(|row| row.difficulty_tier).collect();
    let dimensions = text(|row| &row.dimension);
    let prevs = real(|row| row.prev);
    let currs = real(|row| row.curr);
    let deltas_prev = real(|row| row.delta_prev);
    let deltas_7d = optional(|row| row.delta_7d);
    let deltas_30d = optional(|row| row.delta_30d);
    let zs = real(|row| row.z);
    let directions = text(|row| &row.direction);
    let significants: Vec<bool> = rows.iter().map(|row| row.significant).collect();
    let matrix_versions = text(|row| &row.matrix_version);
    let result = sqlx::query!(
        "insert into drift_deltas (as_of, model_column_id, capability, difficulty_tier,
             dimension, prev, curr, delta_prev, delta_7d, delta_30d, z, direction,
             significant, batch_id, matrix_version)
         select $1, u.model_column_id, u.capability, u.difficulty_tier, u.dimension, u.prev,
                u.curr, u.delta_prev, u.delta_7d, u.delta_30d, u.z, u.direction,
                u.significant, $2, u.matrix_version
         from unnest($3::text[], $4::text[], $5::smallint[], $6::text[], $7::real[],
                     $8::real[], $9::real[], $10::real[], $11::real[], $12::real[],
                     $13::text[], $14::bool[], $15::text[])
              as u(model_column_id, capability, difficulty_tier, dimension, prev, curr,
                   delta_prev, delta_7d, delta_30d, z, direction, significant,
                   matrix_version)",
        night.as_of,
        night.batch_id,
        &column_ids as &[&str],
        &capabilities as &[&str],
        &tiers as &[i16],
        &dimensions as &[&str],
        &prevs as &[f32],
        &currs as &[f32],
        &deltas_prev as &[f32],
        &deltas_7d as &[Option<f32>],
        &deltas_30d as &[Option<f32>],
        &zs as &[f32],
        &directions as &[&str],
        &significants as &[bool],
        &matrix_versions as &[&str],
    )
    .execute(&mut *conn)
    .await?;
    Ok(result.rows_affected())
}

async fn insert_rank_changes(conn: &mut PgConnection, night: &DriftNight<'_>) -> sqlx::Result<u64> {
    let rows = night.rank_changes;
    if rows.is_empty() {
        return Ok(0);
    }
    let text = |field: fn(&NewDriftRankChange) -> &str| rows.iter().map(field).collect::<Vec<_>>();
    let rank =
        |field: fn(&NewDriftRankChange) -> Option<i32>| rows.iter().map(field).collect::<Vec<_>>();
    let capabilities = text(|row| &row.capability);
    let tiers: Vec<i16> = rows.iter().map(|row| row.difficulty_tier).collect();
    let kinds = text(|row| &row.kind);
    let column_ids = text(|row| &row.model_column_id);
    let from_ranks = rank(|row| row.from_rank);
    let to_ranks = rank(|row| row.to_rank);
    let other_column_ids: Vec<Option<&str>> = rows
        .iter()
        .map(|row| row.other_column_id.as_deref())
        .collect();
    let matrix_versions = text(|row| &row.matrix_version);
    let result = sqlx::query!(
        "insert into drift_rank_changes (as_of, capability, difficulty_tier, kind,
             model_column_id, from_rank, to_rank, other_column_id, matrix_version)
         select $1, u.capability, u.difficulty_tier, u.kind, u.model_column_id, u.from_rank,
                u.to_rank, u.other_column_id, u.matrix_version
         from unnest($2::text[], $3::smallint[], $4::text[], $5::text[], $6::int[],
                     $7::int[], $8::text[], $9::text[])
              as u(capability, difficulty_tier, kind, model_column_id, from_rank, to_rank,
                   other_column_id, matrix_version)",
        night.as_of,
        &capabilities as &[&str],
        &tiers as &[i16],
        &kinds as &[&str],
        &column_ids as &[&str],
        &from_ranks as &[Option<i32>],
        &to_ranks as &[Option<i32>],
        &other_column_ids as &[Option<&str>],
        &matrix_versions as &[&str],
    )
    .execute(&mut *conn)
    .await?;
    Ok(result.rows_affected())
}

/// A `drift_deltas` row with its column's provider, model, and endpoint.
#[derive(Debug, Clone, PartialEq)]
pub struct DriftDelta {
    pub as_of: NaiveDate,
    pub model_column_id: String,
    pub provider: String,
    pub model_id: String,
    pub endpoint: String,
    pub capability: String,
    pub difficulty_tier: i16,
    pub dimension: String,
    pub prev: f32,
    pub curr: f32,
    pub delta_prev: f32,
    pub delta_7d: Option<f32>,
    pub delta_30d: Option<f32>,
    pub z: f32,
    pub direction: String,
    pub significant: bool,
    pub batch_id: Option<String>,
    pub matrix_version: String,
    pub created_at: DateTime<Utc>,
}

/// The keyset position after a [`list_deltas`] row: the night, `|z|`, and the cell and
/// dimension that break ties.
#[derive(Debug, Clone, PartialEq)]
pub struct DeltaCursor {
    pub as_of: NaiveDate,
    pub abs_z: f32,
    pub capability: String,
    pub difficulty_tier: i16,
    pub model_column_id: String,
    pub dimension: String,
}

impl DeltaCursor {
    /// The position after `row`.
    pub fn after(row: &DriftDelta) -> Self {
        Self {
            as_of: row.as_of,
            abs_z: row.z.abs(),
            capability: row.capability.clone(),
            difficulty_tier: row.difficulty_tier,
            model_column_id: row.model_column_id.clone(),
            dimension: row.dimension.clone(),
        }
    }
}

/// [`list_deltas`] filters. An empty string or `None` means no filter.
#[derive(Debug, Clone, Copy, Default)]
pub struct DeltaPageQuery<'a> {
    /// Nights on or after this one.
    pub since: Option<NaiveDate>,
    /// Exactly this night (for the CLI's `--night` and the nightly summary).
    pub night: Option<NaiveDate>,
    pub capability: &'a str,
    pub difficulty_tier: Option<i16>,
    pub model_column_id: &'a str,
    pub dimension: &'a str,
    pub direction: &'a str,
    pub significant: Option<bool>,
    pub cursor: Option<&'a DeltaCursor>,
    pub page_limit: i32,
}

/// Lists deltas, newest night first, then `|z|` descending, then by capability, tier,
/// column, and dimension. Callers request limit + 1 to discover the next page.
pub async fn list_deltas<'e>(
    db: impl PgExecutor<'e>,
    query: &DeltaPageQuery<'_>,
) -> sqlx::Result<Vec<DriftDelta>> {
    let cursor = query.cursor;
    sqlx::query_as!(
        DriftDelta,
        r#"select d.as_of, d.model_column_id, c.provider as "provider!",
                c.model_id as "model_id!", c.endpoint as "endpoint!", d.capability,
                d.difficulty_tier, d.dimension, d.prev, d.curr, d.delta_prev, d.delta_7d,
                d.delta_30d, d.z, d.direction, d.significant, d.batch_id, d.matrix_version,
                d.created_at
         from drift_deltas d join model_columns c on c.id = d.model_column_id
         where ($1::date is null or d.as_of >= $1)
           and ($2::date is null or d.as_of = $2)
           and ($3 = '' or d.capability = $3)
           and ($4::smallint is null or d.difficulty_tier = $4)
           and ($5 = '' or d.model_column_id = $5)
           and ($6 = '' or d.dimension = $6)
           and ($7 = '' or d.direction = $7)
           and ($8::bool is null or d.significant = $8)
           and ($9::date is null
                or d.as_of < $9
                or (d.as_of = $9
                    and (abs(d.z) < $10::real
                         or (abs(d.z) = $10::real
                             and (d.capability, d.difficulty_tier, d.model_column_id,
                                  d.dimension)
                                 > ($11::text, $12::smallint, $13::text, $14::text)))))
         order by d.as_of desc, abs(d.z) desc, d.capability, d.difficulty_tier,
                  d.model_column_id, d.dimension
         limit $15"#,
        query.since,
        query.night,
        query.capability,
        query.difficulty_tier,
        query.model_column_id,
        query.dimension,
        query.direction,
        query.significant,
        cursor.map(|c| c.as_of),
        cursor.map(|c| c.abs_z),
        cursor.map(|c| c.capability.as_str()),
        cursor.map(|c| c.difficulty_tier),
        cursor.map(|c| c.model_column_id.as_str()),
        cursor.map(|c| c.dimension.as_str()),
        i64::from(query.page_limit)
    )
    .fetch_all(db)
    .await
}

/// A `drift_rank_changes` row.
#[derive(Debug, Clone, PartialEq)]
pub struct DriftRankChange {
    pub as_of: NaiveDate,
    pub capability: String,
    pub difficulty_tier: i16,
    pub kind: String,
    pub model_column_id: String,
    pub from_rank: Option<i32>,
    pub to_rank: Option<i32>,
    pub other_column_id: Option<String>,
    pub matrix_version: String,
    pub created_at: DateTime<Utc>,
}

/// The keyset position after a [`list_rank_changes`] row (its primary key).
#[derive(Debug, Clone, PartialEq)]
pub struct RankChangeCursor {
    pub as_of: NaiveDate,
    pub capability: String,
    pub difficulty_tier: i16,
    pub kind: String,
    pub model_column_id: String,
}

impl RankChangeCursor {
    /// The position after `row`.
    pub fn after(row: &DriftRankChange) -> Self {
        Self {
            as_of: row.as_of,
            capability: row.capability.clone(),
            difficulty_tier: row.difficulty_tier,
            kind: row.kind.clone(),
            model_column_id: row.model_column_id.clone(),
        }
    }
}

/// [`list_rank_changes`] filters. An empty string or `None` means no filter.
#[derive(Debug, Clone, Copy, Default)]
pub struct RankChangePageQuery<'a> {
    /// Nights on or after this one.
    pub since: Option<NaiveDate>,
    /// Exactly this night.
    pub night: Option<NaiveDate>,
    pub capability: &'a str,
    pub difficulty_tier: Option<i16>,
    pub cursor: Option<&'a RankChangeCursor>,
    pub page_limit: i32,
}

/// Lists rank changes, newest night first, then by capability, tier, kind (so
/// `leader_changed` comes before `rank_moved`), and column. Callers request limit + 1 to
/// discover the next page.
pub async fn list_rank_changes<'e>(
    db: impl PgExecutor<'e>,
    query: &RankChangePageQuery<'_>,
) -> sqlx::Result<Vec<DriftRankChange>> {
    let cursor = query.cursor;
    sqlx::query_as!(
        DriftRankChange,
        "select as_of, capability, difficulty_tier, kind, model_column_id, from_rank,
                to_rank, other_column_id, matrix_version, created_at
         from drift_rank_changes
         where ($1::date is null or as_of >= $1)
           and ($2::date is null or as_of = $2)
           and ($3 = '' or capability = $3)
           and ($4::smallint is null or difficulty_tier = $4)
           and ($5::date is null
                or as_of < $5
                or (as_of = $5
                    and (capability, difficulty_tier, kind, model_column_id)
                        > ($6::text, $7::smallint, $8::text, $9::text)))
         order by as_of desc, capability, difficulty_tier, kind, model_column_id
         limit $10",
        query.since,
        query.night,
        query.capability,
        query.difficulty_tier,
        cursor.map(|c| c.as_of),
        cursor.map(|c| c.capability.as_str()),
        cursor.map(|c| c.difficulty_tier),
        cursor.map(|c| c.kind.as_str()),
        cursor.map(|c| c.model_column_id.as_str()),
        i64::from(query.page_limit)
    )
    .fetch_all(db)
    .await
}

/// A night's drift counts, for the batch API's drift block and the nightly summary.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct NightSummary {
    pub deltas: i64,
    pub significant_improved: i64,
    pub significant_degraded: i64,
    pub leader_changes: i64,
    pub rank_moves: i64,
}

/// Counts the night's deltas and rank changes. A night with no rows counts zero.
pub async fn night_summary<'e>(
    db: impl PgExecutor<'e>,
    as_of: NaiveDate,
) -> sqlx::Result<NightSummary> {
    sqlx::query_as!(
        NightSummary,
        r#"select count(*) as "deltas!",
                count(*) filter (where significant and direction = 'improved')
                    as "significant_improved!",
                count(*) filter (where significant and direction = 'degraded')
                    as "significant_degraded!",
                (select count(*) from drift_rank_changes r
                  where r.as_of = $1 and r.kind = 'leader_changed') as "leader_changes!",
                (select count(*) from drift_rank_changes r
                  where r.as_of = $1 and r.kind = 'rank_moved') as "rank_moves!"
         from drift_deltas where as_of = $1"#,
        as_of
    )
    .fetch_one(db)
    .await
}

/// Records the night a batch's drift report covered (`batches.drift_night`, bead
/// y7zj.3.7). Like the `drift_reported_at` stamp it goes with, the first report's night
/// is kept. Returns false for a missing batch row.
pub async fn set_batch_night<'e>(
    db: impl PgExecutor<'e>,
    batch_id: &str,
    night: NaiveDate,
) -> sqlx::Result<bool> {
    let result = sqlx::query!(
        "update batches set drift_night = coalesce(drift_night, $2) where id = $1",
        batch_id,
        night
    )
    .execute(db)
    .await?;
    Ok(result.rows_affected() == 1)
}

/// The night a batch's drift report covered, once the report has stamped the batch.
/// `None` for a missing row, a batch with no report yet, or a row stamped before the
/// night was recorded.
pub async fn batch_night<'e>(
    db: impl PgExecutor<'e>,
    batch_id: &str,
) -> sqlx::Result<Option<NaiveDate>> {
    let night = sqlx::query_scalar!(
        "select drift_night from batches where id = $1 and drift_reported_at is not null",
        batch_id
    )
    .fetch_optional(db)
    .await?;
    Ok(night.flatten())
}

// ---- The drift_report job's inputs (bead y7zj.3.6) ----

/// One stored aggregate of a cell dimension, for the delta math.
#[derive(Debug, Clone, PartialEq)]
pub struct SeriesRow {
    pub model_column_id: String,
    pub capability: String,
    pub difficulty_tier: i16,
    pub dimension: String,
    pub as_of: NaiveDate,
    pub ewma: f32,
    pub variance: f32,
    pub measured: bool,
    pub matrix_version: String,
}

/// The series of every cell dimension in `dimensions` that has a row on `night`: its rows
/// from `since` through `night`, plus its newest row before `night` when that is older
/// than `since` (the delta's previous night, however far back). Ascending by cell,
/// dimension, then `as_of`, so each group ends with the night's row.
pub async fn list_night_series<'e>(
    db: impl PgExecutor<'e>,
    night: NaiveDate,
    since: NaiveDate,
    dimensions: &[String],
) -> sqlx::Result<Vec<SeriesRow>> {
    sqlx::query_as!(
        SeriesRow,
        r#"select a.model_column_id as "model_column_id!", a.capability as "capability!",
                  a.difficulty_tier as "difficulty_tier!", a.dimension as "dimension!",
                  a.as_of as "as_of!", a.ewma as "ewma!", a.variance as "variance!",
                  a.measured as "measured!", a.matrix_version as "matrix_version!"
           from aggregates t
           cross join lateral (
               select max(p.as_of) as as_of from aggregates p
               where p.model_column_id = t.model_column_id and p.capability = t.capability
                 and p.difficulty_tier = t.difficulty_tier and p.dimension = t.dimension
                 and p.as_of < $1
           ) prev
           join aggregates a
             on a.model_column_id = t.model_column_id and a.capability = t.capability
            and a.difficulty_tier = t.difficulty_tier and a.dimension = t.dimension
            and a.as_of <= $1 and (a.as_of >= $2 or a.as_of = prev.as_of)
           where t.as_of = $1 and t.dimension = any($3::text[])
           order by a.model_column_id, a.capability, a.difficulty_tier, a.dimension, a.as_of"#,
        night,
        since,
        dimensions
    )
    .fetch_all(db)
    .await
}

/// A column's newest value of one ranking dimension on or before a night.
#[derive(Debug, Clone, PartialEq)]
pub struct RankInputRow {
    pub model_column_id: String,
    pub capability: String,
    pub difficulty_tier: i16,
    pub dimension: String,
    pub ewma: f32,
    pub measured: bool,
}

/// For the `capabilities`, the newest `quality`, `cost_per_run_usd`, and `latency_p95_ms`
/// row per (column, capability, tier, dimension) with `as_of` on or before `as_of`: the
/// matrix the engine ranked from at the end of that night. Ordered by that key.
pub async fn list_rank_inputs<'e>(
    db: impl PgExecutor<'e>,
    as_of: NaiveDate,
    capabilities: &[String],
) -> sqlx::Result<Vec<RankInputRow>> {
    sqlx::query_as!(
        RankInputRow,
        r#"select distinct on (model_column_id, capability, difficulty_tier, dimension)
                  model_column_id as "model_column_id!", capability as "capability!",
                  difficulty_tier as "difficulty_tier!", dimension as "dimension!",
                  ewma as "ewma!", measured as "measured!"
           from aggregates
           where capability = any($2::text[])
             and dimension in ('quality', 'cost_per_run_usd', 'latency_p95_ms')
             and as_of <= $1
           order by model_column_id, capability, difficulty_tier, dimension, as_of desc"#,
        as_of,
        capabilities
    )
    .fetch_all(db)
    .await
}

/// A column's mean availability for one cell over a window of nights (D8).
#[derive(Debug, Clone, PartialEq)]
pub struct RankAvailabilityRow {
    pub model_column_id: String,
    pub capability: String,
    pub difficulty_tier: i16,
    pub availability: f64,
}

/// D8 for every cell of the `capabilities`: the mean of the nightly `availability` rows
/// with `as_of` from `since` through `until`, as `measurement::list_trailing_availability`
/// computes it for one cell. A cell with no row in the window is absent.
pub async fn list_rank_availability<'e>(
    db: impl PgExecutor<'e>,
    since: NaiveDate,
    until: NaiveDate,
    capabilities: &[String],
) -> sqlx::Result<Vec<RankAvailabilityRow>> {
    sqlx::query_as!(
        RankAvailabilityRow,
        r#"select model_column_id as "model_column_id!", capability as "capability!",
                  difficulty_tier as "difficulty_tier!", avg(ewma)::float8 as "availability!"
           from aggregates
           where capability = any($3::text[])
             and dimension = 'availability'
             and as_of >= $1 and as_of <= $2
           group by model_column_id, capability, difficulty_tier
           order by model_column_id, capability, difficulty_tier"#,
        since,
        until,
        capabilities
    )
    .fetch_all(db)
    .await
}

/// On a replica, the night of the active bundle: its newest `quality` night, on or before
/// the date it was published. `None` with no active bundle or no quality rows.
pub async fn active_import_night<'e>(db: impl PgExecutor<'e>) -> sqlx::Result<Option<NaiveDate>> {
    sqlx::query_scalar!(
        r#"select max(a.as_of) from aggregates a
           join matrix_imports m on m.active and m.matrix_version = a.matrix_version
           where a.dimension = 'quality'
             and a.as_of <= (m.published_at at time zone 'UTC')::date"#
    )
    .fetch_one(db)
    .await
}
