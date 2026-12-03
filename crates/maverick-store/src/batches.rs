//! The `batches` lease: engine-owned uniqueness per job kind and window (spec §11.2, D10).
//!
//! New in the Rust port. The Go engine relied on River unique jobs. Lease times use the
//! database clock, so every worker agrees on expiry.

use chrono::{DateTime, Utc};
use sqlx::{Connection, PgConnection, PgExecutor};

use crate::Decimal;

/// A `batches` row.
#[derive(Debug, Clone, PartialEq)]
pub struct Batch {
    pub id: String,
    pub kind: String,
    pub batch_window: String,
    pub status: String,
    pub lease_owner: Option<String>,
    pub lease_expires_at: Option<DateTime<Utc>>,
    pub heartbeat_at: Option<DateTime<Utc>>,
    pub attempt: i32,
    pub completed_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub started_at: Option<DateTime<Utc>>,
    pub cells_planned: i32,
    pub cells_skipped: i32,
    pub runs_ok: i32,
    pub runs_failed: i32,
    pub runs_timeout: i32,
    pub runs_parse_failure: i32,
    pub projected_usd: Option<Decimal>,
    pub actual_usd: Decimal,
    pub judge_usd: Decimal,
    pub refusal_reason: Option<String>,
    pub rebuilt_at: Option<DateTime<Utc>>,
    pub regression_scanned_at: Option<DateTime<Utc>>,
    pub calibrated_at: Option<DateTime<Utc>>,
    pub drift_reported_at: Option<DateTime<Utc>>,
    pub exported_at: Option<DateTime<Utc>>,
}

/// What a handler asks for when it starts.
#[derive(Debug, Clone, Copy)]
pub struct BatchClaim<'a> {
    /// The deterministic batch id for (kind, window). Used only when the row is new.
    pub id: &'a str,
    pub kind: &'a str,
    pub batch_window: &'a str,
    /// The queue worker id of the caller.
    pub worker_id: &'a str,
    /// How long the lease lives without a heartbeat, in seconds.
    pub lease_ttl_secs: f64,
}

/// The result of [`claim_batch`].
#[derive(Debug, Clone, PartialEq)]
pub enum ClaimOutcome {
    /// The row was new. The caller holds the lease, attempt 1.
    Claimed(Batch),
    /// The row was running with an expired lease, no owner, the caller as owner, or an
    /// owner that is gone. The caller holds the lease and resumes the batch under the
    /// same id; `attempt` was incremented.
    TookOver(Batch),
    /// The row is `completed` or `skipped`. The handler completes as a no-op.
    Finished(Batch),
    /// Another live worker holds an unexpired lease. The handler completes as a no-op.
    HeldByOther(Batch),
}

impl ClaimOutcome {
    /// The row after the claim.
    pub fn batch(&self) -> &Batch {
        match self {
            Self::Claimed(batch)
            | Self::TookOver(batch)
            | Self::Finished(batch)
            | Self::HeldByOther(batch) => batch,
        }
    }

    /// True when the caller now holds the lease and must run the batch.
    pub fn holds_lease(&self) -> bool {
        matches!(self, Self::Claimed(_) | Self::TookOver(_))
    }
}

