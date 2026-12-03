//! `batch_watchdog` (bead y7zj.2.4, gap plan 2026-12-02 §3.1): an hourly check that each
//! scheduled night ran, and that its follow-up chain finished. Origin only.
//!
//! The watchdog derives the scheduled windows of `nightly_smoke` and `weekly_sweep` from
//! `MAVERICK_CRON_NIGHTLY` and `MAVERICK_CRON_WEEKLY` in UTC. UTC is the time zone of every
//! Maverick schedule: a firing's window is its UTC date (`scheduled_args`). graphile_worker
//! matches a crontab on the worker process's local clock, so the worker runs with `TZ`
//! unset or set to UTC (docs/operations.md).
//!
//! A window counts when it was scheduled in the last 48 hours ([`LOOKBACK`]), at least the
//! grace (`MAVERICK_NIGHTLY_GRACE`) ago, and no earlier than the time graphile_worker first
//! registered the kind's cron (`known_since`). The last rule keeps a new deployment from
//! reporting the nights before its cron existed. For each counted window:
//!
//! - no `completed` or `skipped` batch: a critical `nightly_missed` alert, subject
//!   `{kind, window}`. A batch still `running` counts as missed.
//! - a `completed` batch that planned cells and is missing a chain stamp: a warning
//!   `chain_incomplete` alert, subject `{kind, window, last_step}`. The chain is
//!   `aggregate_rebuild` (`rebuilt_at`), then `regression_scan`, `calibration_score`, and
//!   `drift_report` side by side (`regression_scanned_at`, `calibrated_at`,
//!   `drift_reported_at`), and `matrix_export` (`exported_at`) when the origin exports
//!   (bead y7zj.2.9). The message names every stage not stamped. `last_step` is the stage
//!   stamped last, or `none`. A batch with nothing to run completes without a chain
//!   (`cells_planned` 0), so the watchdog does not check its chain.
//!
//! Each alert kind is written once per (kind, window): a run reads the stored subjects
//! first. The reads and the writes commit in one transaction under an advisory lock, so
//! two runs cannot write the same alert twice. Notifications go out after the commit.
//! Both kinds are operator alerts: they name no tenant.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Duration as ChronoDuration, Utc};
use graphile_worker::{IntoTaskHandlerResult, TaskHandler, WorkerContext};
use maverick_alerts::{AlertError, AlertKind, AlertNotifier, Severity, write_alert};
use maverick_store::alerts::list_alerts_by_kind;
use maverick_store::batches::{self, Batch};
use maverick_store::is_not_found;
use serde::{Deserialize, Serialize};
use sqlx::{PgConnection, PgPool};

use crate::worker::trigger_identifier;
use crate::{
    CronExpr, HourArgs, JobArgs, JobClient, JobKind, JobsError, scheduled_args, truncate_to_minute,
    with_job_timeout,
};

/// How far back the watchdog looks for scheduled windows.
pub const LOOKBACK: Duration = Duration::from_secs(48 * 60 * 60);

/// The batch kinds the watchdog checks, in check order.
pub const WATCHED: [JobKind; 2] = [JobKind::NightlySmoke, JobKind::WeeklySweep];

/// The advisory lock that serializes watchdog runs (next to the matrix locks'
/// `5570194218848331` and `5570194218848332`).
const LOCK_KEY: i64 = 5_570_194_218_848_333;

/// The watchdog's settings, a worker extension.
#[derive(Clone)]
pub struct BatchWatchdogConfig {
    /// The schedule of each watched kind that the worker registers.
    pub schedules: Vec<(JobKind, CronExpr)>,
    /// `MAVERICK_NIGHTLY_GRACE`.
    pub grace: Duration,
    /// Whether the origin exports a matrix bundle after each rebuild
    /// (`MAVERICK_MATRIX_EXPORT_DIR`). Then `exported_at` is a chain stage too.
    pub exports: bool,
    pub notifier: Option<Arc<dyn AlertNotifier>>,
}

impl std::fmt::Debug for BatchWatchdogConfig {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("BatchWatchdogConfig")
            .field("schedules", &self.schedules)
            .field("grace", &self.grace)
            .field("exports", &self.exports)
            .field("notifier", &self.notifier.is_some())
            .finish()
    }
}

