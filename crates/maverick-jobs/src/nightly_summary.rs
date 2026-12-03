//! `nightly_summary` (bead y7zj.2.5, gap plan 2026-12-02 §3.1): one info operator alert per
//! benchmark batch that says what the batch did. New in the Rust port.
//!
//! **When.** A batch's summary is due once one of these is true:
//!
//! - the spend guard skipped it, so no chain runs;
//! - it completed with nothing to run (`cells_planned` 0), so no chain runs;
//! - it completed, and both `regression_scan` and `drift_report` stamped it.
//!
//! `aggregate_rebuild` chains those two beside `calibration_score`, and they finish in any
//! order. The summary reports the night's regressions and its drift, so it waits for both.
//!
//! **Who.** The batch job, `regression_scan`, and `drift_report` call [`write_if_due`]
//! after their own work commits, when the worker carries a [`NightlySummaryConfig`]. It
//! takes a per-batch advisory lock, reads the batch, and writes the alert when it is due
//! and no summary names the batch yet. So exactly one of them writes it, and a rerun of
//! the chain writes nothing. If the write fails, the job fails and graphile_worker retries
//! it: the retry finds its own lease finished and runs the check again.
//!
//! **What.** The subject is `{kind, window, batch_id}`. The message is plain text made of
//! ids, counts, and amounts. It never holds a prompt, a model output, or a destination.
//! `MAVERICK_NIGHTLY_SUMMARY=off` turns the summary off.

use std::sync::Arc;

use chrono::NaiveDate;
use graphile_worker::WorkerContext;
use maverick_alerts::{AlertError, AlertKind, AlertNotifier, Severity, write_alert};
use maverick_domain::spend::SpendCaps;
use maverick_store::alerts::count_batch_alerts;
use maverick_store::batches::{self, Batch};
use maverick_store::drift::{
    self, DeltaPageQuery, DriftDelta, DriftRankChange, NightSummary, RankChangeCursor,
    RankChangePageQuery,
};
use maverick_store::is_not_found;
use serde::{Deserialize, Serialize};
use sqlx::{PgConnection, PgPool};

use crate::JobKind;

/// How many significant drift deltas the message lists, by `|z|`.
pub const TOP_DELTAS: i32 = 10;

/// The first key of the per-batch advisory lock; the second is `hashtext(batch_id)`.
const BATCH_LOCK_CLASS: i32 = 0x4d4d_4e53;

/// The page size for reading a night's rank changes.
const RANK_PAGE: i32 = 500;

/// The summary's settings, a worker extension. A worker without it writes no summary.
#[derive(Clone, Default)]
pub struct NightlySummaryConfig {
    /// `MAVERICK_NIGHTLY_SUMMARY`. This struct's default is off.
    pub enabled: bool,
    /// The caps the message names: the nightly cap for `nightly_smoke`, the weekly cap
    /// for `weekly_sweep`.
    pub caps: SpendCaps,
    pub notifier: Option<Arc<dyn AlertNotifier>>,
}

impl std::fmt::Debug for NightlySummaryConfig {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("NightlySummaryConfig")
            .field("enabled", &self.enabled)
            .field("caps", &self.caps)
            .field("notifier", &self.notifier.is_some())
            .finish()
    }
}