/// Claims the lease on (kind, window) in one transaction.
///
/// The row is inserted when absent. Otherwise it is locked with `FOR UPDATE`, so
/// concurrent claimers are serialized and exactly one of them holds the lease.
/// `owner_is_gone` is asked only about a running row whose lease is live and held by
/// another worker. It returns true when the queue recovered that worker's job, which
/// allows a takeover before `lease_expires_at` (spec §11.2).
pub async fn claim_batch(
    conn: &mut PgConnection,
    claim: &BatchClaim<'_>,
    owner_is_gone: impl FnOnce(&Batch) -> bool,
) -> sqlx::Result<ClaimOutcome> {
    let mut tx = conn.begin().await?;
    // No arbiter: the id is deterministic per (kind, window), so a concurrent first claim
    // can collide on the primary key before the (kind, batch_window) key. Naming one
    // arbiter would turn that race into a 23505 error; `do nothing` covers both.
    let inserted = sqlx::query_as!(
        Batch,
        "insert into batches
           (id, kind, batch_window, status, lease_owner, lease_expires_at, heartbeat_at, attempt, started_at)
         values ($1, $2, $3, 'running', $4, now() + make_interval(secs => $5), now(), 1, now())
         on conflict do nothing
         returning id, kind, batch_window, status, lease_owner, lease_expires_at,
                   heartbeat_at, attempt, completed_at, created_at, updated_at,
                   started_at, cells_planned, cells_skipped, runs_ok, runs_failed,
                   runs_timeout, runs_parse_failure, projected_usd, actual_usd, judge_usd,
                   refusal_reason, rebuilt_at, regression_scanned_at, calibrated_at,
                   drift_reported_at, exported_at",
        claim.id,
        claim.kind,
        claim.batch_window,
        claim.worker_id,
        claim.lease_ttl_secs
    )
    .fetch_optional(&mut *tx)
    .await?;
    if let Some(batch) = inserted {
        tx.commit().await?;
        return Ok(ClaimOutcome::Claimed(batch));
    }

    let row = sqlx::query_as!(
        Batch,
        "select id, kind, batch_window, status, lease_owner, lease_expires_at, heartbeat_at,
                attempt, completed_at, created_at, updated_at,
                   started_at, cells_planned, cells_skipped, runs_ok, runs_failed,
                   runs_timeout, runs_parse_failure, projected_usd, actual_usd, judge_usd,
                   refusal_reason, rebuilt_at, regression_scanned_at, calibrated_at,
                   drift_reported_at, exported_at
         from batches
         where kind = $1 and batch_window = $2
         for update",
        claim.kind,
        claim.batch_window
    )
    .fetch_one(&mut *tx)
    .await?;
    let now = sqlx::query_scalar!(r#"select now() as "now!""#)
        .fetch_one(&mut *tx)
        .await?;
    let expired = row.lease_expires_at.is_none_or(|at| at <= now);

    let outcome = if row.status != "running" {
        ClaimOutcome::Finished(row)
    } else if expired
        || row
            .lease_owner
            .as_deref()
            .is_none_or(|owner| owner == claim.worker_id)
        || owner_is_gone(&row)
    {
        ClaimOutcome::TookOver(take_over(&mut tx, &row.id, claim).await?)
    } else {
        ClaimOutcome::HeldByOther(row)
    };
    tx.commit().await?;
    Ok(outcome)
}

async fn take_over(
    conn: &mut PgConnection,
    id: &str,
    claim: &BatchClaim<'_>,
) -> sqlx::Result<Batch> {
    sqlx::query_as!(
        Batch,
        "update batches
         set lease_owner = $2,
             lease_expires_at = now() + make_interval(secs => $3),
             heartbeat_at = now(),
             attempt = attempt + 1,
             started_at = coalesce(started_at, now()),
             updated_at = now()
         where id = $1
         returning id, kind, batch_window, status, lease_owner, lease_expires_at,
                   heartbeat_at, attempt, completed_at, created_at, updated_at,
                   started_at, cells_planned, cells_skipped, runs_ok, runs_failed,
                   runs_timeout, runs_parse_failure, projected_usd, actual_usd, judge_usd,
                   refusal_reason, rebuilt_at, regression_scanned_at, calibrated_at,
                   drift_reported_at, exported_at",
        id,
        claim.worker_id,
        claim.lease_ttl_secs
    )
    .fetch_one(conn)
    .await
}

/// Renews the lease. Returns `None` when the caller no longer holds it (another worker
/// took over, or the batch finished).
pub async fn heartbeat_batch<'e>(
    db: impl PgExecutor<'e>,
    id: &str,
    worker_id: &str,
    lease_ttl_secs: f64,
) -> sqlx::Result<Option<Batch>> {
    sqlx::query_as!(
        Batch,
        "update batches
         set lease_expires_at = now() + make_interval(secs => $3),
             heartbeat_at = now(),
             updated_at = now()
         where id = $1 and lease_owner = $2 and status = 'running'
         returning id, kind, batch_window, status, lease_owner, lease_expires_at,
                   heartbeat_at, attempt, completed_at, created_at, updated_at,
                   started_at, cells_planned, cells_skipped, runs_ok, runs_failed,
                   runs_timeout, runs_parse_failure, projected_usd, actual_usd, judge_usd,
                   refusal_reason, rebuilt_at, regression_scanned_at, calibrated_at,
                   drift_reported_at, exported_at",
        id,
        worker_id,
        lease_ttl_secs
    )
    .fetch_optional(db)
    .await
}

