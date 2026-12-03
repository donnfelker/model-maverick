//! `drift_report` (bead y7zj.3.6, gap plan 2026-12-02 §3.2): a night's drift results.
//!
//! On the origin, `aggregate_rebuild` chains it beside `regression_scan` and
//! `calibration_score`, keyed by the batch id like them. On a replica, a matrix import
//! enqueues it for the active bundle's night ([`enqueue_after_import`]), keyed by that
//! night and with no batch. It is not a corpus kind, so both roles register it (D49).
//!
//! Each delivery recomputes the whole night from the stored aggregates:
//!
//! - the deltas of `maverick_domain::drift::cell_delta` for every cell dimension with a
//!   row on the night, over its series back to 30 nights plus its previous night;
//! - the rank changes of `rank_changes` for every (capability, tier) with a row on the
//!   night, between the engine's quality-mode ranking at the end of the night before and
//!   at the end of the night. A column's quality comes from its quality source, and its
//!   cost, latency, and seven-night availability (D8) from itself, as in
//!   `POST /v1/recommend`.
//!
//! `drift::replace_night` writes the night, so a rerun leaves the same rows. The reads,
//! the writes, the lease completion, and the origin batch's `drift_reported_at` stamp
//! and `drift_night` commit in one transaction that holds a per-night advisory lock. Sunday's nightly and
//! weekly batches rebuild the same night, so each runs its own report; the lock keeps
//! them from interleaving, and the last one reads both rebuilds.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use chrono::{Datelike, Days, NaiveDate};
use graphile_worker::{IntoTaskHandlerResult, TaskHandler, WorkerContext};
use maverick_domain::drift::{
    Dimension, DriftConfig, DriftPoint, LONG_BASELINE_DAYS, RankChange, RankColumn, cell_delta,
    rank_changes, rank_night,
};
use maverick_store::batches;
use maverick_store::catalog::{self, ModelColumn};
use maverick_store::drift::{self, DriftNight, NewDriftDelta, NewDriftRankChange, SeriesRow};
use serde::{Deserialize, Serialize};
use sqlx::{PgConnection, PgPool};

use crate::nightly_summary;
use crate::rebuild::{enqueue_in, with_heartbeat};
use crate::{
    BatchEnd, BatchLeaseError, BatchLeaseManager, BatchLeaseOutcome, JobArgs, JobKind, JobsError,
    with_job_timeout,
};

/// The first key of the per-night advisory lock; the second is the night's day number.
const NIGHT_LOCK_CLASS: i32 = 0x4d4d_4452;
/// D8's trailing availability window, as `POST /v1/recommend` reads it.
const AVAILABILITY_NIGHTS: u64 = 7;

/// The job arguments. `batch_id` is the origin batch whose rebuild chained the report; a
/// replica report has none.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct DriftReportArgs {
    pub night: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub batch_id: Option<String>,
}

/// What `drift_report` needs besides the pool.
#[derive(Clone, Debug)]
pub struct DriftReportConfig {
    /// The thresholds. `serve` passes the plan's defaults until owner question D1
    /// (bead y7zj.3.1) settles them.
    pub drift: DriftConfig,
    pub lease: BatchLeaseManager,
}

/// The job output.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DriftReportOutput {
    pub night: String,
    pub batch_id: Option<String>,
    pub deltas: usize,
    pub significant: usize,
    pub rank_changes: usize,
}

/// How a delivery ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DriftReportOutcome {
    Reported(DriftReportOutput),
    /// The report for this window already completed (D10).
    AlreadyFinished,
    /// Another live worker holds the report's lease (D10).
    HeldByOther,
}

