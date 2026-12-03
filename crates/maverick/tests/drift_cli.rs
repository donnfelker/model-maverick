//! D56: the hidden `maverick drift report` command (gap plan §3.2, bead
//! model-maverick-y7zj.3.8) on real Postgres (testcontainers), plus every usage error.
//!
//! The store holds two nights of hand-written drift rows over three columns. The checks:
//! the newest night's Markdown report (an insta snapshot), the JSON items (the API's
//! shapes and order), `--since` with every delta, an empty store, and a night with no
//! rows.

use std::io::{self, Write};
use std::sync::{Arc, LazyLock, Mutex};

use chrono::NaiveDate;
use maverick_cli::{DRIFT_USAGE, MAIN_USAGE, Output, run};
use maverick_store::catalog::{self, NewModelColumn};
use maverick_store::drift::{self, DriftNight, NewDriftDelta, NewDriftRankChange};
use maverick_store::{JsonRawValue, MIGRATOR};
use maverick_testdb::{Schema, database};
use serde_json::{Value, json};
use sqlx::PgPool;

static SCHEMA: LazyLock<Schema> = LazyLock::new(|| Schema::sqlx(&MIGRATOR));

/// A closed loopback port: nothing outbound can leave the test.
const CLOSED: &str = "http://127.0.0.1:9";

#[derive(Clone)]
struct Shared(Arc<Mutex<Vec<u8>>>);

