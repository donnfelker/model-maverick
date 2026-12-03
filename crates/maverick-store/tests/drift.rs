//! Bead y7zj.3.5: the drift tables on real Postgres. A night is replaced whole and in
//! one transaction, the lists page through a stable keyset, and the night summary counts
//! by hand. The expected orders and counts below are worked out by hand from the seed. A
//! batch keeps the night its drift report covered (bead y7zj.3.7).

use std::sync::LazyLock;

use chrono::NaiveDate;
use maverick_store::drift::{
    self, DeltaCursor, DeltaPageQuery, DriftDelta, DriftNight, DriftRankChange, NewDriftDelta,
    NewDriftRankChange, NightSummary, RankChangeCursor, RankChangePageQuery, ReplacedNight,
};
use maverick_store::{MIGRATOR, sqlstate};
use maverick_testdb::Schema;
use sqlx::PgPool;

static SCHEMA: LazyLock<Schema> = LazyLock::new(|| Schema::sqlx(&MIGRATOR));

fn night(day: u32) -> NaiveDate {
    NaiveDate::from_ymd_opt(2026, 11, day).expect("date")
}

async fn seed_columns(pool: &PgPool) {
    sqlx::raw_sql(
        "insert into model_columns (id, provider, model_id, endpoint) values
             ('col_a', 'anthropic', 'claude-a', 'direct'),
             ('col_b', 'openai', 'gpt-b', 'azure'),
             ('col_c', 'google', 'gemini-c', 'vertex');",
    )
    .execute(pool)
    .await
    .expect("columns");
}

/// A delta whose values are exact in `real`.
fn delta(
    column: &str,
    capability: &str,
    tier: i16,
    dimension: &str,
    z: f32,
    direction: &str,
    significant: bool,
) -> NewDriftDelta {
    NewDriftDelta {
        model_column_id: column.to_owned(),
        capability: capability.to_owned(),
        difficulty_tier: tier,
        dimension: dimension.to_owned(),
        prev: 0.75,
        curr: 0.5,
        delta_prev: -0.25,
        delta_7d: Some(-0.125),
        delta_30d: None,
        z,
        direction: direction.to_owned(),
        significant,
        matrix_version: "2026-10-01".to_owned(),
    }
}

fn rank_change(
    capability: &str,
    tier: i16,
    kind: &str,
    column: &str,
    from: Option<i32>,
    to: Option<i32>,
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
        matrix_version: "2026-10-01".to_owned(),
    }
}

async fn replace(
    pool: &PgPool,
    day: u32,
    batch_id: Option<&str>,
    deltas: &[NewDriftDelta],
    rank_changes: &[NewDriftRankChange],
) -> sqlx::Result<ReplacedNight> {
    let mut conn = pool.acquire().await.expect("connection");
    drift::replace_night(
        &mut conn,
        &DriftNight {
            as_of: night(day),
            batch_id,
            deltas,
            rank_changes,
        },
    )
    .await
}

/// Night 2 has five deltas and night 1 has two. In list order they are d1, d3, d2, d5, d4,
/// then d6, d7: night descending, `|z|` descending, then (capability, tier, column,
/// dimension) ascending. d2 and d3 tie at `|z|` 2.5 with opposite signs, and d4 and d5 tie
/// at 0.5, so the tie-break decides both pairs.
fn night_2_deltas() -> Vec<NewDriftDelta> {
    vec![
        delta("col_a", "extraction", 1, "quality", -4.0, "degraded", true), // d1
        delta("col_b", "extraction", 1, "quality", 2.5, "improved", true),  // d2
        delta(
            "col_a",
            "extraction",
            1,
            "pass_rate",
            -2.5,
            "degraded",
            true,
        ), // d3
        delta(
            "col_c",
            "coding",
            2,
            "latency_p50_ms",
            0.5,
            "degraded",
            false,
        ), // d4
        delta(
            "col_a",
            "coding",
            2,
            "latency_p50_ms",
            -0.5,
            "improved",
            false,
        ), // d5
    ]
}

