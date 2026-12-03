//! The hidden `maverick drift report` command (gap plan §3.2, bead model-maverick-y7zj.3.8,
//! D56): the operator's view of the stored drift results.
//!
//! `report` reads `drift_deltas` and `drift_rank_changes` straight from the store, like
//! `batch status`. It covers one night (`--night`, by default the newest night with drift
//! rows) or every night since a date (`--since`), newest first. For each night the
//! Markdown report prints the night's counts, its leader changes, and then its deltas
//! grouped by capability, largest `|z|` first. `--significant-only` (on by default) keeps
//! the significant deltas. `--format json` prints `{"rank_changes": [...], "deltas":
//! [...]}` with the items of `GET /v1/history/drift/rank-changes` and
//! `GET /v1/history/drift`, in the API's order.
//!
//! Like `batch status`, configuration and database failures go through the JSON logger to
//! stdout and exit 1. Usage errors print one line to stderr and exit 2.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::io::Write as _;

use chrono::NaiveDate;
use maverick_domain::gofmt::quote;
use maverick_domain::gojson::{JsonValue, encode_f32, marshal};
use maverick_store::drift::{
    self, DeltaCursor, DeltaPageQuery, DriftDelta, DriftRankChange, NightSummary, RankChangeCursor,
    RankChangePageQuery,
};
use sqlx::PgPool;
use sqlx::postgres::PgPoolOptions;

use crate::cli::{block_on, load_config};
use crate::flags::FlagSet;
use crate::logging::{Output, with_logger};

/// The `drift` usage text.
pub const DRIFT_USAGE: &str = "Usage: maverick drift <subcommand> [flags]

Subcommands:
  report  [--night YYYY-MM-DD | --since YYYY-MM-DD] [--significant-only=true|false]
          [--format md|json]
          print the drift results of one night (default: the newest night with
          drift rows), or of every night since a date, newest first: the
          night's counts, its leader changes, then its deltas by capability,
          largest |z| first; --significant-only (default true) keeps the
          significant deltas; --format json prints the GET /v1/history/drift
          and GET /v1/history/drift/rank-changes items, with every rank change
";

const EXIT_SUCCESS: i32 = 0;
const EXIT_FAILURE: i32 = 1;
const EXIT_USAGE: i32 = 2;

/// Rows per store page.
const PAGE: i32 = 500;
/// The most pages one listing reads (5 million rows): a bound, never reached in practice.
const MAX_PAGES: usize = 10_000;

type Lookup<'a> = &'a dyn Fn(&str) -> Option<String>;

/// `drift <report>`.
pub(crate) fn command(
    args: &[String],
    lookup: Lookup<'_>,
    stdout: Output,
    mut stderr: Output,
) -> i32 {
    let Some(sub) = args.first() else {
        let _ = stderr.write_all(DRIFT_USAGE.as_bytes());
        return EXIT_USAGE;
    };
    let rest = &args[1..];
    match sub.as_str() {
        "report" => report(rest, lookup, stdout, stderr),
        other => {
            let _ = write!(
                stderr,
                "maverick drift: unknown subcommand {}\n\n{DRIFT_USAGE}",
                quote(other)
            );
            EXIT_USAGE
        }
    }
}

/// Which nights a report covers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Scope {
    /// The newest night with drift rows.
    Newest,
    Night(NaiveDate),
    Since(NaiveDate),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Format {
    Markdown,
    Json,
}

/// A date flag: a real date written as `YYYY-MM-DD`.
fn parse_night(text: &str) -> Option<NaiveDate> {
    NaiveDate::parse_from_str(text, "%Y-%m-%d")
        .ok()
        .filter(|night| text.len() == 10 && night.format("%Y-%m-%d").to_string() == text)
}