impl NightlySummaryConfig {
    /// The settings `serve` uses: `MAVERICK_NIGHTLY_SUMMARY` and the spend caps.
    pub fn from_config(
        config: &maverick_config::Config,
        notifier: Option<Arc<dyn AlertNotifier>>,
    ) -> Self {
        Self {
            enabled: config.nightly_summary,
            caps: SpendCaps {
                nightly_usd: config.spend_nightly_cap_usd,
                weekly_usd: config.spend_weekly_cap_usd,
            },
            notifier,
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum NightlySummaryError {
    #[error("jobs: nightly_summary: {0}")]
    Store(#[from] sqlx::Error),
    #[error(transparent)]
    Alert(#[from] AlertError),
}

/// The alert subject.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SummarySubject {
    pub kind: String,
    pub window: String,
    pub batch_id: String,
}

/// Everything the message says.
#[derive(Clone, Debug, PartialEq)]
pub struct Summary {
    pub batch: Batch,
    /// The cap of the batch's kind, USD.
    pub cap_usd: f64,
    /// The `regression` alerts that name the batch, and how many of them are critical.
    pub regressions: i64,
    pub critical_regressions: i64,
    /// The night's drift, once `drift_report` recorded the batch's night.
    pub drift: Option<NightDrift>,
}

/// A night's drift as the message reports it.
#[derive(Clone, Debug, PartialEq)]
pub struct NightDrift {
    pub night: NaiveDate,
    pub counts: NightSummary,
    /// The significant deltas with the largest `|z|`, at most [`TOP_DELTAS`].
    pub top: Vec<DriftDelta>,
    /// Every `leader_changed` row of the night.
    pub leader_changes: Vec<DriftRankChange>,
}

/// Whether `batch` is a benchmark batch whose summary is due.
pub fn is_due(batch: &Batch) -> bool {
    let benchmark =
        batch.kind == JobKind::NightlySmoke.as_str() || batch.kind == JobKind::WeeklySweep.as_str();
    benchmark
        && match batch.status.as_str() {
            "skipped" => true,
            "completed" => {
                batch.cells_planned == 0
                    || (batch.regression_scanned_at.is_some() && batch.drift_reported_at.is_some())
            }
            _ => false,
        }
}

/// The batch job's last step: the summary of the batch of (`kind`, `window`), when the
/// worker carries a [`NightlySummaryConfig`].
pub(crate) async fn after_batch(
    ctx: &WorkerContext,
    kind: JobKind,
    window: &str,
) -> Result<(), String> {
    let Some(config) = ctx.extensions().get::<NightlySummaryConfig>() else {
        return Ok(());
    };
    write_for_window(ctx.pg_pool(), kind, window, config)
        .await
        .map(|_| ())
        .map_err(|error| error.to_string())
}

/// A follow-up job's last step: the summary of batch `batch_id`, when the worker carries a
/// [`NightlySummaryConfig`].
pub(crate) async fn after_followup(ctx: &WorkerContext, batch_id: &str) -> Result<(), String> {
    let Some(config) = ctx.extensions().get::<NightlySummaryConfig>() else {
        return Ok(());
    };
    write_if_due(ctx.pg_pool(), batch_id, config)
        .await
        .map(|_| ())
        .map_err(|error| error.to_string())
}

/// Writes the summary of the batch of (`kind`, `window`) when it is due. A refused batch
/// has no id in the job output, so the batch job finds its row by window. Returns whether
/// it wrote one.
pub async fn write_for_window(
    pool: &PgPool,
    kind: JobKind,
    window: &str,
    config: &NightlySummaryConfig,
) -> Result<bool, NightlySummaryError> {
    if !config.enabled {
        return Ok(false);
    }
    match batches::get_batch(pool, kind.as_str(), window).await {
        Ok(batch) => write_if_due(pool, &batch.id, config).await,
        Err(error) if is_not_found(&error) => Ok(false),
        Err(error) => Err(error.into()),
    }
}

/// Writes the summary of batch `batch_id` when it is due and none names the batch yet.
/// Returns whether it wrote one. The notifier hears of it after the commit.
pub async fn write_if_due(
    pool: &PgPool,
    batch_id: &str,
    config: &NightlySummaryConfig,
) -> Result<bool, NightlySummaryError> {
    if !config.enabled {
        return Ok(false);
    }
    let mut tx = pool.begin().await?;
    sqlx::query("select pg_advisory_xact_lock($1, hashtext($2))")
        .bind(BATCH_LOCK_CLASS)
        .bind(batch_id)
        .execute(&mut *tx)
        .await?;
    let batch = match batches::get_batch_by_id(&mut *tx, batch_id).await {
        Ok(batch) => batch,
        Err(error) if is_not_found(&error) => return Ok(false),
        Err(error) => return Err(error.into()),
    };
    if !is_due(&batch) {
        return Ok(false);
    }
    let earlier =
        count_batch_alerts(&mut *tx, AlertKind::NightlySummary.as_str(), batch_id).await?;
    if earlier.total > 0 {
        return Ok(false);
    }
    let summary = gather(&mut tx, batch, config.caps).await?;
    let subject = SummarySubject {
        kind: summary.batch.kind.clone(),
        window: summary.batch.batch_window.clone(),
        batch_id: summary.batch.id.clone(),
    };
    let alert = write_alert(
        &mut *tx,
        AlertKind::NightlySummary,
        Severity::Info,
        &subject,
        &render(&summary),
    )
    .await?;
    tx.commit().await?;
    if let Some(notifier) = config.notifier.as_deref() {
        notifier.notify(&alert);
    }
    tracing::info!(
        batch_id = %subject.batch_id,
        kind = %subject.kind,
        window = %subject.window,
        status = %summary.batch.status,
        "nightly_summary written"
    );
    Ok(true)
}

/// Reads what the message reports.
async fn gather(
    conn: &mut PgConnection,
    batch: Batch,
    caps: SpendCaps,
) -> Result<Summary, sqlx::Error> {
    let cap_usd = if batch.kind == JobKind::WeeklySweep.as_str() {
        caps.weekly_usd
    } else {
        caps.nightly_usd
    };
    let regressions =
        count_batch_alerts(&mut *conn, AlertKind::Regression.as_str(), &batch.id).await?;
    let drift = match drift::batch_night(&mut *conn, &batch.id).await? {
        Some(night) => Some(night_drift(conn, night).await?),
        None => None,
    };
    Ok(Summary {
        batch,
        cap_usd,
        regressions: regressions.total,
        critical_regressions: regressions.critical,
        drift,
    })
}

async fn night_drift(conn: &mut PgConnection, night: NaiveDate) -> Result<NightDrift, sqlx::Error> {
    let counts = drift::night_summary(&mut *conn, night).await?;
    let top = drift::list_deltas(
        &mut *conn,
        &DeltaPageQuery {
            since: None,
            night: Some(night),
            capability: "",
            difficulty_tier: None,
            model_column_id: "",
            dimension: "",
            direction: "",
            significant: Some(true),
            cursor: None,
            page_limit: TOP_DELTAS,
        },
    )
    .await?;
    let mut leader_changes = Vec::new();
    let mut cursor: Option<RankChangeCursor> = None;
    // The keyset cursor advances every page, so this ends; the bound only guards a cursor
    // that does not.
    for _ in 0..10_000 {
        let page = drift::list_rank_changes(
            &mut *conn,
            &RankChangePageQuery {
                night: Some(night),
                cursor: cursor.as_ref(),
                page_limit: RANK_PAGE,
                ..RankChangePageQuery::default()
            },
        )
        .await?;
        let full = page.len() == usize::try_from(RANK_PAGE).unwrap_or(usize::MAX);
        cursor = page.last().map(RankChangeCursor::after);
        leader_changes.extend(page.into_iter().filter(|row| row.kind == "leader_changed"));
        if !full {
            break;
        }
    }
    Ok(NightDrift {
        night,
        counts,
        top,
        leader_changes,
    })
}

/// The message: one fact per line, ids and numbers only.
pub fn render(summary: &Summary) -> String {
    let batch = &summary.batch;
    let mut lines: Vec<String> = Vec::new();
    let status = match &batch.refusal_reason {
        Some(reason) => format!("{} ({reason})", batch.status),
        None => batch.status.clone(),
    };
    lines.push(format!(
        "{} {}: batch {} {status}, attempt {}",
        batch.kind, batch.batch_window, batch.id, batch.attempt
    ));
    lines.push(format!(
        "runs: {} ok, {} failed, {} timed out, {} parse failures",
        batch.runs_ok, batch.runs_failed, batch.runs_timeout, batch.runs_parse_failure
    ));
    lines.push(format!(
        "cells: {} planned, {} skipped",
        batch.cells_planned, batch.cells_skipped
    ));
    // Exact ledger amounts without trailing zeros, as `maverick batch status` prints them.
    let projected = batch
        .projected_usd
        .map_or_else(|| "none".to_owned(), |usd| format!("${}", usd.normalize()));
    lines.push(format!(
        "spend: ${} actual, {projected} projected, cap ${}, judge ${}",
        batch.actual_usd.normalize(),
        summary.cap_usd,
        batch.judge_usd.normalize()
    ));
    if batch.status == "skipped" {
        lines.push("no chain ran: the batch was skipped".to_owned());
    } else if batch.cells_planned == 0 {
        lines.push("no chain ran: the batch had nothing to run".to_owned());
    } else {
        lines.push(format!(
            "regressions: {} ({} critical)",
            summary.regressions, summary.critical_regressions
        ));
        match &summary.drift {
            Some(drift) => drift_lines(drift, &mut lines),
            None => lines.push("drift: no night recorded".to_owned()),
        }
    }
    lines.join("\n")
}

fn drift_lines(drift: &NightDrift, lines: &mut Vec<String>) {
    let counts = &drift.counts;
    lines.push(format!(
        "drift on {}: {} deltas, {} significant improvements, {} significant degradations, \
         {} leader changes, {} top-k moves",
        drift.night,
        counts.deltas,
        counts.significant_improved,
        counts.significant_degraded,
        counts.leader_changes,
        counts.rank_moves
    ));
    if !drift.top.is_empty() {
        lines.push("top significant deltas by |z|:".to_owned());
        for delta in &drift.top {
            lines.push(format!(
                "- {} {} tier {} {}: {} -> {}, z {:.2}, {}",
                delta.model_column_id,
                delta.capability,
                delta.difficulty_tier,
                delta.dimension,
                delta.prev,
                delta.curr,
                delta.z,
                delta.direction
            ));
        }
    }
    if !drift.leader_changes.is_empty() {
        lines.push("leader changes:".to_owned());
        for change in &drift.leader_changes {
            let cell = format!("{} tier {}", change.capability, change.difficulty_tier);
            let line = match (change.to_rank, change.other_column_id.as_deref()) {
                (Some(_), Some(old)) => {
                    format!("- {cell}: {} replaces {old}", change.model_column_id)
                }
                (Some(_), None) => {
                    format!("- {cell}: {} is the first leader", change.model_column_id)
                }
                (None, _) => format!(
                    "- {cell}: {} no longer leads, and no column does",
                    change.model_column_id
                ),
            };
            lines.push(line);
        }
    }
}

#[cfg(test)]
mod tests {
    use chrono::{TimeZone, Utc};
    use maverick_store::Decimal;

    use super::*;

    fn batch(kind: &str, status: &str, cells_planned: i32) -> Batch {
        let at = Utc.with_ymd_and_hms(2030, 3, 10, 3, 0, 0).unwrap();
        Batch {
            id: "bat_1".to_owned(),
            kind: kind.to_owned(),
            batch_window: "2030-03-10".to_owned(),
            status: status.to_owned(),
            lease_owner: None,
            lease_expires_at: None,
            heartbeat_at: None,
            attempt: 1,
            completed_at: None,
            created_at: at,
            updated_at: at,
            started_at: None,
            cells_planned,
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
    fn a_completed_batch_is_due_once_regression_scan_and_drift_report_stamped_it() {
        let at = Some(Utc.with_ymd_and_hms(2030, 3, 10, 4, 0, 0).unwrap());
        for kind in ["nightly_smoke", "weekly_sweep"] {
            let mut row = batch(kind, "completed", 5);
            row.rebuilt_at = at;
            row.calibrated_at = at;
            row.exported_at = at;
            assert!(!is_due(&row), "{kind}: no stage that the summary waits for");
            row.regression_scanned_at = at;
            assert!(!is_due(&row), "{kind}: drift_report still runs");
            row.regression_scanned_at = None;
            row.drift_reported_at = at;
            assert!(!is_due(&row), "{kind}: regression_scan still runs");
            row.regression_scanned_at = at;
            assert!(is_due(&row), "{kind}: both stamped");
        }
    }

    #[test]
    fn a_skipped_batch_and_a_batch_with_nothing_to_run_are_due_at_once() {
        for kind in ["nightly_smoke", "weekly_sweep"] {
            assert!(is_due(&batch(kind, "skipped", 5)), "{kind}");
            assert!(is_due(&batch(kind, "skipped", 0)), "{kind}");
            assert!(is_due(&batch(kind, "completed", 0)), "{kind}");
            assert!(!is_due(&batch(kind, "running", 0)), "{kind}");
            assert!(!is_due(&batch(kind, "running", 5)), "{kind}");
        }
    }

    #[test]
    fn only_benchmark_batches_get_a_summary() {
        let at = Some(Utc.with_ymd_and_hms(2030, 3, 10, 4, 0, 0).unwrap());
        for kind in [
            "aggregate_rebuild",
            "regression_scan",
            "drift_report",
            "nightly",
        ] {
            let mut row = batch(kind, "completed", 0);
            row.regression_scanned_at = at;
            row.drift_reported_at = at;
            assert!(!is_due(&row), "{kind}");
            assert!(!is_due(&batch(kind, "skipped", 0)), "{kind}");
        }
    }
}