fn night_1_deltas() -> Vec<NewDriftDelta> {
    vec![
        delta("col_b", "extraction", 1, "quality", -3.0, "degraded", true), // d6
        delta("col_a", "extraction", 1, "quality", 1.0, "improved", false), // d7
    ]
}

const D1: &str = "2026-11-02 col_a extraction 1 quality";
const D2: &str = "2026-11-02 col_b extraction 1 quality";
const D3: &str = "2026-11-02 col_a extraction 1 pass_rate";
const D4: &str = "2026-11-02 col_c coding 2 latency_p50_ms";
const D5: &str = "2026-11-02 col_a coding 2 latency_p50_ms";
const D6: &str = "2026-11-01 col_b extraction 1 quality";
const D7: &str = "2026-11-01 col_a extraction 1 quality";

fn delta_key(row: &DriftDelta) -> String {
    format!(
        "{} {} {} {} {}",
        row.as_of, row.model_column_id, row.capability, row.difficulty_tier, row.dimension
    )
}

/// Night 2 in list order: r4 (coding sorts first), then extraction tier 1's leader change
/// r1 before its moves r2 and r3 (kind, then column). Night 1: r5.
fn night_2_rank_changes() -> Vec<NewDriftRankChange> {
    vec![
        rank_change(
            "extraction",
            1,
            "leader_changed",
            "col_b",
            Some(1),
            Some(0),
            Some("col_a"),
        ), // r1
        rank_change(
            "extraction",
            1,
            "rank_moved",
            "col_a",
            Some(0),
            Some(1),
            None,
        ), // r2
        rank_change("extraction", 1, "rank_moved", "col_c", None, Some(2), None), // r3
        rank_change(
            "coding",
            2,
            "leader_changed",
            "col_c",
            Some(1),
            Some(0),
            Some("col_a"),
        ), // r4
    ]
}

fn night_1_rank_changes() -> Vec<NewDriftRankChange> {
    vec![rank_change(
        "extraction",
        1,
        "rank_moved",
        "col_b",
        Some(2),
        Some(3),
        None,
    )] // r5
}

const R1: &str = "2026-11-02 extraction 1 leader_changed col_b";
const R2: &str = "2026-11-02 extraction 1 rank_moved col_a";
const R3: &str = "2026-11-02 extraction 1 rank_moved col_c";
const R4: &str = "2026-11-02 coding 2 leader_changed col_c";
const R5: &str = "2026-11-01 extraction 1 rank_moved col_b";

fn rank_key(row: &DriftRankChange) -> String {
    format!(
        "{} {} {} {} {}",
        row.as_of, row.capability, row.difficulty_tier, row.kind, row.model_column_id
    )
}

async fn seed_two_nights(pool: &PgPool) {
    seed_columns(pool).await;
    replace(
        pool,
        2,
        Some("bat_2"),
        &night_2_deltas(),
        &night_2_rank_changes(),
    )
    .await
    .expect("night 2");
    replace(
        pool,
        1,
        Some("bat_1"),
        &night_1_deltas(),
        &night_1_rank_changes(),
    )
    .await
    .expect("night 1");
}

async fn deltas(pool: &PgPool, query: DeltaPageQuery<'_>) -> Vec<String> {
    drift::list_deltas(
        pool,
        &DeltaPageQuery {
            page_limit: 100,
            ..query
        },
    )
    .await
    .expect("list deltas")
    .iter()
    .map(delta_key)
    .collect()
}

async fn rank_changes(pool: &PgPool, query: RankChangePageQuery<'_>) -> Vec<String> {
    drift::list_rank_changes(
        pool,
        &RankChangePageQuery {
            page_limit: 100,
            ..query
        },
    )
    .await
    .expect("list rank changes")
    .iter()
    .map(rank_key)
    .collect()
}