/// The terminal state of a batch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BatchEnd {
    Completed,
    /// A spend refusal records the window as skipped (spec §11).
    Skipped,
}

impl BatchEnd {
    fn status(self) -> &'static str {
        match self {
            Self::Completed => "completed",
            Self::Skipped => "skipped",
        }
    }
}

/// Ends a running batch that the caller holds: sets the status and `completed_at`, and
/// clears the lease. Returns `None` when the caller does not hold the lease.
pub async fn finish_batch<'e>(
    db: impl PgExecutor<'e>,
    id: &str,
    worker_id: &str,
    end: BatchEnd,
) -> sqlx::Result<Option<Batch>> {
    sqlx::query_as!(
        Batch,
        "update batches
         set status = $3,
             completed_at = now(),
             lease_owner = null,
             lease_expires_at = null,
             updated_at = now()
         where id = $1 and lease_owner = $2 and status = 'running'
         returning id, kind, batch_window, status, lease_owner, lease_expires_at,
                   heartbeat_at, attempt, completed_at, created_at, updated_at,
                   started_at, cells_planned, cells_skipped, runs_ok, runs_failed,
                   runs_timeout, runs_parse_failure, projected_usd, actual_usd, judge_usd,
                   refusal_reason, rebuilt_at, regression_scanned_at, calibrated_at,
                   drift_reported_at, exported_at",
        id,
        worker_id,
        end.status()
    )
    .fetch_optional(db)
    .await
}

/// Deletes the orphaned batch job that a duplicate enqueue on a locked key left behind.
///
/// graphile_worker's `add_jobs`, when a keyed job is enqueued while its running twin holds the
/// key (migration m000019), clears the running row's key and sets `attempts = max_attempts`,
/// then inserts a fresh keyed job. If that worker then dies, the recovery sweep unlocks the
/// cleared row, but with `key IS NULL` and `attempts = max_attempts` it can never run again: a
/// permanently failed orphan. The duplicate rescues the window, so on its completion this
/// removes the orphan. It is bounded to this task and this night, and to unlocked, keyless,
/// exhausted rows, so it never touches a running job or an ordinary keyed failure. Spec 11.2:
/// no permanently failed jobs are left behind. Returns the number of rows deleted.
pub async fn delete_orphaned_failed_jobs<'e>(
    db: impl PgExecutor<'e>,
    task_identifier: &str,
    night: &str,
) -> sqlx::Result<u64> {
    // graphile_worker's internal jobs table names the key column `key` (not `job_key`) and
    // joins `_private_tasks` for the task name. This schema is not in the sqlx offline cache,
    // so it is a runtime query with literal SQL, like `rebuild::enqueue_in`.
    let deleted = sqlx::query(
        "delete from graphile_worker._private_jobs as j
         using graphile_worker._private_tasks as t
         where j.task_id = t.id
           and t.identifier = $1
           and j.key is null
           and j.attempts >= j.max_attempts
           and j.locked_at is null
           and j.payload ->> 'night' = $2",
    )
    .bind(task_identifier)
    .bind(night)
    .execute(db)
    .await?
    .rows_affected();
    Ok(deleted)
}

/// The batch of (kind, window).
pub async fn get_batch<'e>(
    db: impl PgExecutor<'e>,
    kind: &str,
    batch_window: &str,
) -> sqlx::Result<Batch> {
    sqlx::query_as!(
        Batch,
        "select id, kind, batch_window, status, lease_owner, lease_expires_at, heartbeat_at,
                attempt, completed_at, created_at, updated_at,
                   started_at, cells_planned, cells_skipped, runs_ok, runs_failed,
                   runs_timeout, runs_parse_failure, projected_usd, actual_usd, judge_usd,
                   refusal_reason, rebuilt_at, regression_scanned_at, calibrated_at,
                   drift_reported_at, exported_at
         from batches
         where kind = $1 and batch_window = $2",
        kind,
        batch_window
    )
    .fetch_one(db)
    .await
}

