//! The hidden `maverick batch status` and `maverick batch run` commands (gap plan §3.1,
//! bead model-maverick-y7zj.2.3, D55): the operator's view of the nightly ledger, and a
//! rerun of one window.
//!
//! `status` reads the `batches` ledger, newest first. Only the benchmark kinds are batches
//! (`nightly_smoke` and `weekly_sweep`); the lease rows of every other job kind never show.
//! `--json` prints the objects of `GET /internal/v1/batches`.
//!
//! `run` enqueues the batch's real job with the job key the cron trigger uses, through the
//! same insert, so a second `run` (or a cron firing) for the window keeps one queued job,
//! and the batch lease keeps the window to one batch. A finished window (`completed`, or
//! `skipped` by the spend guard) never runs again, so `run` refuses it, and a replica runs
//! no batches. `--dry-run` prints the `spend preview` report and enqueues nothing.
//!
//! Like `spend preview`, configuration and database failures go through the JSON logger to
//! stdout and exit 1. Usage errors and refusals print one line to stderr and exit 2.

use std::io::Write as _;

use chrono::NaiveDate;
use maverick_domain::gofmt::quote;
use maverick_domain::gojson::{JsonValue, marshal};
use maverick_domain::spend::SpendCaps;
use maverick_jobs::batch::preview_spend;
use maverick_jobs::rebuild::enqueue_in;
use maverick_jobs::{
    JobArgs, JobKind, NightlySmokeArgs, WeeklySweepArgs, deterministic_batch_id, iso_week,
};
use maverick_store::batches::{self, Batch, BatchPageQuery};
use maverick_store::{Decimal, is_not_found};
use sqlx::PgPool;
use sqlx::postgres::PgPoolOptions;

use crate::cli::{block_on, load_config};
use crate::corpus::tabwrite;
use crate::flags::FlagSet;
use crate::logging::{Output, with_logger};

/// The `batch` usage text.
pub const BATCH_USAGE: &str = "Usage: maverick batch <subcommand> [flags]

Subcommands:
  status  [--kind nightly_smoke|weekly_sweep] [--last N] [--json]
          print the most recent benchmark batches from the ledger, newest
          first (default: the last 7 of both kinds): window, status, attempt,
          runs by result, spend against the projection, and the follow-up
          stages done; --json prints the GET /internal/v1/batches objects
  run     --kind nightly_smoke|weekly_sweep --window YYYY-MM-DD [--dry-run]
          enqueue the batch of that night (weekly_sweep: of its ISO week)
          with the scheduled job key, so the lease keeps the window to one
          batch; refused for a finished window and on a replica; --dry-run
          prints the spend preview and enqueues nothing
";

const EXIT_SUCCESS: i32 = 0;
const EXIT_FAILURE: i32 = 1;
const EXIT_USAGE: i32 = 2;

/// The largest `status --last` (the API's page cap). The default, 7, is the flag's.
const MAX_LAST: i32 = 200;

const BATCH_KINDS: [JobKind; 2] = [JobKind::NightlySmoke, JobKind::WeeklySweep];

type Lookup<'a> = &'a dyn Fn(&str) -> Option<String>;

/// `batch <status|run>`.
pub(crate) fn command(
    args: &[String],
    lookup: Lookup<'_>,
    stdout: Output,
    mut stderr: Output,
) -> i32 {
    let Some(sub) = args.first() else {
        let _ = stderr.write_all(BATCH_USAGE.as_bytes());
        return EXIT_USAGE;
    };
    let rest = &args[1..];
    match sub.as_str() {
        "status" => status(rest, lookup, stdout, stderr),
        "run" => run(rest, lookup, stdout, stderr),
        other => {
            let _ = write!(
                stderr,
                "maverick batch: unknown subcommand {}\n\n{BATCH_USAGE}",
                quote(other)
            );
            EXIT_USAGE
        }
    }
}

/// A `--kind` value: one of the two batch kinds.
fn batch_kind(text: &str) -> Option<JobKind> {
    BATCH_KINDS.into_iter().find(|kind| kind.as_str() == text)
}

/// `--last`: a decimal integer from 1 to [`MAX_LAST`].
fn parse_last(text: &str) -> Option<i32> {
    if text.is_empty() || !text.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    text.parse()
        .ok()
        .filter(|last| (1..=MAX_LAST).contains(last))
}

/// `--window`: a real date written as `YYYY-MM-DD`.
fn parse_window(text: &str) -> Option<NaiveDate> {
    NaiveDate::parse_from_str(text, "%Y-%m-%d")
        .ok()
        .filter(|night| text.len() == 10 && night.format("%Y-%m-%d").to_string() == text)
}