#[tokio::test]
async fn a_night_round_trips_every_field_with_its_columns_catalog_names() {
    let Some(db) = maverick_testdb::database(&SCHEMA).await else {
        return;
    };
    let pool = db.pool().await;
    seed_columns(&pool).await;
    let written = NewDriftDelta {
        delta_30d: Some(0.0625),
        ..delta(
            "col_b",
            "extraction",
            3,
            "cost_per_run_usd",
            -2.25,
            "improved",
            true,
        )
    };
    let replaced = replace(
        &pool,
        2,
        Some("bat_9"),
        std::slice::from_ref(&written),
        &[
            // col_b leads now and col_a led before.
            rank_change(
                "extraction",
                3,
                "leader_changed",
                "col_b",
                None,
                Some(0),
                Some("col_a"),
            ),
            // No column leads writing tier 3 now: the row is the earlier leader.
            rank_change("writing", 3, "leader_changed", "col_a", Some(0), None, None),
        ],
    )
    .await
    .expect("replace");
    assert_eq!(
        replaced,
        ReplacedNight {
            deleted_deltas: 0,
            deleted_rank_changes: 0,
            inserted_deltas: 1,
            inserted_rank_changes: 2,
        }
    );

    let rows = drift::list_deltas(
        &pool,
        &DeltaPageQuery {
            page_limit: 10,
            ..DeltaPageQuery::default()
        },
    )
    .await
    .expect("list");
    assert_eq!(rows.len(), 1);
    assert_eq!(
        rows[0],
        DriftDelta {
            as_of: night(2),
            model_column_id: "col_b".to_owned(),
            provider: "openai".to_owned(),
            model_id: "gpt-b".to_owned(),
            endpoint: "azure".to_owned(),
            capability: "extraction".to_owned(),
            difficulty_tier: 3,
            dimension: "cost_per_run_usd".to_owned(),
            prev: 0.75,
            curr: 0.5,
            delta_prev: -0.25,
            delta_7d: Some(-0.125),
            delta_30d: Some(0.0625),
            z: -2.25,
            direction: "improved".to_owned(),
            significant: true,
            batch_id: Some("bat_9".to_owned()),
            matrix_version: "2026-10-01".to_owned(),
            created_at: rows[0].created_at,
        }
    );
    let ranks = drift::list_rank_changes(
        &pool,
        &RankChangePageQuery {
            page_limit: 10,
            ..RankChangePageQuery::default()
        },
    )
    .await
    .expect("list");
    assert_eq!(
        ranks,
        [
            DriftRankChange {
                as_of: night(2),
                capability: "extraction".to_owned(),
                difficulty_tier: 3,
                kind: "leader_changed".to_owned(),
                model_column_id: "col_b".to_owned(),
                from_rank: None,
                to_rank: Some(0),
                other_column_id: Some("col_a".to_owned()),
                matrix_version: "2026-10-01".to_owned(),
                created_at: ranks[0].created_at,
            },
            DriftRankChange {
                as_of: night(2),
                capability: "writing".to_owned(),
                difficulty_tier: 3,
                kind: "leader_changed".to_owned(),
                model_column_id: "col_a".to_owned(),
                from_rank: Some(0),
                to_rank: None,
                other_column_id: None,
                matrix_version: "2026-10-01".to_owned(),
                created_at: ranks[1].created_at,
            },
        ]
    );
    pool.close().await;
    db.close().await;
}

#[tokio::test]
async fn a_replica_night_has_no_batch() {
    let Some(db) = maverick_testdb::database(&SCHEMA).await else {
        return;
    };
    let pool = db.pool().await;
    seed_columns(&pool).await;
    replace(&pool, 2, None, &night_2_deltas(), &[])
        .await
        .expect("replace");
    let rows = drift::list_deltas(
        &pool,
        &DeltaPageQuery {
            page_limit: 10,
            ..DeltaPageQuery::default()
        },
    )
    .await
    .expect("list");
    assert_eq!(rows.len(), 5);
    assert!(rows.iter().all(|row| row.batch_id.is_none()), "{rows:?}");
    pool.close().await;
    db.close().await;
}