/// The flags, checked before any configuration is read.
fn parse_report(args: &[String], stderr: &mut Output) -> Result<(Scope, bool, Format), i32> {
    let set = FlagSet::new("drift report")
        .string(
            "night",
            "",
            "the night to report, YYYY-MM-DD in UTC (default: the newest night with drift rows)",
        )
        .string(
            "since",
            "",
            "report every night on or after this one, YYYY-MM-DD in UTC",
        )
        .bool_default(
            "significant-only",
            true,
            "keep only the significant deltas (rank changes are always printed)",
        )
        .string("format", "md", "the output: md (Markdown) or json");
    let Ok(flags) = set.parse(args, stderr) else {
        return Err(EXIT_USAGE);
    };
    let usage = |stderr: &mut Output, message: String| {
        let _ = writeln!(stderr, "maverick drift report: {message}");
        Err(EXIT_USAGE)
    };
    if !flags.args().is_empty() {
        return usage(stderr, "unexpected positional arguments".to_owned());
    }
    let night = flags.string("night");
    let since = flags.string("since");
    let scope = match (night, since) {
        ("", "") => Scope::Newest,
        (text, "") => match parse_night(text) {
            Some(night) => Scope::Night(night),
            None => {
                return usage(
                    stderr,
                    format!(
                        "--night must be a date written YYYY-MM-DD, not {}",
                        quote(text)
                    ),
                );
            }
        },
        ("", text) => match parse_night(text) {
            Some(since) => Scope::Since(since),
            None => {
                return usage(
                    stderr,
                    format!(
                        "--since must be a date written YYYY-MM-DD, not {}",
                        quote(text)
                    ),
                );
            }
        },
        _ => return usage(stderr, "use --night or --since, not both".to_owned()),
    };
    let format = match flags.string("format") {
        "md" => Format::Markdown,
        "json" => Format::Json,
        other => {
            return usage(
                stderr,
                format!("--format must be md or json, not {}", quote(other)),
            );
        }
    };
    Ok((scope, flags.bool("significant-only"), format))
}

/// One night of the report, in the store's order.
#[derive(Debug, Default)]
struct Night {
    counts: NightSummary,
    rank_changes: Vec<DriftRankChange>,
    deltas: Vec<DriftDelta>,
}

/// What a report read: its scope after resolving `Newest`, and its nights newest first.
#[derive(Debug)]
struct Report {
    scope: Scope,
    significant_only: bool,
    /// The covered night of a `Night` scope, or `None` when no drift row exists.
    night: Option<NaiveDate>,
    rank_changes: Vec<DriftRankChange>,
    deltas: Vec<DriftDelta>,
    nights: BTreeMap<NaiveDate, Night>,
}

fn report(args: &[String], lookup: Lookup<'_>, stdout: Output, mut stderr: Output) -> i32 {
    let (scope, significant_only, format) = match parse_report(args, &mut stderr) {
        Ok(parsed) => parsed,
        Err(code) => return code,
    };
    let mut plain_out = stdout.clone();
    let mut plain_err = stderr;
    with_logger(stdout, || {
        let Ok(config) = load_config(lookup) else {
            return EXIT_FAILURE;
        };
        let read = block_on(async {
            let pool = connect(&config.database_url).await.ok_or(None::<String>)?;
            let read = read_report(&pool, scope, significant_only).await;
            pool.close().await;
            read.map_err(|error| Some(error.to_string()))
        });
        let text = match read {
            Ok(Ok(report)) => match format {
                Format::Markdown => Ok(render_markdown(&report)),
                Format::Json => render_json(&report),
            },
            Ok(Err(Some(message))) => Err(message),
            // Connect failure (already logged) or the runtime failed to build.
            Ok(Err(None)) | Err(_) => return EXIT_FAILURE,
        };
        match text {
            Ok(text) => {
                let _ = plain_out.write_all(text.as_bytes());
                EXIT_SUCCESS
            }
            Err(message) => {
                let _ = writeln!(plain_err, "maverick drift report: {message}");
                EXIT_FAILURE
            }
        }
    })
}

async fn read_report(pool: &PgPool, scope: Scope, significant_only: bool) -> sqlx::Result<Report> {
    let (night, since) = match scope {
        Scope::Night(night) => (Some(night), None),
        Scope::Since(since) => (None, Some(since)),
        Scope::Newest => match newest_night(pool).await? {
            Some(night) => (Some(night), None),
            None => {
                return Ok(Report {
                    scope,
                    significant_only,
                    night: None,
                    rank_changes: Vec::new(),
                    deltas: Vec::new(),
                    nights: BTreeMap::new(),
                });
            }
        },
    };
    let rank_changes = all_rank_changes(pool, night, since).await?;
    let deltas = all_deltas(pool, night, since, significant_only).await?;
    let mut nights: BTreeMap<NaiveDate, Night> = BTreeMap::new();
    if let Some(night) = night {
        nights.entry(night).or_default();
    }
    for change in &rank_changes {
        nights
            .entry(change.as_of)
            .or_default()
            .rank_changes
            .push(change.clone());
    }
    for delta in &deltas {
        nights
            .entry(delta.as_of)
            .or_default()
            .deltas
            .push(delta.clone());
    }
    for (as_of, entry) in &mut nights {
        entry.counts = drift::night_summary(pool, *as_of).await?;
    }
    Ok(Report {
        scope,
        significant_only,
        night,
        rank_changes,
        deltas,
        nights,
    })
}