// ---- status ----

fn status(args: &[String], lookup: Lookup<'_>, stdout: Output, mut stderr: Output) -> i32 {
    let set = FlagSet::new("batch status")
        .string(
            "kind",
            "",
            "only this batch kind: nightly_smoke or weekly_sweep (default: both)",
        )
        .string("last", "7", "how many batches to print, 1 to 200")
        .bool(
            "json",
            "print the GET /internal/v1/batches objects as a JSON array",
        );
    let Ok(flags) = set.parse(args, &mut stderr) else {
        return EXIT_USAGE;
    };
    if !flags.args().is_empty() {
        let _ = writeln!(
            stderr,
            "maverick batch status: unexpected positional arguments"
        );
        return EXIT_USAGE;
    }
    let kinds: Vec<&str> = match flags.string("kind") {
        "" => BATCH_KINDS.iter().map(|kind| kind.as_str()).collect(),
        text => match batch_kind(text) {
            Some(kind) => vec![kind.as_str()],
            None => {
                let _ = writeln!(
                    stderr,
                    "maverick batch status: --kind must be nightly_smoke or weekly_sweep, not {}",
                    quote(text)
                );
                return EXIT_USAGE;
            }
        },
    };
    let Some(last) = parse_last(flags.string("last")) else {
        let _ = writeln!(
            stderr,
            "maverick batch status: --last must be an integer between 1 and {MAX_LAST}, not {}",
            quote(flags.string("last"))
        );
        return EXIT_USAGE;
    };
    let as_json = flags.bool("json");

    let mut plain_out = stdout.clone();
    let mut plain_err = stderr;
    with_logger(stdout, || {
        let Ok(config) = load_config(lookup) else {
            return EXIT_FAILURE;
        };
        let listed = block_on(async {
            let pool = connect(&config.database_url).await.ok_or(None::<String>)?;
            let query = BatchPageQuery {
                kinds: &kinds,
                status: "",
                since: None,
                cursor: None,
                page_limit: last,
            };
            let listed = batches::list_batches(&pool, &query).await;
            pool.close().await;
            listed.map_err(|error| Some(error.to_string()))
        });
        match listed {
            Ok(Ok(rows)) => {
                let text = if as_json {
                    render_json(&rows)
                } else {
                    render_table(&rows)
                };
                let _ = plain_out.write_all(text.as_bytes());
                EXIT_SUCCESS
            }
            Ok(Err(Some(message))) => {
                let _ = writeln!(plain_err, "maverick batch status: {message}");
                EXIT_FAILURE
            }
            // Connect failure (already logged) or the runtime failed to build.
            Ok(Err(None)) | Err(_) => EXIT_FAILURE,
        }
    })
}

/// The batches as one JSON array of the API's objects, newest first.
pub(crate) fn render_json(rows: &[Batch]) -> String {
    let array = JsonValue::Array(rows.iter().map(maverick_api::batch_object).collect());
    marshal(&array) + "\n"
}

/// The batches as a table, newest first.
pub(crate) fn render_table(rows: &[Batch]) -> String {
    if rows.is_empty() {
        return "no batches\n".to_owned();
    }
    let mut table = vec![
        [
            "WINDOW",
            "KIND",
            "STATUS",
            "ATTEMPT",
            "OK",
            "FAILED",
            "TIMEOUT",
            "PARSE_FAILURE",
            "SPEND_USD",
            "JUDGE_USD",
            "PROJECTED_USD",
            "CHAIN",
        ]
        .map(str::to_owned)
        .to_vec(),
    ];
    for batch in rows {
        let status = match &batch.refusal_reason {
            Some(reason) => format!("{} ({reason})", batch.status),
            None => batch.status.clone(),
        };
        table.push(vec![
            batch.batch_window.clone(),
            batch.kind.clone(),
            status,
            batch.attempt.to_string(),
            batch.runs_ok.to_string(),
            batch.runs_failed.to_string(),
            batch.runs_timeout.to_string(),
            batch.runs_parse_failure.to_string(),
            usd(batch.actual_usd),
            usd(batch.judge_usd),
            batch.projected_usd.map_or_else(|| "-".to_owned(), usd),
            chain(batch),
        ]);
    }
    tabwrite(&table, "")
}

/// An exact ledger amount without trailing zeros, as the API writes it.
fn usd(amount: Decimal) -> String {
    amount.normalize().to_string()
}