/// The batch with this id.
pub async fn get_batch_by_id<'e>(db: impl PgExecutor<'e>, id: &str) -> sqlx::Result<Batch> {
    sqlx::query_as!(
        Batch,
        "select id, kind, batch_window, status, lease_owner, lease_expires_at, heartbeat_at,
                attempt, completed_at, created_at, updated_at,
                   started_at, cells_planned, cells_skipped, runs_ok, runs_failed,
                   runs_timeout, runs_parse_failure, projected_usd, actual_usd, judge_usd,
                   refusal_reason, rebuilt_at, regression_scanned_at, calibrated_at,
                   drift_reported_at, exported_at
         from batches
         where id = $1",
        id
    )
    .fetch_one(db)
    .await
}

/// The newest `completed_at` of a completed batch, per kind, ordered by kind. The health
/// component reads it (D35).
pub async fn list_last_completed_batches<'e>(
    db: impl PgExecutor<'e>,
) -> sqlx::Result<Vec<(String, DateTime<Utc>)>> {
    let rows = sqlx::query!(
        r#"select kind, max(completed_at) as "completed_at!"
           from batches
           where status = 'completed' and completed_at is not null
           group by kind
           order by kind"#
    )
    .fetch_all(db)
    .await?;
    Ok(rows
        .into_iter()
        .map(|row| (row.kind, row.completed_at))
        .collect())
}

/// Records the planned cells and full projection under the batch lease. A resume
/// retains the original start time, cell plan, and projection. Counts are recomputed at finish.
pub async fn record_batch_start<'e>(
    db: impl PgExecutor<'e>,
    id: &str,
    worker_id: &str,
    cells_planned: i32,
    projected_usd: Decimal,
) -> sqlx::Result<Option<Batch>> {
    sqlx::query_as!(
        Batch,
        "update batches set started_at = coalesce(started_at, now()),
             cells_planned = case when projected_usd is null then $3 else cells_planned end,
             projected_usd = coalesce(projected_usd, $4), updated_at = now()
         where id = $1 and lease_owner = $2 and status = 'running'
         returning id, kind, batch_window, status, lease_owner, lease_expires_at,
                   heartbeat_at, attempt, completed_at, created_at, updated_at,
                   started_at, cells_planned, cells_skipped, runs_ok, runs_failed,
                   runs_timeout, runs_parse_failure, projected_usd, actual_usd, judge_usd,
                   refusal_reason, rebuilt_at, regression_scanned_at, calibrated_at,
                   drift_reported_at, exported_at",
        id,
        worker_id,
        cells_planned,
        projected_usd
    )
    .fetch_optional(db)
    .await
}

/// Replaces totals from all persisted runs for this batch. This never adds an earlier
/// delivery's runs twice (D10). A skipped cell has no persisted run of any status.
/// Call in the transaction that finishes the lease, before `finish_batch`.
pub async fn record_batch_totals<'e>(
    db: impl PgExecutor<'e>,
    id: &str,
    worker_id: &str,
    refusal_reason: Option<&str>,
) -> sqlx::Result<Option<Batch>> {
    sqlx::query_as!(
        Batch,
        "update batches set
             runs_ok = totals.ok, runs_failed = totals.failed,
             runs_timeout = totals.timeout, runs_parse_failure = totals.parse_failure,
             actual_usd = totals.cost,
             cells_skipped = greatest(0, cells_planned - totals.cells),
             refusal_reason = coalesce($3, refusal_reason), updated_at = now()
         from (
             select count(*) filter (where r.status = 'ok')::int as ok,
                    count(*) filter (where r.status = 'provider_error')::int as failed,
                    count(*) filter (where r.status = 'timeout')::int as timeout,
                    count(*) filter (where r.status = 'parse_failure')::int as parse_failure,
                    coalesce(sum(r.cost), 0) as cost,
                    count(distinct (r.model_column_id, t.capability, t.difficulty_tier))::int as cells
             from runs r join tasks t on t.id = r.task_id where r.batch_id = $1
         ) totals
         where batches.id = $1 and lease_owner = $2 and batches.status = 'running'
         returning id, kind, batch_window, status, lease_owner, lease_expires_at,
                   heartbeat_at, attempt, completed_at, created_at, updated_at,
                   started_at, cells_planned, cells_skipped, runs_ok, runs_failed,
                   runs_timeout, runs_parse_failure, projected_usd, actual_usd, judge_usd,
                   refusal_reason, rebuilt_at, regression_scanned_at, calibrated_at,
                   drift_reported_at, exported_at",
        id, worker_id, refusal_reason
    ).fetch_optional(db).await
}