/// The newest night that has a delta or a rank change.
async fn newest_night(pool: &PgPool) -> sqlx::Result<Option<NaiveDate>> {
    let delta = drift::list_deltas(
        pool,
        &DeltaPageQuery {
            page_limit: 1,
            ..DeltaPageQuery::default()
        },
    )
    .await?;
    let change = drift::list_rank_changes(
        pool,
        &RankChangePageQuery {
            page_limit: 1,
            ..RankChangePageQuery::default()
        },
    )
    .await?;
    Ok(delta
        .first()
        .map(|row| row.as_of)
        .max(change.first().map(|row| row.as_of)))
}

async fn all_deltas(
    pool: &PgPool,
    night: Option<NaiveDate>,
    since: Option<NaiveDate>,
    significant_only: bool,
) -> sqlx::Result<Vec<DriftDelta>> {
    let mut rows = Vec::new();
    let mut cursor: Option<DeltaCursor> = None;
    for _ in 0..MAX_PAGES {
        let page = drift::list_deltas(
            pool,
            &DeltaPageQuery {
                since,
                night,
                significant: significant_only.then_some(true),
                cursor: cursor.as_ref(),
                page_limit: PAGE,
                ..DeltaPageQuery::default()
            },
        )
        .await?;
        let full = page.len() == PAGE as usize;
        cursor = page.last().map(DeltaCursor::after);
        rows.extend(page);
        if !full {
            break;
        }
    }
    Ok(rows)
}