/// The follow-up stages done, in chain order, or `-` before the first.
fn chain(batch: &Batch) -> String {
    let done: Vec<&str> = [
        ("rebuild", batch.rebuilt_at),
        ("regression_scan", batch.regression_scanned_at),
        ("calibration", batch.calibrated_at),
        ("drift_report", batch.drift_reported_at),
        ("export", batch.exported_at),
    ]
    .into_iter()
    .filter_map(|(stage, at)| at.map(|_| stage))
    .collect();
    if done.is_empty() {
        "-".to_owned()
    } else {
        done.join(",")
    }
}

// ---- run ----

fn run(args: &[String], lookup: Lookup<'_>, stdout: Output, mut stderr: Output) -> i32 {
    let set = FlagSet::new("batch run")
        .string("kind", "", "the batch kind: nightly_smoke or weekly_sweep")
        .string(
            "window",
            "",
            "the batch's night, YYYY-MM-DD in UTC (weekly_sweep: any night of its ISO week)",
        )
        .bool(
            "dry-run",
            "print the spend preview of the batch and enqueue nothing",
        );
    let Ok(flags) = set.parse(args, &mut stderr) else {
        return EXIT_USAGE;
    };
    if !flags.args().is_empty() {
        let _ = writeln!(
            stderr,
            "maverick batch run: unexpected positional arguments"
        );
        return EXIT_USAGE;
    }
    if flags.string("kind").is_empty() || flags.string("window").is_empty() {
        let _ = writeln!(
            stderr,
            "maverick batch run: --kind and --window are required"
        );
        return EXIT_USAGE;
    }
    let Some(kind) = batch_kind(flags.string("kind")) else {
        let _ = writeln!(
            stderr,
            "maverick batch run: --kind must be nightly_smoke or weekly_sweep, not {}",
            quote(flags.string("kind"))
        );
        return EXIT_USAGE;
    };
    let Some(night) = parse_window(flags.string("window")) else {
        let _ = writeln!(
            stderr,
            "maverick batch run: --window must be YYYY-MM-DD, not {}",
            quote(flags.string("window"))
        );
        return EXIT_USAGE;
    };
    // Like the corpus commands' role check: before the configuration or the database.
    if lookup("MAVERICK_ROLE").as_deref() == Some("replica") {
        let _ = writeln!(stderr, "batch run needs MAVERICK_ROLE=origin");
        return EXIT_USAGE;
    }
    let dry_run = flags.bool("dry-run");
    let job = job_args(kind, night);

    let mut plain_out = stdout.clone();
    let mut plain_err = stderr;
    with_logger(stdout, || {
        let Ok(config) = load_config(lookup) else {
            return EXIT_FAILURE;
        };
        let caps = SpendCaps {
            nightly_usd: config.spend_nightly_cap_usd,
            weekly_usd: config.spend_weekly_cap_usd,
        };
        let outcome = block_on(async {
            let pool = connect(&config.database_url).await.ok_or(None::<String>)?;
            let outcome = run_on(&pool, &job, night, dry_run, config.runner_repeats, caps).await;
            pool.close().await;
            outcome.map_err(Some)
        });
        match outcome {
            Ok(Ok(Ran::Finished(batch))) => {
                let reason = batch
                    .refusal_reason
                    .as_deref()
                    .map(|reason| format!(" ({reason})"))
                    .unwrap_or_default();
                let _ = writeln!(
                    plain_err,
                    "maverick batch run: {} {} already finished as {}{reason} (batch {}); a finished window does not run again",
                    batch.kind, batch.batch_window, batch.status, batch.id
                );
                EXIT_USAGE
            }
            Ok(Ok(Ran::Previewed(report))) => {
                let _ = plain_out.write_all(report.as_bytes());
                EXIT_SUCCESS
            }
            Ok(Ok(Ran::Enqueued { running })) => {
                let window = job.window().unwrap_or_default();
                let night_note = match kind {
                    JobKind::WeeklySweep => format!(" (night {})", night.format("%Y-%m-%d")),
                    _ => String::new(),
                };
                let batch_id = deterministic_batch_id(kind, &window);
                let _ = writeln!(
                    plain_out,
                    "enqueued {kind} {window}{night_note}: job key {}, batch {batch_id}",
                    kind.job_key(&window)
                );
                if running {
                    let _ = writeln!(
                        plain_out,
                        "batch {batch_id} is running: its lease keeps the window to one batch"
                    );
                }
                EXIT_SUCCESS
            }
            Ok(Err(Some(message))) => {
                let _ = writeln!(plain_err, "maverick batch run: {message}");
                EXIT_FAILURE
            }
            // Connect failure (already logged) or the runtime failed to build.
            Ok(Err(None)) | Err(_) => EXIT_FAILURE,
        }
    })
}