/// Adds the cost of one billed judge reply, even if parsing or scoring later fails.
/// It is separate from run cost and never enters the G8 guard's actual spend query.
pub async fn add_batch_judge_spend<'e>(
    db: impl PgExecutor<'e>,
    id: &str,
    cost: Decimal,
) -> sqlx::Result<()> {
    sqlx::query_scalar!(
        "update batches set judge_usd = judge_usd + $2::numeric, updated_at = now()
         where id = $1 and $2::numeric >= 0 returning id",
        id,
        cost
    )
    .fetch_one(db)
    .await?;
    Ok(())
}

/// The durable follow-up stages of a benchmark batch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChainStage {
    Rebuild,
    RegressionScan,
    Calibration,
    DriftReport,
    Export,
}

impl ChainStage {
    fn as_str(self) -> &'static str {
        match self {
            Self::Rebuild => "rebuild",
            Self::RegressionScan => "regression_scan",
            Self::Calibration => "calibration",
            Self::DriftReport => "drift_report",
            Self::Export => "export",
        }
    }
}

/// Stamps the original benchmark row in the follow-up job's transaction. The first
/// successful stamp is retained on retries. Returns false for a missing parent row.
pub async fn stamp_chain<'e>(
    db: impl PgExecutor<'e>,
    id: &str,
    stage: ChainStage,
) -> sqlx::Result<bool> {
    let result = sqlx::query!(
        "update batches set
             rebuilt_at = case when $2 = 'rebuild' then coalesce(rebuilt_at, now()) else rebuilt_at end,
             regression_scanned_at = case when $2 = 'regression_scan' then coalesce(regression_scanned_at, now()) else regression_scanned_at end,
             calibrated_at = case when $2 = 'calibration' then coalesce(calibrated_at, now()) else calibrated_at end,
             drift_reported_at = case when $2 = 'drift_report' then coalesce(drift_reported_at, now()) else drift_reported_at end,
             exported_at = case when $2 = 'export' then coalesce(exported_at, now()) else exported_at end,
             updated_at = now()
         where id = $1", id, stage.as_str()
    ).execute(db).await?;
    Ok(result.rows_affected() == 1)
}

/// The keyset position after the last row of a page, ordered by creation time and id.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BatchCursor {
    pub created_at: DateTime<Utc>,
    pub id: String,
}

/// Store filters. The API validates the page limit and wraps the keyset in an opaque,
/// endpoint-specific cursor, as on the history endpoints (docs/api.md).
#[derive(Debug, Clone, Copy)]
pub struct BatchPageQuery<'a> {
    /// The kinds to list. Every job kind has lease rows here, so a caller names the ones it
    /// wants (the batch API passes `nightly_smoke` and `weekly_sweep`). Empty lists nothing.
    pub kinds: &'a [&'a str],
    /// Empty means every status.
    pub status: &'a str,
    pub since: Option<DateTime<Utc>>,
    pub cursor: Option<&'a BatchCursor>,
    pub page_limit: i32,
}

/// Lists newest first. Callers request limit + 1 to discover the next page.
pub async fn list_batches<'e>(
    db: impl PgExecutor<'e>,
    query: &BatchPageQuery<'_>,
) -> sqlx::Result<Vec<Batch>> {
    sqlx::query_as!(
        Batch,
        "select id, kind, batch_window, status, lease_owner, lease_expires_at,
                heartbeat_at, attempt, completed_at, created_at, updated_at,
                started_at, cells_planned, cells_skipped, runs_ok, runs_failed,
                runs_timeout, runs_parse_failure, projected_usd, actual_usd, judge_usd,
                refusal_reason, rebuilt_at, regression_scanned_at, calibrated_at,
                drift_reported_at, exported_at
         from batches where kind = any($1::text[]) and ($2 = '' or status = $2)
           and ($3::timestamptz is null or created_at >= $3)
           and ($4::timestamptz is null or (created_at, id) < ($4, $5))
         order by created_at desc, id desc limit $6",
        query.kinds as _,
        query.status,
        query.since,
        query.cursor.map(|c| c.created_at),
        query.cursor.map(|c| c.id.as_str()),
        i64::from(query.page_limit)
    )
    .fetch_all(db)
    .await
}