impl Write for Shared {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.lock().expect("lock").extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// One CLI invocation on a blocking thread (`run` builds its own runtime).
async fn cli(args: &[&str], env: Vec<(String, String)>) -> (i32, String, String) {
    let args: Vec<String> = args.iter().map(|arg| (*arg).to_owned()).collect();
    tokio::task::spawn_blocking(move || {
        let out = Arc::new(Mutex::new(Vec::new()));
        let err = Arc::new(Mutex::new(Vec::new()));
        let lookup = |name: &str| {
            env.iter()
                .find(|(key, _)| key == name)
                .map(|(_, value)| value.clone())
        };
        let code = run(
            &args,
            &lookup,
            Output::new(Shared(out.clone())),
            Output::new(Shared(err.clone())),
        );
        let read = |buffer: &Arc<Mutex<Vec<u8>>>| {
            String::from_utf8(buffer.lock().expect("lock").clone()).expect("utf8")
        };
        (code, read(&out), read(&err))
    })
    .await
    .expect("join")
}

fn env(database_url: &str) -> Vec<(String, String)> {
    [
        ("MAVERICK_ROLE", "origin".to_owned()),
        ("MAVERICK_DATABASE_URL", database_url.to_owned()),
        ("MAVERICK_CAPTURE_MASTER_KEY", "ab".repeat(32)),
        ("MAVERICK_INTERNAL_TOKENS", "ops:s3cret".to_owned()),
        ("MAVERICK_MODELS_DEV_PRICE_URL", CLOSED.to_owned()),
    ]
    .into_iter()
    .map(|(name, value)| (name.to_owned(), value))
    .collect()
}

#[tokio::test]
async fn drift_is_hidden_and_rejects_bad_usage_before_the_config() {
    assert!(
        !MAIN_USAGE.contains("drift"),
        "Go's usage text is unchanged"
    );
    let (code, out, err) = cli(&["drift"], Vec::new()).await;
    assert_eq!((code, out.as_str(), err.as_str()), (2, "", DRIFT_USAGE));
    let (code, out, err) = cli(&["drift", "show"], Vec::new()).await;
    assert_eq!(
        (code, out.as_str(), err),
        (
            2,
            "",
            format!("maverick drift: unknown subcommand \"show\"\n\n{DRIFT_USAGE}")
        )
    );
    // No environment at all: each error comes from the flags, before the config.
    for (args, message) in [
        (
            vec!["--night", "2031-4-7"],
            "--night must be a date written YYYY-MM-DD, not \"2031-4-7\"",
        ),
        (
            vec!["--night", "2031-02-30"],
            "--night must be a date written YYYY-MM-DD, not \"2031-02-30\"",
        ),
        (
            vec!["--since", "yesterday"],
            "--since must be a date written YYYY-MM-DD, not \"yesterday\"",
        ),
        (
            vec!["--night", "2031-04-07", "--since", "2031-04-01"],
            "use --night or --since, not both",
        ),
        (
            vec!["--format", "csv"],
            "--format must be md or json, not \"csv\"",
        ),
        (vec!["extra"], "unexpected positional arguments"),
    ] {
        let mut full = vec!["drift", "report"];
        full.extend(args.iter().copied());
        let (code, out, err) = cli(&full, Vec::new()).await;
        assert_eq!(
            (code, out.as_str(), err),
            (2, "", format!("maverick drift report: {message}\n")),
            "{args:?}"
        );
    }
    // An unknown flag and a bad bool are Go flag errors, with the flag usage.
    let (code, out, err) = cli(&["drift", "report", "--nope"], Vec::new()).await;
    assert_eq!((code, out.as_str()), (2, ""));
    assert!(
        err.starts_with("flag provided but not defined: -nope\nUsage of drift report:\n"),
        "{err}"
    );
    assert!(
        err.contains("  -significant-only\n    \tkeep only the significant deltas (rank changes are always printed) (default true)\n"),
        "{err}"
    );
    let (code, _, err) = cli(&["drift", "report", "--significant-only=maybe"], Vec::new()).await;
    assert_eq!(code, 2);
    assert!(
        err.starts_with("invalid boolean value \"maybe\" for -significant-only: parse error\n"),
        "{err}"
    );
}

fn raw(text: &str) -> Box<JsonRawValue> {
    JsonRawValue::from_string(text.to_owned()).expect("json")
}

async fn seed_column(pool: &PgPool, id: &str, provider: &str, model: &str) {
    catalog::create_model_column(
        pool,
        &NewModelColumn {
            id,
            provider,
            model_id: model,
            endpoint: "direct",
            settings: &raw("{}"),
            status: "active",
            pricing: &raw(r#"{"input_per_mtok": 3.0, "output_per_mtok": 15.0}"#),
            quality_source_column_id: None,
            cold_start_until: None,
            deprecation_date: None,
            execution_aliases: None,
            retention_mode: None,
            retention_verified_at: None,
            retention_valid_until: None,
            retention_source: None,
            execution_alias_retention: None,
            param_constraints: None,
        },
    )
    .await
    .expect("column");
}

#[allow(clippy::too_many_arguments)]
fn delta(
    column: &str,
    capability: &str,
    tier: i16,
    dimension: &str,
    (prev, curr): (f32, f32),
    week: Option<f32>,
    z: f32,
    significant: bool,
) -> NewDriftDelta {
    let direction = match (significant, curr > prev) {
        (false, _) => "none",
        (true, true) => "improved",
        (true, false) => "degraded",
    };
    NewDriftDelta {
        model_column_id: column.to_owned(),
        capability: capability.to_owned(),
        difficulty_tier: tier,
        dimension: dimension.to_owned(),
        prev,
        curr,
        delta_prev: curr - prev,
        delta_7d: week,
        delta_30d: None,
        z,
        direction: direction.to_owned(),
        significant,
        matrix_version: "corpus-drift".to_owned(),
    }
}

fn change(
    capability: &str,
    tier: i16,
    kind: &str,
    column: &str,
    (from, to): (Option<i32>, Option<i32>),
    other: Option<&str>,
) -> NewDriftRankChange {
    NewDriftRankChange {
        capability: capability.to_owned(),
        difficulty_tier: tier,
        kind: kind.to_owned(),
        model_column_id: column.to_owned(),
        from_rank: from,
        to_rank: to,
        other_column_id: other.map(str::to_owned),
        matrix_version: "corpus-drift".to_owned(),
    }
}

fn date(text: &str) -> NaiveDate {
    NaiveDate::parse_from_str(text, "%Y-%m-%d").expect("date")
}

/// Two nights. 2031-04-07: two capabilities, five deltas (four significant), every kind
/// of leader change and one top-k move. 2031-04-06: one insignificant delta only.
async fn seed_nights(pool: &PgPool) {
    seed_column(pool, "col_a", "anthropic", "claude-a").await;
    seed_column(pool, "col_b", "openai", "gpt-b").await;
    seed_column(pool, "col_c", "google", "gemini-c").await;
    let mut conn = pool.acquire().await.expect("conn");
    let newest = [
        delta(
            "col_b",
            "structured_extraction",
            2,
            "quality",
            (0.5, 0.75),
            Some(0.25),
            4.5,
            true,
        ),
        delta(
            "col_a",
            "structured_extraction",
            2,
            "quality",
            (0.75, 0.5),
            None,
            -6.0,
            true,
        ),
        delta(
            "col_c",
            "structured_extraction",
            1,
            "pass_rate",
            (0.5, 0.625),
            Some(0.125),
            0.5,
            false,
        ),
        delta(
            "col_a",
            "code_generation",
            3,
            "quality",
            (0.25, 0.5),
            None,
            3.25,
            true,
        ),
        delta(
            "col_c",
            "code_generation",
            3,
            "pass_rate",
            (0.0625, 0.03125),
            None,
            -2.75,
            true,
        ),
    ];
    let changes = [
        change(
            "structured_extraction",
            2,
            "leader_changed",
            "col_b",
            (Some(1), Some(0)),
            Some("col_a"),
        ),
        change(
            "structured_extraction",
            2,
            "rank_moved",
            "col_c",
            (Some(3), Some(2)),
            None,
        ),
        change(
            "code_generation",
            3,
            "leader_changed",
            "col_a",
            (None, Some(0)),
            None,
        ),
        change(
            "code_generation",
            1,
            "leader_changed",
            "col_c",
            (Some(0), None),
            None,
        ),
    ];
    drift::replace_night(
        &mut conn,
        &DriftNight {
            as_of: date("2031-04-07"),
            batch_id: None,
            deltas: &newest,
            rank_changes: &changes,
        },
    )
    .await
    .expect("newest night");
    let older = [delta(
        "col_a",
        "structured_extraction",
        2,
        "quality",
        (0.75, 0.75),
        Some(0.0),
        0.0,
        false,
    )];
    drift::replace_night(
        &mut conn,
        &DriftNight {
            as_of: date("2031-04-06"),
            batch_id: None,
            deltas: &older,
            rank_changes: &[],
        },
    )
    .await
    .expect("older night");
}

#[tokio::test]
async fn report_prints_the_stored_nights() {
    let Some(db) = database(&SCHEMA).await else {
        return;
    };
    let pool = db.pool().await;
    let env = env(db.url());

    // An empty store: no night to default to.
    let (code, out, err) = cli(&["drift", "report"], env.clone()).await;
    assert_eq!((code, err.as_str()), (0, ""));
    assert_eq!(out, "# Drift report\n\nNo drift results are stored yet.\n");
    let (code, out, _) = cli(&["drift", "report", "--format", "json"], env.clone()).await;
    assert_eq!(
        (code, out.as_str()),
        (0, "{\"rank_changes\":[],\"deltas\":[]}\n")
    );

    seed_nights(&pool).await;

    // The newest night by default, as Markdown.
    let (code, out, err) = cli(&["drift", "report"], env.clone()).await;
    assert_eq!((code, err.as_str()), (0, ""));
    insta::assert_snapshot!("newest_night", out);
    let (_, explicit, _) = cli(&["drift", "report", "--night", "2031-04-07"], env.clone()).await;
    assert_eq!(explicit, out, "--night of the newest night is the default");

    // JSON: the API's items and order (|z| descending), significant deltas only.
    let (code, out, err) = cli(
        &["drift", "report", "--night=2031-04-07", "--format=json"],
        env.clone(),
    )
    .await;
    assert_eq!((code, err.as_str()), (0, ""));
    let body: Value = serde_json::from_str(&out).expect("json");
    let changes = body["rank_changes"].as_array().expect("rank changes");
    let order: Vec<(&str, &str, &str)> = changes
        .iter()
        .map(|item| {
            (
                item["capability"].as_str().expect("capability"),
                item["kind"].as_str().expect("kind"),
                item["column_id"].as_str().expect("column"),
            )
        })
        .collect();
    assert_eq!(
        order,
        [
            ("code_generation", "leader_changed", "col_c"),
            ("code_generation", "leader_changed", "col_a"),
            ("structured_extraction", "leader_changed", "col_b"),
            ("structured_extraction", "rank_moved", "col_c"),
        ]
    );
    assert_eq!(
        changes[2],
        json!({"as_of": "2031-04-07", "capability": "structured_extraction", "difficulty": 2,
               "kind": "leader_changed", "column_id": "col_b", "from_rank": 1, "to_rank": 0,
               "other_column_id": "col_a"})
    );
    let deltas = body["deltas"].as_array().expect("deltas");
    let z: Vec<f64> = deltas
        .iter()
        .map(|item| item["z"].as_f64().expect("z"))
        .collect();
    assert_eq!(z, [-6.0, 4.5, 3.25, -2.75]);
    assert_eq!(
        deltas[1],
        json!({"as_of": "2031-04-07", "column_id": "col_b", "provider": "openai",
               "model": "gpt-b", "endpoint": "direct", "capability": "structured_extraction",
               "difficulty": 2, "dimension": "quality", "prev": 0.5, "curr": 0.75,
               "delta_prev": 0.25, "delta_7d": 0.25, "delta_30d": null, "z": 4.5,
               "direction": "improved", "significant": true,
               "matrix_version": "corpus-drift"})
    );

    // --since with every delta: both nights, newest first, the older one included.
    let (code, out, err) = cli(
        &[
            "drift",
            "report",
            "--since",
            "2031-04-06",
            "--significant-only=false",
        ],
        env.clone(),
    )
    .await;
    assert_eq!((code, err.as_str()), (0, ""));
    insta::assert_snapshot!("since_every_delta", out);

    // --since, significant only: the older night has nothing to list.
    let (code, out, _) = cli(&["drift", "report", "--since", "2031-04-06"], env.clone()).await;
    assert_eq!(code, 0);
    assert!(out.contains("## 2031-04-07\n"), "{out}");
    assert!(!out.contains("## 2031-04-06\n"), "{out}");
    assert!(out.contains("A night with no significant delta and no rank change is not listed."));

    // A night with no rows prints its zero counts.
    let (code, out, _) = cli(&["drift", "report", "--night", "2031-04-01"], env.clone()).await;
    assert_eq!(code, 0);
    assert_eq!(
        out,
        "# Drift report: 2031-04-01\n\n## 2031-04-01\n\n0 deltas, 0 significant improvements, \
         0 significant degradations, 0 leader changes, 0 top-k moves.\n\n### Leader changes\n\n\
         None.\n\n### Significant deltas\n\nNone.\n"
    );
    // --since after the last night: nothing.
    let (code, out, _) = cli(&["drift", "report", "--since", "2031-05-01"], env).await;
    assert_eq!(code, 0);
    assert_eq!(
        out,
        "# Drift report: nights since 2031-05-01\n\nNo drift results on or after that night.\n"
    );
    pool.close().await;
    db.close().await;
}