/// The real job's arguments, as the cron trigger builds them for a firing on `night`.
fn job_args(kind: JobKind, night: NaiveDate) -> JobArgs {
    let night_text = night.format("%Y-%m-%d").to_string();
    match kind {
        JobKind::WeeklySweep => JobArgs::WeeklySweep(WeeklySweepArgs {
            week: iso_week(night),
            night: night_text,
        }),
        _ => JobArgs::NightlySmoke(NightlySmokeArgs { night: night_text }),
    }
}

#[derive(Debug)]
enum Ran {
    /// The window's batch is completed or skipped.
    Finished(Box<Batch>),
    /// The `--dry-run` report.
    Previewed(String),
    /// The job is queued; `running` when the window's batch holds a live lease.
    Enqueued { running: bool },
}

async fn run_on(
    pool: &PgPool,
    job: &JobArgs,
    night: NaiveDate,
    dry_run: bool,
    repeats: u32,
    caps: SpendCaps,
) -> Result<Ran, String> {
    let kind = job.kind();
    let window = job.window().map_err(|error| error.to_string())?;
    let running = match batches::get_batch(pool, kind.as_str(), &window).await {
        Ok(batch) if batch.status != "running" => return Ok(Ran::Finished(Box::new(batch))),
        Ok(_) => true,
        Err(error) if is_not_found(&error) => false,
        Err(error) => return Err(error.to_string()),
    };
    if dry_run {
        let preview = preview_spend(pool, kind, night, repeats, caps)
            .await
            .map_err(|error| error.to_string())?;
        return Ok(Ran::Previewed(crate::spend::render(&preview)));
    }
    let mut conn = pool.acquire().await.map_err(|error| error.to_string())?;
    enqueue_in(&mut conn, job)
        .await
        .map_err(|error| error.to_string())?;
    Ok(Ran::Enqueued { running })
}

async fn connect(database_url: &str) -> Option<PgPool> {
    match PgPoolOptions::new()
        .max_connections(2)
        .connect(database_url)
        .await
    {
        Ok(pool) => Some(pool),
        Err(error) => {
            tracing::error!(error = %error, "connecting to database");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn last_is_a_plain_integer_from_1_to_200() {
        for (text, want) in [
            ("1", Some(1)),
            ("7", Some(7)),
            ("200", Some(200)),
            ("0200", Some(200)),
            ("0", None),
            ("201", None),
            ("", None),
            ("+7", None),
            ("-1", None),
            ("7.0", None),
            (" 7", None),
            ("99999999999", None),
        ] {
            assert_eq!(parse_last(text), want, "{text:?}");
        }
    }

    #[test]
    fn a_window_is_a_real_date_in_one_spelling() {
        assert_eq!(
            parse_window("2026-12-02"),
            NaiveDate::from_ymd_opt(2026, 12, 2)
        );
        for text in [
            "2026-12-2",
            "2026-02-30",
            "2026-W49",
            "20261202",
            " 2026-12-02",
        ] {
            assert_eq!(parse_window(text), None, "{text:?}");
        }
    }

    #[test]
    fn the_job_is_the_one_the_cron_trigger_enqueues() {
        let night = NaiveDate::from_ymd_opt(2026, 12, 2).unwrap();
        let nightly = job_args(JobKind::NightlySmoke, night);
        assert_eq!(
            nightly.to_value(),
            serde_json::json!({"night": "2026-12-02"})
        );
        assert_eq!(nightly.window().unwrap(), "2026-12-02");
        let weekly = job_args(JobKind::WeeklySweep, night);
        assert_eq!(
            weekly.to_value(),
            serde_json::json!({"week": "2026-W49", "night": "2026-12-02"})
        );
        assert_eq!(
            JobKind::WeeklySweep.job_key(&weekly.window().unwrap()),
            "weekly_sweep:2026-W49"
        );
    }

    #[test]
    fn only_the_two_benchmark_kinds_are_batch_kinds() {
        let kinds: Vec<_> = JobKind::ALL
            .iter()
            .copied()
            .filter(|kind| kind.is_batch())
            .collect();
        assert_eq!(kinds, BATCH_KINDS);
        assert_eq!(batch_kind("weekly_sweep"), Some(JobKind::WeeklySweep));
        assert_eq!(batch_kind("aggregate_rebuild"), None);
        assert_eq!(batch_kind(""), None);
    }
}