#[derive(Debug, thiserror::Error)]
pub enum DriftReportError {
    #[error("jobs: drift_report: {0}")]
    Store(#[from] sqlx::Error),
    #[error(transparent)]
    Lease(#[from] BatchLeaseError),
    #[error(transparent)]
    Args(#[from] JobsError),
    #[error("jobs: drift_report: enqueue: {0}")]
    Enqueue(String),
    #[error("jobs: drift_report: batch lease {0} was lost before completion")]
    LeaseLost(String),
}

/// A night's computed rows.
#[derive(Debug, Default)]
struct Night {
    deltas: Vec<NewDriftDelta>,
    rank_changes: Vec<NewDriftRankChange>,
}

/// One delivery.
pub async fn drift_report(
    pool: &PgPool,
    args: &DriftReportArgs,
    config: &DriftReportConfig,
    worker_id: &str,
) -> Result<DriftReportOutcome, DriftReportError> {
    let window = JobArgs::DriftReport(args.clone()).window()?;
    // `window()` validated the night.
    let night = NaiveDate::parse_from_str(&args.night, "%Y-%m-%d").unwrap_or_default();
    let mut lease = match config
        .lease
        .claim(pool, JobKind::DriftReport, &window, worker_id)
        .await?
    {
        BatchLeaseOutcome::Claimed(lease) | BatchLeaseOutcome::TookOver(lease) => lease,
        BatchLeaseOutcome::Finished(_) => return Ok(DriftReportOutcome::AlreadyFinished),
        BatchLeaseOutcome::HeldByOther(_) => return Ok(DriftReportOutcome::HeldByOther),
    };

    let mut tx = pool.begin().await?;
    let interval = config.lease.heartbeat_interval();
    let computed = with_heartbeat(pool, &mut lease, interval, async {
        sqlx::query("select pg_advisory_xact_lock($1, $2)")
            .bind(NIGHT_LOCK_CLASS)
            .bind(night.num_days_from_ce())
            .execute(&mut *tx)
            .await?;
        compute_night(&mut tx, night, &config.drift).await
    })
    .await??;
    drift::replace_night(
        &mut tx,
        &DriftNight {
            as_of: night,
            batch_id: args.batch_id.as_deref(),
            deltas: &computed.deltas,
            rank_changes: &computed.rank_changes,
        },
    )
    .await?;
    batches::finish_batch(&mut *tx, lease.id(), lease.worker_id(), BatchEnd::Completed)
        .await?
        .ok_or_else(|| DriftReportError::LeaseLost(lease.id().to_owned()))?;
    if let Some(batch_id) = &args.batch_id {
        batches::stamp_chain(&mut *tx, batch_id, batches::ChainStage::DriftReport).await?;
        // A weekly batch's window is a week, so its night is kept here (bead y7zj.3.7).
        drift::set_batch_night(&mut *tx, batch_id, night).await?;
    }
    tx.commit().await?;
    if let Some(batch_id) = &args.batch_id {
        record_chain_lag(pool, batch_id).await;
    }

    let output = DriftReportOutput {
        night: args.night.clone(),
        batch_id: args.batch_id.clone(),
        deltas: computed.deltas.len(),
        significant: computed.deltas.iter().filter(|d| d.significant).count(),
        rank_changes: computed.rank_changes.len(),
    };
    tracing::info!(
        night = %output.night,
        batch_id = output.batch_id.as_deref().unwrap_or(""),
        deltas = output.deltas,
        significant = output.significant,
        rank_changes = output.rank_changes,
        "drift_report complete"
    );
    Ok(DriftReportOutcome::Reported(output))
}

/// `maverick.batch.chain_lag_seconds` for the batch this report stamped (bead y7zj.2.6):
/// its completion to its `drift_reported_at`. A failed read only skips the metric.
async fn record_chain_lag(pool: &PgPool, batch_id: &str) {
    match batches::get_batch_by_id(pool, batch_id).await {
        Ok(batch) => {
            if let (Some(completed), Some(reported)) = (batch.completed_at, batch.drift_reported_at)
            {
                let lag = (reported - completed).to_std().unwrap_or_default();
                crate::metrics::chain_lag(&batch.kind, lag);
            }
        }
        Err(error) => {
            tracing::warn!(
                batch_id = %batch_id,
                error = %error,
                "drift_report: chain lag metric skipped"
            );
        }
    }
}

/// The cell key of a series row.
fn cell_key(row: &SeriesRow) -> (&str, &str, i16, &str) {
    (
        &row.model_column_id,
        &row.capability,
        row.difficulty_tier,
        &row.dimension,
    )
}

/// The deltas and rank changes of `night`, read on the caller's connection.
async fn compute_night(
    conn: &mut PgConnection,
    night: NaiveDate,
    config: &DriftConfig,
) -> sqlx::Result<Night> {
    let since = night - Days::new(LONG_BASELINE_DAYS);
    let dimensions: Vec<String> = Dimension::ALL
        .iter()
        .map(|dimension| dimension.as_str().to_owned())
        .collect();
    let rows = drift::list_night_series(&mut *conn, night, since, &dimensions).await?;

    let mut result = Night::default();
    // Each (capability, tier) on the night, with the matrix version of its rows (the
    // smallest, should a night ever hold two).
    let mut cells: BTreeMap<(String, i16), String> = BTreeMap::new();
    for series in rows.chunk_by(|a, b| cell_key(a) == cell_key(b)) {
        let Some(last) = series.last() else { continue };
        let Some(dimension) = Dimension::parse(&last.dimension) else {
            continue;
        };
        cells
            .entry((last.capability.clone(), last.difficulty_tier))
            .and_modify(|version| {
                if last.matrix_version < *version {
                    version.clone_from(&last.matrix_version);
                }
            })
            .or_insert_with(|| last.matrix_version.clone());
        let points: Vec<DriftPoint> = series
            .iter()
            .map(|row| DriftPoint {
                as_of: row.as_of,
                ewma: f64::from(row.ewma),
                variance: f64::from(row.variance),
                measured: row.measured,
            })
            .collect();
        let Some(delta) = cell_delta(dimension, &points, config) else {
            continue;
        };
        result.deltas.push(NewDriftDelta {
            model_column_id: last.model_column_id.clone(),
            capability: last.capability.clone(),
            difficulty_tier: last.difficulty_tier,
            dimension: dimension.as_str().to_owned(),
            prev: delta.prev as f32,
            curr: delta.curr as f32,
            delta_prev: delta.delta_prev as f32,
            delta_7d: delta.delta_7d.map(|value| value as f32),
            delta_30d: delta.delta_30d.map(|value| value as f32),
            z: delta.z as f32,
            direction: delta.direction.as_str().to_owned(),
            significant: delta.significant,
            matrix_version: last.matrix_version.clone(),
        });
    }
    if cells.is_empty() {
        return Ok(result);
    }

    let capabilities: Vec<String> = cells
        .keys()
        .map(|(capability, _)| capability.clone())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let catalog = catalog::list_model_columns(&mut *conn).await?;
    let current = rank_snapshot(conn, night, &capabilities, &catalog).await?;
    let previous = rank_snapshot(conn, night - Days::new(1), &capabilities, &catalog).await?;
    for ((capability, tier), matrix_version) in &cells {
        let key = (capability.clone(), *tier);
        let previous = previous.get(&key).map_or(&[][..], Vec::as_slice);
        let current = current.get(&key).map_or(&[][..], Vec::as_slice);
        let changes = rank_changes(previous, current, config);
        if changes.is_empty() {
            continue;
        }
        let previous_ranking = rank_night(previous);
        for change in changes {
            let row = |kind: &str, column: String, from_rank, to_rank, other| NewDriftRankChange {
                capability: capability.clone(),
                difficulty_tier: *tier,
                kind: kind.to_owned(),
                model_column_id: column,
                from_rank,
                to_rank,
                other_column_id: other,
                matrix_version: matrix_version.clone(),
            };
            result.rank_changes.push(match change {
                RankChange::LeaderChanged { from, to: Some(to) } => {
                    let from_rank = position(&previous_ranking, &to);
                    row("leader_changed", to, from_rank, Some(0), from)
                }
                RankChange::LeaderChanged {
                    from: Some(from),
                    to: None,
                } => row("leader_changed", from, Some(0), None, None),
                RankChange::LeaderChanged {
                    from: None,
                    to: None,
                } => continue,
                RankChange::RankMoved {
                    column_id,
                    from_rank,
                    to_rank,
                } => row(
                    "rank_moved",
                    column_id,
                    from_rank.and_then(rank),
                    to_rank.and_then(rank),
                    None,
                ),
            });
        }
    }
    Ok(result)
}

/// A zero-based rank as the table stores it.
fn rank(position: usize) -> Option<i32> {
    i32::try_from(position).ok()
}

fn position(ranking: &[String], column: &str) -> Option<i32> {
    ranking.iter().position(|id| id == column).and_then(rank)
}

/// The column whose quality aggregates a column ranks with.
fn quality_source(column: &ModelColumn) -> &str {
    column
        .quality_source_column_id
        .as_deref()
        .filter(|id| !id.is_empty())
        .unwrap_or(&column.id)
}

/// The ranking input of each (capability, tier) at the end of `as_of`: every catalog
/// column whose quality source has a quality row by then.
async fn rank_snapshot(
    conn: &mut PgConnection,
    as_of: NaiveDate,
    capabilities: &[String],
    catalog: &[ModelColumn],
) -> sqlx::Result<HashMap<(String, i16), Vec<RankColumn>>> {
    let rows = drift::list_rank_inputs(&mut *conn, as_of, capabilities).await?;
    let since = as_of - Days::new(AVAILABILITY_NIGHTS - 1);
    let availability: HashMap<(String, String, i16), f64> =
        drift::list_rank_availability(&mut *conn, since, as_of, capabilities)
            .await?
            .into_iter()
            .map(|row| {
                (
                    (row.model_column_id, row.capability, row.difficulty_tier),
                    row.availability,
                )
            })
            .collect();
    let mut values: HashMap<(&str, &str, i16, &str), (f64, bool)> = HashMap::new();
    let mut cells: BTreeSet<(&str, i16)> = BTreeSet::new();
    for row in &rows {
        cells.insert((&row.capability, row.difficulty_tier));
        values.insert(
            (
                &row.model_column_id,
                &row.capability,
                row.difficulty_tier,
                &row.dimension,
            ),
            (f64::from(row.ewma), row.measured),
        );
    }
    let mut snapshot: HashMap<(String, i16), Vec<RankColumn>> = HashMap::new();
    for (capability, tier) in cells {
        let mut columns = Vec::new();
        for column in catalog {
            let value =
                |id: &str, dimension: &str| values.get(&(id, capability, tier, dimension)).copied();
            let Some((quality, measured)) = value(quality_source(column), "quality") else {
                continue;
            };
            columns.push(RankColumn {
                column_id: column.id.clone(),
                family: column.provider.clone(),
                status: column.status.clone(),
                measured,
                quality,
                cost_per_run_usd: value(&column.id, "cost_per_run_usd").map(|(v, _)| v),
                latency_p95_ms: value(&column.id, "latency_p95_ms").map(|(v, _)| v),
                availability: availability
                    .get(&(column.id.clone(), capability.to_owned(), tier))
                    .copied(),
            });
        }
        snapshot.insert((capability.to_owned(), tier), columns);
    }
    Ok(snapshot)
}

/// Replica: after a matrix import commits (or finds its bundle already active), enqueue
/// the report for the active bundle's night. The job key and the night's lease make a
/// repeat a no-op, so the hourly pull also covers a crash between import and enqueue.
pub async fn enqueue_after_import(pool: &PgPool) -> Result<Option<NaiveDate>, DriftReportError> {
    let mut conn = pool.acquire().await?;
    let Some(night) = drift::active_import_night(&mut *conn).await? else {
        return Ok(None);
    };
    let args = JobArgs::DriftReport(DriftReportArgs {
        night: night.format("%Y-%m-%d").to_string(),
        batch_id: None,
    });
    enqueue_in(&mut conn, &args)
        .await
        .map_err(|error| DriftReportError::Enqueue(error.to_string()))?;
    Ok(Some(night))
}

/// The graphile task. The worker must carry a [`DriftReportConfig`] extension.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct DriftReportJob(pub DriftReportArgs);

impl TaskHandler for DriftReportJob {
    const IDENTIFIER: &'static str = "drift_report";

    async fn run(self, ctx: WorkerContext) -> impl IntoTaskHandlerResult {
        let Some(config) = ctx.extensions().get::<DriftReportConfig>() else {
            return Err("jobs: drift_report: the worker has no DriftReportConfig".to_owned());
        };
        with_job_timeout(&ctx, JobKind::DriftReport, async {
            drift_report(ctx.pg_pool(), &self.0, config, ctx.worker_id())
                .await
                .map_err(|error| error.to_string())?;
            // The summary waits for this stamp and regression_scan's (bead y7zj.2.5). A
            // replica report names no batch.
            match &self.0.batch_id {
                Some(batch_id) => nightly_summary::after_followup(&ctx, batch_id).await,
                None => Ok(()),
            }
        })
        .await
    }
}