async fn all_rank_changes(
    pool: &PgPool,
    night: Option<NaiveDate>,
    since: Option<NaiveDate>,
) -> sqlx::Result<Vec<DriftRankChange>> {
    let mut rows = Vec::new();
    let mut cursor: Option<RankChangeCursor> = None;
    for _ in 0..MAX_PAGES {
        let page = drift::list_rank_changes(
            pool,
            &RankChangePageQuery {
                since,
                night,
                cursor: cursor.as_ref(),
                page_limit: PAGE,
                ..RankChangePageQuery::default()
            },
        )
        .await?;
        let full = page.len() == PAGE as usize;
        cursor = page.last().map(RankChangeCursor::after);
        rows.extend(page);
        if !full {
            break;
        }
    }
    Ok(rows)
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

// ---- output ----

fn night_text(night: NaiveDate) -> String {
    night.format("%Y-%m-%d").to_string()
}

/// `{"rank_changes": [...], "deltas": [...]}` with the API's items, in the API's order.
fn render_json(report: &Report) -> Result<String, String> {
    let rank_changes = report
        .rank_changes
        .iter()
        .map(maverick_api::drift_rank_change_object)
        .collect();
    let deltas = report
        .deltas
        .iter()
        .map(maverick_api::drift_delta_object)
        .collect::<Result<Vec<_>, _>>()?;
    let body = JsonValue::Object(vec![
        ("rank_changes".to_owned(), JsonValue::Array(rank_changes)),
        ("deltas".to_owned(), JsonValue::Array(deltas)),
    ]);
    Ok(marshal(&body) + "\n")
}

/// A number as the API writes it, or `-` for none.
fn number(value: Option<f32>) -> String {
    value.map_or_else(
        || "-".to_owned(),
        |value| encode_f32(value).unwrap_or_else(|_| value.to_string()),
    )
}

/// `1 delta`, `2 deltas`.
fn count(n: i64, one: &str, many: &str) -> String {
    if n == 1 {
        format!("{n} {one}")
    } else {
        format!("{n} {many}")
    }
}

/// A table cell: `|` is escaped so the row keeps its columns.
fn cell(text: &str) -> String {
    text.replace('|', "\\|")
}

/// The Markdown report.
fn render_markdown(report: &Report) -> String {
    let mut out = String::new();
    let title = match (report.scope, report.night) {
        (Scope::Since(since), _) => format!("nights since {}", night_text(since)),
        (_, Some(night)) => night_text(night),
        (_, None) => {
            return "# Drift report\n\nNo drift results are stored yet.\n".to_owned();
        }
    };
    let _ = writeln!(out, "# Drift report: {title}");
    if report.nights.is_empty() {
        let _ = writeln!(out, "\nNo drift results on or after that night.");
        return out;
    }
    if matches!(report.scope, Scope::Since(_)) && report.significant_only {
        let _ = writeln!(
            out,
            "\nA night with no significant delta and no rank change is not listed."
        );
    }
    for (as_of, night) in report.nights.iter().rev() {
        render_night(&mut out, *as_of, night, report.significant_only);
    }
    out
}

fn render_night(out: &mut String, as_of: NaiveDate, night: &Night, significant_only: bool) {
    let counts = night.counts;
    let _ = writeln!(out, "\n## {}\n", night_text(as_of));
    let _ = writeln!(
        out,
        "{}, {}, {}, {}, {}.",
        count(counts.deltas, "delta", "deltas"),
        count(
            counts.significant_improved,
            "significant improvement",
            "significant improvements"
        ),
        count(
            counts.significant_degraded,
            "significant degradation",
            "significant degradations"
        ),
        count(counts.leader_changes, "leader change", "leader changes"),
        count(counts.rank_moves, "top-k move", "top-k moves"),
    );

    let _ = writeln!(out, "\n### Leader changes\n");
    let leaders: Vec<&DriftRankChange> = night
        .rank_changes
        .iter()
        .filter(|change| change.kind == "leader_changed")
        .collect();
    if leaders.is_empty() {
        let _ = writeln!(out, "None.");
    }
    for change in leaders {
        let place = format!("{} tier {}", change.capability, change.difficulty_tier);
        let line = match (change.to_rank, change.other_column_id.as_deref()) {
            (Some(_), Some(old)) => format!("{} replaces {old}", change.model_column_id),
            (Some(_), None) => format!("{} is the first leader", change.model_column_id),
            (None, _) => format!(
                "{} no longer leads, and no column does",
                change.model_column_id
            ),
        };
        let _ = writeln!(out, "- {place}: {line}");
    }

    let heading = if significant_only {
        "Significant deltas"
    } else {
        "Deltas"
    };
    let _ = writeln!(out, "\n### {heading}");
    if night.deltas.is_empty() {
        let _ = writeln!(out, "\nNone.");
        return;
    }
    // The store's order is |z| descending, so each capability keeps it.
    let mut by_capability: BTreeMap<&str, Vec<&DriftDelta>> = BTreeMap::new();
    for delta in &night.deltas {
        by_capability
            .entry(delta.capability.as_str())
            .or_default()
            .push(delta);
    }
    for (capability, deltas) in by_capability {
        let _ = writeln!(out, "\n#### {capability}\n");
        let _ = writeln!(
            out,
            "| tier | column | model | dimension | prev | curr | delta | 7d | 30d | z | direction |"
        );
        let _ = writeln!(out, "|---|---|---|---|---|---|---|---|---|---|---|");
        for delta in deltas {
            let model = format!("{}/{}", delta.provider, delta.model_id);
            let _ = writeln!(
                out,
                "| {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} |",
                delta.difficulty_tier,
                cell(&delta.model_column_id),
                cell(&model),
                cell(&delta.dimension),
                number(Some(delta.prev)),
                number(Some(delta.curr)),
                number(Some(delta.delta_prev)),
                number(delta.delta_7d),
                number(delta.delta_30d),
                number(Some(delta.z)),
                cell(&delta.direction),
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> (Result<(Scope, bool, Format), i32>, String) {
        let args: Vec<String> = args.iter().map(|arg| (*arg).to_owned()).collect();
        let buffer = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut stderr = Output::new(Shared(buffer.clone()));
        let parsed = parse_report(&args, &mut stderr);
        let text = String::from_utf8(buffer.lock().expect("lock").clone()).expect("utf8");
        (parsed, text)
    }

    #[derive(Clone)]
    struct Shared(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

    impl std::io::Write for Shared {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().expect("lock").extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    fn night(text: &str) -> NaiveDate {
        parse_night(text).expect("night")
    }

    #[test]
    fn the_defaults_are_the_newest_night_significant_only_markdown() {
        assert_eq!(parse(&[]).0, Ok((Scope::Newest, true, Format::Markdown)));
        assert_eq!(
            parse(&[
                "--night",
                "2031-04-07",
                "--significant-only=false",
                "--format=json"
            ])
            .0,
            Ok((Scope::Night(night("2031-04-07")), false, Format::Json))
        );
        assert_eq!(
            parse(&["--since=2031-04-01"]).0,
            Ok((Scope::Since(night("2031-04-01")), true, Format::Markdown))
        );
    }

    #[test]
    fn a_night_is_a_real_date_in_its_one_spelling() {
        assert_eq!(parse_night("2031-04-07"), Some(night("2031-04-07")));
        for bad in [
            "",
            "2031-4-7",
            "2031-02-30",
            "20310407",
            "2031-04-07T00:00:00Z",
            " 2031-04-07",
        ] {
            assert_eq!(parse_night(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn number_writes_the_api_spelling_or_a_dash() {
        assert_eq!(number(Some(0.25)), "0.25");
        assert_eq!(number(Some(-1.5)), "-1.5");
        assert_eq!(number(None), "-");
        assert_eq!(cell("a|b"), "a\\|b");
        assert_eq!(count(0, "delta", "deltas"), "0 deltas");
        assert_eq!(count(1, "delta", "deltas"), "1 delta");
        assert_eq!(count(2, "delta", "deltas"), "2 deltas");
    }
}