#[tokio::test]
async fn a_rerun_replaces_only_its_own_night() {
    let Some(db) = maverick_testdb::database(&SCHEMA).await else {
        return;
    };
    let pool = db.pool().await;
    seed_two_nights(&pool).await;
    let before = drift::list_deltas(
        &pool,
        &DeltaPageQuery {
            page_limit: 100,
            ..DeltaPageQuery::default()
        },
    )
    .await
    .expect("list");

    // The same rows again: every row is deleted and inserted, and the night reads the
    // same (the insert time aside).
    let again = replace(
        &pool,
        2,
        Some("bat_2"),
        &night_2_deltas(),
        &night_2_rank_changes(),
    )
    .await
    .expect("rerun");
    assert_eq!(
        again,
        ReplacedNight {
            deleted_deltas: 5,
            deleted_rank_changes: 4,
            inserted_deltas: 5,
            inserted_rank_changes: 4,
        }
    );
    let after = drift::list_deltas(
        &pool,
        &DeltaPageQuery {
            page_limit: 100,
            ..DeltaPageQuery::default()
        },
    )
    .await
    .expect("list");
    let without_time = |rows: &[DriftDelta]| {
        rows.iter()
            .map(|row| DriftDelta {
                created_at: chrono::DateTime::UNIX_EPOCH,
                ..row.clone()
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(without_time(&after), without_time(&before));

    // A different set for night 2 replaces night 2 and leaves night 1 alone.
    let fewer = replace(
        &pool,
        2,
        Some("bat_3"),
        &night_2_deltas()[..1],
        &night_2_rank_changes()[3..],
    )
    .await
    .expect("fewer");
    assert_eq!(
        fewer,
        ReplacedNight {
            deleted_deltas: 5,
            deleted_rank_changes: 4,
            inserted_deltas: 1,
            inserted_rank_changes: 1,
        }
    );
    assert_eq!(deltas(&pool, DeltaPageQuery::default()).await, [D1, D6, D7]);
    assert_eq!(
        rank_changes(&pool, RankChangePageQuery::default()).await,
        [R4, R5]
    );
    let batch: Option<String> =
        sqlx::query_scalar("select batch_id from drift_deltas where as_of = '2026-11-02'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(batch.as_deref(), Some("bat_3"));

    // An empty night clears the night.
    let cleared = replace(&pool, 2, Some("bat_4"), &[], &[])
        .await
        .expect("clear");
    assert_eq!(
        cleared,
        ReplacedNight {
            deleted_deltas: 1,
            deleted_rank_changes: 1,
            inserted_deltas: 0,
            inserted_rank_changes: 0,
        }
    );
    assert_eq!(deltas(&pool, DeltaPageQuery::default()).await, [D6, D7]);
    assert_eq!(
        rank_changes(&pool, RankChangePageQuery::default()).await,
        [R5]
    );
    pool.close().await;
    db.close().await;
}

#[tokio::test]
async fn a_failed_night_rolls_back_whole_and_keeps_the_earlier_rows() {
    let Some(db) = maverick_testdb::database(&SCHEMA).await else {
        return;
    };
    let pool = db.pool().await;
    seed_two_nights(&pool).await;
    let good = night_2_deltas();
    let ranks = night_2_rank_changes();

    // The bad row comes last, after the deletes and the good rows.
    let mut bad_direction = good.clone();
    bad_direction.push(delta(
        "col_c",
        "extraction",
        1,
        "quality",
        1.0,
        "sideways",
        false,
    ));
    let mut unknown_column = good.clone();
    unknown_column.push(delta(
        "col_zz",
        "extraction",
        1,
        "quality",
        1.0,
        "none",
        false,
    ));
    let mut bad_kind = ranks.clone();
    bad_kind.push(rank_change(
        "extraction",
        2,
        "promoted",
        "col_a",
        None,
        Some(0),
        None,
    ));
    let mut twice = ranks.clone();
    twice.push(ranks[0].clone());
    let mut unknown_other = ranks.clone();
    unknown_other.push(rank_change(
        "extraction",
        2,
        "leader_changed",
        "col_a",
        None,
        Some(0),
        Some("col_zz"),
    ));

    let cases: [(&str, &[NewDriftDelta], &[NewDriftRankChange], &str); 5] = [
        ("direction check", &bad_direction, &ranks, "23514"),
        ("column foreign key", &unknown_column, &ranks, "23503"),
        ("kind check", &good, &bad_kind, "23514"),
        ("one event per kind and column", &good, &twice, "23505"),
        ("other column foreign key", &good, &unknown_other, "23503"),
    ];
    for (label, bad_deltas, bad_ranks, code) in cases {
        let error = replace(&pool, 2, Some("bat_bad"), bad_deltas, bad_ranks)
            .await
            .expect_err(label);
        assert_eq!(sqlstate(&error).as_deref(), Some(code), "{label}: {error}");
        assert_eq!(
            deltas(&pool, DeltaPageQuery::default()).await,
            [D1, D3, D2, D5, D4, D6, D7],
            "{label}"
        );
        assert_eq!(
            rank_changes(&pool, RankChangePageQuery::default()).await,
            [R4, R1, R2, R3, R5],
            "{label}"
        );
    }
    let batches: Vec<String> =
        sqlx::query_scalar("select distinct batch_id from drift_deltas order by 1")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(batches, ["bat_1", "bat_2"]);
    pool.close().await;
    db.close().await;
}

#[tokio::test]
async fn replace_night_joins_the_callers_transaction() {
    let Some(db) = maverick_testdb::database(&SCHEMA).await else {
        return;
    };
    let pool = db.pool().await;
    seed_two_nights(&pool).await;
    let night_3 = DriftNight {
        as_of: night(3),
        batch_id: Some("bat_3"),
        deltas: &night_1_deltas(),
        rank_changes: &night_1_rank_changes(),
    };

    // Rolled back by the caller: night 3 never appears, and night 2's delete is undone.
    let mut tx = pool.begin().await.expect("begin");
    drift::replace_night(&mut tx, &night_3)
        .await
        .expect("night 3");
    drift::replace_night(
        &mut tx,
        &DriftNight {
            as_of: night(2),
            batch_id: None,
            deltas: &[],
            rank_changes: &[],
        },
    )
    .await
    .expect("clear night 2");
    tx.rollback().await.expect("rollback");
    assert_eq!(
        deltas(&pool, DeltaPageQuery::default()).await,
        [D1, D3, D2, D5, D4, D6, D7]
    );

    // Committed by the caller, with its own write in the same transaction.
    let mut tx = pool.begin().await.expect("begin");
    drift::replace_night(&mut tx, &night_3)
        .await
        .expect("night 3");
    sqlx::query(
        "insert into batches (id, kind, batch_window, status)
         values ('bat_3', 'nightly_smoke', '2026-11-03', 'completed')",
    )
    .execute(&mut *tx)
    .await
    .expect("batch row");
    tx.commit().await.expect("commit");
    assert_eq!(
        deltas(
            &pool,
            DeltaPageQuery {
                night: Some(night(3)),
                ..DeltaPageQuery::default()
            }
        )
        .await,
        [
            "2026-11-03 col_b extraction 1 quality",
            "2026-11-03 col_a extraction 1 quality"
        ]
    );
    pool.close().await;
    db.close().await;
}

#[tokio::test]
async fn delta_pages_follow_a_stable_keyset_across_nights_and_ties() {
    let Some(db) = maverick_testdb::database(&SCHEMA).await else {
        return;
    };
    let pool = db.pool().await;
    seed_two_nights(&pool).await;
    let all = [D1, D3, D2, D5, D4, D6, D7];
    assert_eq!(deltas(&pool, DeltaPageQuery::default()).await, all);

    // Page size 1 puts a page boundary between every pair, so every branch of the keyset
    // runs: a lower |z| (D1 to D3), an |z| tie (D3 to D2, D5 to D4), and an earlier night
    // (D4 to D6).
    for size in [1, 2, 3, 7] {
        let mut seen = Vec::new();
        let mut cursor: Option<DeltaCursor> = None;
        let mut pages = 0;
        loop {
            let mut rows = drift::list_deltas(
                &pool,
                &DeltaPageQuery {
                    cursor: cursor.as_ref(),
                    page_limit: size + 1,
                    ..DeltaPageQuery::default()
                },
            )
            .await
            .expect("page");
            pages += 1;
            assert!(pages <= all.len(), "size {size}: the pages do not end");
            let more = rows.len() > size as usize;
            rows.truncate(size as usize);
            seen.extend(rows.iter().map(delta_key));
            match rows.last() {
                Some(last) if more => cursor = Some(DeltaCursor::after(last)),
                _ => break,
            }
        }
        assert_eq!(seen, all, "size {size}");
        assert_eq!(pages, all.len().div_ceil(size as usize), "size {size}");
    }

    // The cursor carries |z|, so a negative z resumes like a positive one.
    let d3 = drift::list_deltas(
        &pool,
        &DeltaPageQuery {
            dimension: "pass_rate",
            page_limit: 1,
            ..DeltaPageQuery::default()
        },
    )
    .await
    .expect("d3");
    let cursor = DeltaCursor::after(&d3[0]);
    assert_eq!(
        cursor,
        DeltaCursor {
            as_of: night(2),
            abs_z: 2.5,
            capability: "extraction".to_owned(),
            difficulty_tier: 1,
            model_column_id: "col_a".to_owned(),
            dimension: "pass_rate".to_owned(),
        }
    );
    assert_eq!(
        deltas(
            &pool,
            DeltaPageQuery {
                cursor: Some(&cursor),
                ..DeltaPageQuery::default()
            }
        )
        .await,
        [D2, D5, D4, D6, D7]
    );
    pool.close().await;
    db.close().await;
}

#[tokio::test]
async fn delta_filters_each_narrow_the_list() {
    let Some(db) = maverick_testdb::database(&SCHEMA).await else {
        return;
    };
    let pool = db.pool().await;
    seed_two_nights(&pool).await;
    let base = DeltaPageQuery::default();
    let cases: [(&str, DeltaPageQuery<'_>, &[&str]); 12] = [
        (
            "since night 2",
            DeltaPageQuery {
                since: Some(night(2)),
                ..base
            },
            &[D1, D3, D2, D5, D4],
        ),
        (
            "since night 1",
            DeltaPageQuery {
                since: Some(night(1)),
                ..base
            },
            &[D1, D3, D2, D5, D4, D6, D7],
        ),
        (
            "since night 3",
            DeltaPageQuery {
                since: Some(night(3)),
                ..base
            },
            &[],
        ),
        (
            "night 1",
            DeltaPageQuery {
                night: Some(night(1)),
                ..base
            },
            &[D6, D7],
        ),
        (
            "capability",
            DeltaPageQuery {
                capability: "coding",
                ..base
            },
            &[D5, D4],
        ),
        (
            "tier",
            DeltaPageQuery {
                difficulty_tier: Some(1),
                ..base
            },
            &[D1, D3, D2, D6, D7],
        ),
        (
            "column",
            DeltaPageQuery {
                model_column_id: "col_b",
                ..base
            },
            &[D2, D6],
        ),
        (
            "dimension",
            DeltaPageQuery {
                dimension: "latency_p50_ms",
                ..base
            },
            &[D5, D4],
        ),
        (
            "direction",
            DeltaPageQuery {
                direction: "degraded",
                ..base
            },
            &[D1, D3, D4, D6],
        ),
        (
            "significant",
            DeltaPageQuery {
                significant: Some(true),
                ..base
            },
            &[D1, D3, D2, D6],
        ),
        (
            "not significant",
            DeltaPageQuery {
                significant: Some(false),
                ..base
            },
            &[D5, D4, D7],
        ),
        (
            "all at once",
            DeltaPageQuery {
                since: Some(night(1)),
                night: Some(night(2)),
                capability: "extraction",
                difficulty_tier: Some(1),
                model_column_id: "col_b",
                dimension: "quality",
                direction: "improved",
                significant: Some(true),
                ..base
            },
            &[D2],
        ),
    ];
    for (label, query, expected) in cases {
        assert_eq!(deltas(&pool, query).await, expected, "{label}");
    }
    pool.close().await;
    db.close().await;
}

#[tokio::test]
async fn rank_change_pages_and_filters() {
    let Some(db) = maverick_testdb::database(&SCHEMA).await else {
        return;
    };
    let pool = db.pool().await;
    seed_two_nights(&pool).await;
    let all = [R4, R1, R2, R3, R5];
    assert_eq!(
        rank_changes(&pool, RankChangePageQuery::default()).await,
        all
    );

    // Page size 1: a later capability (R4 to R1), a later kind (R1 to R2), a later column
    // (R2 to R3), and an earlier night (R3 to R5).
    for size in [1, 2, 5] {
        let mut seen = Vec::new();
        let mut cursor: Option<RankChangeCursor> = None;
        let mut pages = 0;
        loop {
            let mut rows = drift::list_rank_changes(
                &pool,
                &RankChangePageQuery {
                    cursor: cursor.as_ref(),
                    page_limit: size + 1,
                    ..RankChangePageQuery::default()
                },
            )
            .await
            .expect("page");
            pages += 1;
            assert!(pages <= all.len(), "size {size}: the pages do not end");
            let more = rows.len() > size as usize;
            rows.truncate(size as usize);
            seen.extend(rows.iter().map(rank_key));
            match rows.last() {
                Some(last) if more => cursor = Some(RankChangeCursor::after(last)),
                _ => break,
            }
        }
        assert_eq!(seen, all, "size {size}");
    }

    let base = RankChangePageQuery::default();
    let cases: [(&str, RankChangePageQuery<'_>, &[&str]); 6] = [
        (
            "since night 2",
            RankChangePageQuery {
                since: Some(night(2)),
                ..base
            },
            &[R4, R1, R2, R3],
        ),
        (
            "since night 3",
            RankChangePageQuery {
                since: Some(night(3)),
                ..base
            },
            &[],
        ),
        (
            "night 1",
            RankChangePageQuery {
                night: Some(night(1)),
                ..base
            },
            &[R5],
        ),
        (
            "capability",
            RankChangePageQuery {
                capability: "extraction",
                ..base
            },
            &[R1, R2, R3, R5],
        ),
        (
            "tier",
            RankChangePageQuery {
                difficulty_tier: Some(2),
                ..base
            },
            &[R4],
        ),
        (
            "all at once",
            RankChangePageQuery {
                since: Some(night(2)),
                night: Some(night(2)),
                capability: "extraction",
                difficulty_tier: Some(1),
                ..base
            },
            &[R1, R2, R3],
        ),
    ];
    for (label, query, expected) in cases {
        assert_eq!(rank_changes(&pool, query).await, expected, "{label}");
    }
    pool.close().await;
    db.close().await;
}

#[tokio::test]
async fn the_night_summary_counts_by_hand() {
    let Some(db) = maverick_testdb::database(&SCHEMA).await else {
        return;
    };
    let pool = db.pool().await;
    seed_two_nights(&pool).await;
    // Night 2: d2 is the one significant improvement (d5 improved but is not significant);
    // d1 and d3 are significant degradations (d4 degraded but is not significant); r1 and
    // r4 change leaders; r2 and r3 move.
    assert_eq!(
        drift::night_summary(&pool, night(2))
            .await
            .expect("night 2"),
        NightSummary {
            deltas: 5,
            significant_improved: 1,
            significant_degraded: 2,
            leader_changes: 2,
            rank_moves: 2,
        }
    );
    // Night 1: d6 degraded significantly, d7 improved without significance, r5 moved.
    assert_eq!(
        drift::night_summary(&pool, night(1))
            .await
            .expect("night 1"),
        NightSummary {
            deltas: 2,
            significant_improved: 0,
            significant_degraded: 1,
            leader_changes: 0,
            rank_moves: 1,
        }
    );
    assert_eq!(
        drift::night_summary(&pool, night(9))
            .await
            .expect("empty night"),
        NightSummary::default()
    );
    pool.close().await;
    db.close().await;
}

#[tokio::test]
async fn a_full_night_writes_in_one_statement_per_table() {
    let Some(db) = maverick_testdb::database(&SCHEMA).await else {
        return;
    };
    let pool = db.pool().await;
    seed_columns(&pool).await;
    // 3 columns x 4 capabilities x 3 tiers x 6 dimensions = 216 deltas.
    let dimensions = [
        "quality",
        "pass_rate",
        "ambiguity",
        "latency_p50_ms",
        "latency_p95_ms",
        "cost_per_run_usd",
    ];
    let mut rows = Vec::new();
    for column in ["col_a", "col_b", "col_c"] {
        for capability in ["coding", "extraction", "reasoning", "writing"] {
            for tier in 1..=3 {
                for dimension in dimensions {
                    rows.push(delta(
                        column, capability, tier, dimension, 0.0, "none", false,
                    ));
                }
            }
        }
    }
    let replaced = replace(&pool, 2, Some("bat_2"), &rows, &[])
        .await
        .expect("replace");
    assert_eq!(replaced.inserted_deltas, 216);
    assert_eq!(
        drift::night_summary(&pool, night(2))
            .await
            .expect("summary")
            .deltas,
        216
    );
    pool.close().await;
    db.close().await;
}

/// Bead y7zj.3.7: `batches.drift_night` keeps the first report's night, like the chain
/// stamp, and reads back only once `drift_reported_at` is stamped.
#[tokio::test]
async fn a_batch_keeps_its_first_drift_night_once_stamped() {
    let Some(db) = maverick_testdb::database(&SCHEMA).await else {
        return;
    };
    let pool = db.pool().await;
    sqlx::query(
        "insert into batches (id, kind, batch_window, status) values
             ('bat_w', 'weekly_sweep', '2026-W45', 'completed'),
             ('bat_n', 'nightly_smoke', '2026-11-07', 'completed')",
    )
    .execute(&pool)
    .await
    .expect("batch rows");
    let stamp = |id: &'static str| {
        let pool = pool.clone();
        async move {
            maverick_store::batches::stamp_chain(
                &pool,
                id,
                maverick_store::batches::ChainStage::DriftReport,
            )
            .await
            .expect("stamp")
        }
    };

    assert_eq!(
        drift::batch_night(&pool, "bat_w").await.expect("read"),
        None
    );
    assert!(
        drift::set_batch_night(&pool, "bat_w", night(8))
            .await
            .expect("set")
    );
    // Not stamped yet: the night stays hidden.
    assert_eq!(
        drift::batch_night(&pool, "bat_w").await.expect("read"),
        None
    );
    assert!(stamp("bat_w").await);
    assert_eq!(
        drift::batch_night(&pool, "bat_w").await.expect("read"),
        Some(night(8))
    );
    // A rerun keeps the first night.
    assert!(
        drift::set_batch_night(&pool, "bat_w", night(9))
            .await
            .expect("set")
    );
    assert_eq!(
        drift::batch_night(&pool, "bat_w").await.expect("read"),
        Some(night(8))
    );
    // A row stamped with no night (older than migration 0017) reads none.
    assert!(stamp("bat_n").await);
    assert_eq!(
        drift::batch_night(&pool, "bat_n").await.expect("read"),
        None
    );
    // A missing row.
    assert!(
        !drift::set_batch_night(&pool, "bat_missing", night(8))
            .await
            .expect("set")
    );
    assert_eq!(
        drift::batch_night(&pool, "bat_missing")
            .await
            .expect("read"),
        None
    );
    pool.close().await;
    db.close().await;
}