impl BatchWatchdogConfig {
    /// The watched kinds' schedules as `JobClient::new` validated them. A role that does
    /// not register a kind has no schedule for it. `exports` is
    /// `RebuildConfig::matrix_export_enabled`.
    pub fn new(
        client: &JobClient,
        grace: Duration,
        exports: bool,
        notifier: Option<Arc<dyn AlertNotifier>>,
    ) -> Self {
        let schedules = WATCHED
            .into_iter()
            .filter_map(|kind| {
                client
                    .schedules()
                    .iter()
                    .find(|plan| plan.kind == kind)
                    .map(|plan| (kind, plan.expression.clone()))
            })
            .collect();
        Self {
            schedules,
            grace,
            exports,
            notifier,
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum BatchWatchdogError {
    #[error("jobs: batch_watchdog: {0}")]
    Store(#[from] sqlx::Error),
    #[error(transparent)]
    Alert(#[from] AlertError),
    #[error(transparent)]
    Args(#[from] JobsError),
}

/// A window that a watched kind's cron scheduled.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScheduledWindow {
    pub kind: JobKind,
    /// The batch window: the night for `nightly_smoke`, the ISO week for `weekly_sweep`.
    pub window: String,
    /// The window's first firing in the range, UTC.
    pub scheduled_at: DateTime<Utc>,
}

/// The windows that `cron` scheduled for `kind` from `now - LOOKBACK` through
/// `now - grace`, both ends included, oldest first, in UTC. A window that the cron fires
/// more than once keeps its first firing. Only the watched kinds have windows.
pub fn due_windows(
    kind: JobKind,
    cron: &CronExpr,
    now: DateTime<Utc>,
    grace: Duration,
) -> Vec<ScheduledWindow> {
    let mut windows: Vec<ScheduledWindow> = Vec::new();
    if !WATCHED.contains(&kind) {
        return windows;
    }
    let Some(to) = ChronoDuration::from_std(grace)
        .ok()
        .and_then(|grace| now.checked_sub_signed(grace))
    else {
        return windows;
    };
    let from = now - ChronoDuration::hours(48);
    let mut at = truncate_to_minute(from);
    if at < from {
        at += ChronoDuration::minutes(1);
    }
    // At most 48 * 60 + 1 minutes.
    while at <= to {
        if cron.matches(at)
            && let Ok(window) = scheduled_args(kind, at).window()
            && windows.last().is_none_or(|last| last.window != window)
        {
            windows.push(ScheduledWindow {
                kind,
                window,
                scheduled_at: at,
            });
        }
        at += ChronoDuration::minutes(1);
    }
    windows
}

/// What one run found and wrote.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WatchdogReport {
    /// The windows checked.
    pub windows: usize,
    /// The `nightly_missed` alerts written.
    pub nightly_missed: usize,
    /// The `chain_incomplete` alerts written.
    pub chain_incomplete: usize,
}

/// The subject fields that identify a window. A `chain_incomplete` subject also has
/// `last_step`, which the dedup ignores.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
struct WindowSubject {
    kind: String,
    window: String,
}

#[derive(Serialize)]
struct ChainSubject<'a> {
    kind: &'a str,
    window: &'a str,
    last_step: &'a str,
}

/// Checks every counted window at `now` and writes the missing alerts.
pub async fn run_batch_watchdog(
    pool: &PgPool,
    config: &BatchWatchdogConfig,
    now: DateTime<Utc>,
) -> Result<WatchdogReport, BatchWatchdogError> {
    let mut report = WatchdogReport::default();
    let mut written = Vec::new();
    let mut tx = pool.begin().await?;
    sqlx::query("select pg_advisory_xact_lock($1)")
        .bind(LOCK_KEY)
        .execute(&mut *tx)
        .await?;
    let known = known_since(&mut tx).await?;
    let mut missed = stored_windows(&mut tx, AlertKind::NightlyMissed).await?;
    let mut stalled = stored_windows(&mut tx, AlertKind::ChainIncomplete).await?;
    for (kind, cron) in &config.schedules {
        let Some(since) = known.get(kind) else {
            continue;
        };
        for window in due_windows(*kind, cron, now, config.grace) {
            if window.scheduled_at < *since {
                continue;
            }
            report.windows += 1;
            let batch = match batches::get_batch(&mut *tx, kind.as_str(), &window.window).await {
                Ok(batch) => Some(batch),
                Err(error) if is_not_found(&error) => None,
                Err(error) => return Err(error.into()),
            };
            let deadline = deadline(&window, config.grace);
            let subject = WindowSubject {
                kind: kind.as_str().to_owned(),
                window: window.window.clone(),
            };
            match batch.as_ref() {
                Some(batch) if batch.status == "completed" || batch.status == "skipped" => {
                    let missing = missing_steps(batch, config.exports);
                    if batch.status == "skipped"
                        || batch.cells_planned == 0
                        || missing.is_empty()
                        || stalled.contains(&subject)
                    {
                        continue;
                    }
                    let step = last_step(batch);
                    let message = format!(
                        "{kind} {}: batch {} completed, but its chain is incomplete: {} by \
                         {deadline} (scheduled {}; the last stage stamped is {step})",
                        window.window,
                        batch.id,
                        not_run(&missing),
                        rfc3339(window.scheduled_at),
                    );
                    let chain = ChainSubject {
                        kind: kind.as_str(),
                        window: &window.window,
                        last_step: step,
                    };
                    written.push(
                        write_alert(
                            &mut *tx,
                            AlertKind::ChainIncomplete,
                            Severity::Warning,
                            &chain,
                            &message,
                        )
                        .await?,
                    );
                    stalled.insert(subject);
                    report.chain_incomplete += 1;
                }
                _ => {
                    if missed.contains(&subject) {
                        continue;
                    }
                    let found = match batch.as_ref() {
                        Some(batch) => format!("batch {} is {}", batch.id, batch.status),
                        None => "there is no batch".to_owned(),
                    };
                    let message = format!(
                        "{kind} {}: {found} at {deadline}, the scheduled time {} plus the grace",
                        window.window,
                        rfc3339(window.scheduled_at),
                    );
                    written.push(
                        write_alert(
                            &mut *tx,
                            AlertKind::NightlyMissed,
                            Severity::Critical,
                            &subject,
                            &message,
                        )
                        .await?,
                    );
                    missed.insert(subject);
                    report.nightly_missed += 1;
                }
            }
        }
    }
    tx.commit().await?;
    if let Some(notifier) = config.notifier.as_deref() {
        for alert in &written {
            notifier.notify(alert);
        }
    }
    tracing::info!(
        windows = report.windows,
        nightly_missed = report.nightly_missed,
        chain_incomplete = report.chain_incomplete,
        "batch_watchdog: windows checked"
    );
    Ok(report)
}

/// graphile_worker's first sighting of each watched kind's crontab, by kind.
///
/// graphile_worker 0.7.10 records a crontab under two names. At startup it inserts an
/// unknown crontab under its task identifier (`cron.<kind>`), and each firing upserts the
/// crontab id (`<kind>`) with the firing time. The earliest `known_since` of the two is
/// when the cron was first registered.
async fn known_since(
    conn: &mut PgConnection,
) -> Result<HashMap<JobKind, DateTime<Utc>>, sqlx::Error> {
    let names: Vec<(String, JobKind)> = WATCHED
        .into_iter()
        .flat_map(|kind| {
            [
                (kind.as_str().to_owned(), kind),
                (trigger_identifier(kind), kind),
            ]
        })
        .collect();
    // graphile_worker's own bookkeeping is not in the sqlx offline cache, so this is a
    // runtime query with literal SQL, like `batches::delete_orphaned_failed_jobs`.
    let rows: Vec<(String, DateTime<Utc>)> = sqlx::query_as(
        "select identifier, known_since
         from graphile_worker._private_known_crontabs
         where identifier = any($1)",
    )
    .bind(
        names
            .iter()
            .map(|(name, _)| name.as_str())
            .collect::<Vec<_>>(),
    )
    .fetch_all(conn)
    .await?;
    let mut known: HashMap<JobKind, DateTime<Utc>> = HashMap::new();
    for (identifier, since) in rows {
        let Some((_, kind)) = names.iter().find(|(name, _)| *name == identifier) else {
            continue;
        };
        known
            .entry(*kind)
            .and_modify(|first| *first = (*first).min(since))
            .or_insert(since);
    }
    Ok(known)
}

/// The (kind, window) of every stored alert of `kind`.
async fn stored_windows(
    conn: &mut PgConnection,
    kind: AlertKind,
) -> Result<HashSet<WindowSubject>, sqlx::Error> {
    Ok(list_alerts_by_kind(conn, kind.as_str())
        .await?
        .iter()
        .filter_map(|alert| serde_json::from_str(alert.subject.get()).ok())
        .collect())
}

/// The chain stages in order, by the names `maverick batch status` shows, with their
/// stamps.
fn stages(batch: &Batch) -> [(&'static str, Option<DateTime<Utc>>); 5] {
    [
        ("rebuild", batch.rebuilt_at),
        ("regression_scan", batch.regression_scanned_at),
        ("calibration", batch.calibrated_at),
        ("drift_report", batch.drift_reported_at),
        ("export", batch.exported_at),
    ]
}

/// The chain stage stamped last, or `none`. On a tie the later stage wins.
fn last_step(batch: &Batch) -> &'static str {
    stages(batch)
        .into_iter()
        .filter_map(|(step, at)| at.map(|at| (at, step)))
        .max_by_key(|(at, _)| *at)
        .map_or("none", |(_, step)| step)
}

/// The chain stages with no stamp, in chain order. `export` counts only when the origin
/// exports.
fn missing_steps(batch: &Batch, exports: bool) -> Vec<&'static str> {
    stages(batch)
        .into_iter()
        .filter(|(step, at)| at.is_none() && (exports || *step != "export"))
        .map(|(step, _)| step)
        .collect()
}

/// "a has not run", "a and b have not run", "a, b, and c have not run".
fn not_run(steps: &[&str]) -> String {
    match steps {
        [] => String::new(),
        [one] => format!("{one} has not run"),
        [first, second] => format!("{first} and {second} have not run"),
        [rest @ .., last] => format!("{}, and {last} have not run", rest.join(", ")),
    }
}

fn deadline(window: &ScheduledWindow, grace: Duration) -> String {
    let grace = ChronoDuration::from_std(grace).unwrap_or(ChronoDuration::zero());
    rfc3339(window.scheduled_at + grace)
}

fn rfc3339(at: DateTime<Utc>) -> String {
    at.format("%Y-%m-%dT%H:%M:%SZ").to_string()
}

/// The graphile task. The worker must carry a [`BatchWatchdogConfig`] extension.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct BatchWatchdogJob(pub HourArgs);

impl TaskHandler for BatchWatchdogJob {
    const IDENTIFIER: &'static str = "batch_watchdog";

    async fn run(self, ctx: WorkerContext) -> impl IntoTaskHandlerResult {
        let Some(config) = ctx.extensions().get::<BatchWatchdogConfig>() else {
            return Err("jobs: batch_watchdog: the worker has no BatchWatchdogConfig".to_owned());
        };
        with_job_timeout(&ctx, JobKind::BatchWatchdog, async {
            JobArgs::BatchWatchdog(self.0.clone())
                .window()
                .map_err(BatchWatchdogError::from)?;
            run_batch_watchdog(ctx.pg_pool(), config, Utc::now())
                .await
                .map(|_| ())
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOUR: Duration = Duration::from_secs(60 * 60);

    fn at(text: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(text)
            .expect("time")
            .with_timezone(&Utc)
    }

    fn cron(expression: &str) -> CronExpr {
        CronExpr::parse(expression).expect("cron")
    }

    fn windows(
        kind: JobKind,
        expression: &str,
        now: &str,
        grace: Duration,
    ) -> Vec<(String, String)> {
        due_windows(kind, &cron(expression), at(now), grace)
            .into_iter()
            .map(|window| {
                assert_eq!(window.kind, kind);
                (window.window, rfc3339(window.scheduled_at))
            })
            .collect()
    }

    fn pairs(items: &[(&str, &str)]) -> Vec<(String, String)> {
        items
            .iter()
            .map(|(window, scheduled)| ((*window).to_owned(), (*scheduled).to_owned()))
            .collect()
    }

    /// The default nightly cron over two days: a window is due from its firing plus the
    /// grace, and stays for 48 hours after the firing. Both ends are included.
    #[test]
    fn nightly_windows_are_due_after_the_grace_for_48_hours() {
        let nightly = |now| windows(JobKind::NightlySmoke, "0 3 * * *", now, 6 * HOUR);
        assert_eq!(
            nightly("2030-06-11T10:15:00Z"),
            pairs(&[
                ("2030-06-10", "2030-06-10T03:00:00Z"),
                ("2030-06-11", "2030-06-11T03:00:00Z"),
            ])
        );
        // One minute before the 2030-06-11 deadline.
        assert_eq!(
            nightly("2030-06-11T08:59:00Z"),
            pairs(&[("2030-06-10", "2030-06-10T03:00:00Z")])
        );
        // At the deadline, and 30 s past it.
        assert_eq!(nightly("2030-06-11T09:00:00Z").len(), 2);
        assert_eq!(nightly("2030-06-11T09:00:30Z").len(), 2);
        // A firing exactly 48 hours ago is still in the range; 30 s later it is not.
        assert_eq!(
            nightly("2030-06-11T03:00:00Z"),
            pairs(&[
                ("2030-06-09", "2030-06-09T03:00:00Z"),
                ("2030-06-10", "2030-06-10T03:00:00Z"),
            ])
        );
        assert_eq!(
            nightly("2030-06-11T03:00:30Z"),
            pairs(&[("2030-06-10", "2030-06-10T03:00:00Z")])
        );
    }

    /// The weekly sweep fires on Sundays (`0` is Sunday). 2030-06-09 is a Sunday, the last
    /// day of ISO week 23, so its window is `2030-W23`.
    #[test]
    fn the_sunday_weekly_window_is_its_iso_week() {
        let weekly = |now, grace| windows(JobKind::WeeklySweep, "0 4 * * 0", now, grace);
        assert_eq!(
            weekly("2030-06-10T12:00:00Z", 6 * HOUR),
            pairs(&[("2030-W23", "2030-06-09T04:00:00Z")])
        );
        // The Saturday before has no window, and a Monday or Tuesday firing is not Sunday's.
        assert!(weekly("2030-06-08T23:00:00Z", 6 * HOUR).is_empty());
        assert!(weekly("2030-06-11T05:00:00Z", 6 * HOUR).is_empty());
        // The maximum grace: due at Monday 04:00.
        assert!(weekly("2030-06-10T03:59:00Z", 24 * HOUR).is_empty());
        assert_eq!(
            weekly("2030-06-10T04:00:00Z", 24 * HOUR),
            pairs(&[("2030-W23", "2030-06-09T04:00:00Z")])
        );
        // The same cron for the nightly kind names the night.
        assert_eq!(
            windows(
                JobKind::NightlySmoke,
                "0 4 * * 0",
                "2030-06-10T12:00:00Z",
                6 * HOUR
            ),
            pairs(&[("2030-06-09", "2030-06-09T04:00:00Z")])
        );
    }

    /// The schedules are UTC, so the US (2030-03-10) and EU (2030-03-31) clock changes do
    /// not move a firing: one window a day, at 03:00 UTC.
    #[test]
    fn windows_are_utc_with_no_daylight_saving_shift() {
        for (now, expected) in [
            (
                "2030-03-11T12:00:00Z",
                [
                    ("2030-03-10", "2030-03-10T03:00:00Z"),
                    ("2030-03-11", "2030-03-11T03:00:00Z"),
                ],
            ),
            (
                "2030-04-01T12:00:00Z",
                [
                    ("2030-03-31", "2030-03-31T03:00:00Z"),
                    ("2030-04-01", "2030-04-01T03:00:00Z"),
                ],
            ),
        ] {
            assert_eq!(
                windows(JobKind::NightlySmoke, "0 3 * * *", now, 6 * HOUR),
                pairs(&expected),
                "{now}"
            );
        }
    }

    /// A cron that fires many times a night yields the night once, with its first firing
    /// in the range.
    #[test]
    fn a_window_fired_many_times_is_listed_once() {
        assert_eq!(
            windows(
                JobKind::NightlySmoke,
                "*/30 * * * *",
                "2030-06-11T00:10:00Z",
                HOUR
            ),
            pairs(&[
                ("2030-06-09", "2030-06-09T00:30:00Z"),
                ("2030-06-10", "2030-06-10T00:00:00Z"),
            ])
        );
        assert_eq!(
            windows(
                JobKind::NightlySmoke,
                "* * * * *",
                "2030-06-11T00:00:00Z",
                HOUR
            )
            .len(),
            2
        );
    }

    /// Only the watched kinds have windows.
    #[test]
    fn other_kinds_have_no_windows() {
        for kind in JobKind::ALL {
            let found = due_windows(kind, &cron("0 3 * * *"), at("2030-06-11T12:00:00Z"), HOUR);
            assert_eq!(found.is_empty(), !WATCHED.contains(&kind), "{kind}");
        }
    }

    fn batch(stamps: [Option<&str>; 5]) -> Batch {
        let stamp = |index: usize| stamps[index].map(at);
        Batch {
            id: "bat_1".to_owned(),
            kind: "nightly_smoke".to_owned(),
            batch_window: "2030-06-10".to_owned(),
            status: "completed".to_owned(),
            lease_owner: None,
            lease_expires_at: None,
            heartbeat_at: None,
            attempt: 1,
            completed_at: None,
            created_at: at("2030-06-10T03:00:00Z"),
            updated_at: at("2030-06-10T03:00:00Z"),
            started_at: None,
            cells_planned: 1,
            cells_skipped: 0,
            runs_ok: 0,
            runs_failed: 0,
            runs_timeout: 0,
            runs_parse_failure: 0,
            projected_usd: None,
            actual_usd: maverick_store::Decimal::ZERO,
            judge_usd: maverick_store::Decimal::ZERO,
            refusal_reason: None,
            rebuilt_at: stamp(0),
            regression_scanned_at: stamp(1),
            calibrated_at: stamp(2),
            drift_reported_at: stamp(3),
            exported_at: stamp(4),
        }
    }

    #[test]
    fn the_last_step_is_the_stage_stamped_last() {
        const A: &str = "2030-06-10T04:00:00Z";
        const B: &str = "2030-06-10T04:05:00Z";
        for (stamps, expected) in [
            ([None, None, None, None, None], "none"),
            ([Some(A), None, None, None, None], "rebuild"),
            ([Some(A), Some(B), None, None, None], "regression_scan"),
            ([Some(A), Some(A), Some(B), None, None], "calibration"),
            ([Some(A), Some(B), Some(A), None, None], "regression_scan"),
            ([Some(A), None, None, Some(B), None], "drift_report"),
            ([Some(A), None, None, None, Some(B)], "export"),
            // A tie goes to the later stage.
            ([Some(A), Some(A), Some(A), None, None], "calibration"),
        ] {
            assert_eq!(last_step(&batch(stamps)), expected, "{stamps:?}");
        }
    }

    /// Every stage without a stamp is missing, in chain order. `export` is a stage only
    /// when the origin exports.
    #[test]
    fn every_unstamped_stage_is_missing() {
        const A: &str = "2030-06-10T04:00:00Z";
        for (stamps, exports, expected) in [
            ([Some(A), Some(A), Some(A), Some(A), None], false, vec![]),
            (
                [Some(A), Some(A), Some(A), Some(A), None],
                true,
                vec!["export"],
            ),
            ([Some(A), Some(A), Some(A), Some(A), Some(A)], true, vec![]),
            (
                [Some(A), None, Some(A), Some(A), None],
                false,
                vec!["regression_scan"],
            ),
            (
                [Some(A), Some(A), None, Some(A), None],
                false,
                vec!["calibration"],
            ),
            (
                [Some(A), Some(A), Some(A), None, None],
                false,
                vec!["drift_report"],
            ),
            (
                [None, None, None, None, None],
                false,
                vec!["rebuild", "regression_scan", "calibration", "drift_report"],
            ),
            (
                [None, None, None, None, None],
                true,
                vec![
                    "rebuild",
                    "regression_scan",
                    "calibration",
                    "drift_report",
                    "export",
                ],
            ),
        ] {
            assert_eq!(
                missing_steps(&batch(stamps), exports),
                expected,
                "{stamps:?} exports={exports}"
            );
        }
    }

    #[test]
    fn the_missing_stages_read_as_a_list() {
        assert_eq!(not_run(&["drift_report"]), "drift_report has not run");
        assert_eq!(
            not_run(&["regression_scan", "drift_report"]),
            "regression_scan and drift_report have not run"
        );
        assert_eq!(
            not_run(&["regression_scan", "calibration", "drift_report"]),
            "regression_scan, calibration, and drift_report have not run"
        );
        assert_eq!(not_run(&[]), "");
    }
}
