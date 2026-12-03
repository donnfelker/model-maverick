//! The batch ledger is a durable summary of persisted runs, including resumed nights.

use std::sync::LazyLock;

use chrono::{TimeZone, Utc};
use maverick_store::batches::{
    self, BatchClaim, BatchCursor, BatchEnd, BatchPageQuery, ChainStage,
};
use maverick_store::{Decimal, MIGRATOR};
use maverick_testdb::Schema;
use sqlx::PgPool;

static SCHEMA: LazyLock<Schema> = LazyLock::new(|| Schema::sqlx(&MIGRATOR));

static BEFORE_LEDGER: LazyLock<Schema> = LazyLock::new(|| {
    Schema::custom("batch ledger upgrade from schema 12", |url| async move {
        let pool = PgPool::connect(&url).await?;
        MIGRATOR.run_to(12, &pool).await?;
        pool.close().await;
        Ok(())
    })
});

#[tokio::test]
async fn migration_preserves_existing_lease_rows() {
    let Some(db) = maverick_testdb::database(&BEFORE_LEDGER).await else {
        return;
    };
    let pool = db.pool().await;
    sqlx::raw_sql(
        "insert into batches (id,kind,batch_window,status,attempt)
        values ('bat_old','nightly_smoke','2026-11-01','completed',2);",
    )
    .execute(&pool)
    .await
    .unwrap();
    MIGRATOR.run(&pool).await.unwrap();
    let old = batches::get_batch_by_id(&pool, "bat_old").await.unwrap();
    assert_eq!((old.status.as_str(), old.attempt), ("completed", 2));
    assert_eq!(
        (
            old.cells_planned,
            old.cells_skipped,
            old.runs_ok,
            old.runs_failed,
            old.runs_timeout,
            old.runs_parse_failure
        ),
        (0, 0, 0, 0, 0, 0)
    );
    assert!(old.started_at.is_none() && old.projected_usd.is_none() && old.rebuilt_at.is_none());
    assert_eq!(
        (old.actual_usd, old.judge_usd),
        (Decimal::ZERO, Decimal::ZERO)
    );
    pool.close().await;
    db.close().await;
}

async fn claim(pool: &PgPool, id: &str, window: &str) {
    let mut conn = pool.acquire().await.unwrap();
    batches::claim_batch(
        &mut conn,
        &BatchClaim {
            id,
            kind: "nightly_smoke",
            batch_window: window,
            worker_id: "worker",
            lease_ttl_secs: 600.0,
        },
        |_| false,
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn start_and_totals_are_owned_and_recomputed_on_resume() {
    let Some(db) = maverick_testdb::database(&SCHEMA).await else {
        return;
    };
    let pool = db.pool().await;
    claim(&pool, "bat_ledger", "2026-12-01").await;
    assert!(
        batches::record_batch_start(&pool, "bat_ledger", "other", 3, Decimal::ONE)
            .await
            .unwrap()
            .is_none()
    );
    let first = batches::record_batch_start(&pool, "bat_ledger", "worker", 3, Decimal::ONE)
        .await
        .unwrap()
        .unwrap();
    assert!(first.started_at.is_some());
    assert_eq!(first.cells_planned, 3);
    assert_eq!(first.projected_usd, Some(Decimal::ONE));

    // Minimal public fixtures. A unique run triple is counted once regardless of retries.
    sqlx::raw_sql(
        "insert into model_columns (id,provider,model_id,endpoint,settings,pricing)
         values ('col_ledger','openai','public-ledger','direct','{}','{}');
         insert into corpus_versions (version) values ('public');
         insert into tasks (id,capability,difficulty_tier,difficulty_knobs,prompt,max_tokens,
                            grader_specs,dimension_weights,pass_threshold,corpus_version)
         values ('task_ledger','factual_qa',1,'{}','public fixture',100,'[]','{}',0.8,'public');
         insert into runs (id,batch_id,task_id,model_column_id,repeat_index,status,cost,matrix_version,temperature)
         values ('run_0','bat_ledger','task_ledger','col_ledger',0,'ok',0.125,'public',0),
                ('run_1','bat_ledger','task_ledger','col_ledger',1,'timeout',null,'public',0);"
    ).execute(&pool).await.unwrap();
    let totals = batches::record_batch_totals(&pool, "bat_ledger", "worker", None)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        (
            totals.runs_ok,
            totals.runs_failed,
            totals.runs_timeout,
            totals.runs_parse_failure
        ),
        (1, 0, 1, 0)
    );
    assert_eq!(totals.actual_usd, Decimal::new(125, 3));
    assert_eq!(totals.cells_skipped, 2);
    let (a, b) = tokio::join!(
        batches::add_batch_judge_spend(&pool, "bat_ledger", Decimal::new(10, 3)),
        batches::add_batch_judge_spend(&pool, "bat_ledger", Decimal::new(5, 3)),
    );
    a.unwrap();
    b.unwrap();
    assert!(
        batches::add_batch_judge_spend(&pool, "bat_ledger", -Decimal::ONE)
            .await
            .is_err()
    );
    assert!(
        batches::add_batch_judge_spend(&pool, "unknown", Decimal::ONE)
            .await
            .is_err()
    );

    // Resume, then tally the whole batch again. Old runs and judge spend are retained.
    claim(&pool, "bat_ledger", "2026-12-01").await;
    batches::record_batch_start(&pool, "bat_ledger", "worker", 9, Decimal::new(2, 0))
        .await
        .unwrap();
    sqlx::raw_sql(
        "insert into runs (id,batch_id,task_id,model_column_id,repeat_index,status,cost,matrix_version,temperature)
         values ('run_2','bat_ledger','task_ledger','col_ledger',2,'provider_error',null,'public',0),
                ('run_3','bat_ledger','task_ledger','col_ledger',3,'parse_failure',0.25,'public',0);"
    ).execute(&pool).await.unwrap();
    let totals = batches::record_batch_totals(&pool, "bat_ledger", "worker", None)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        (
            totals.runs_ok,
            totals.runs_failed,
            totals.runs_timeout,
            totals.runs_parse_failure
        ),
        (1, 1, 1, 1)
    );
    assert_eq!(totals.actual_usd, Decimal::new(375, 3));
    assert_eq!(totals.judge_usd, Decimal::new(15, 3));
    assert_eq!(totals.projected_usd, Some(Decimal::ONE));
    assert_eq!(totals.cells_planned, 3);
    assert_eq!(totals.started_at, first.started_at);
    assert_eq!(totals.attempt, 2);
    assert!(
        batches::record_batch_totals(&pool, "bat_ledger", "other", None)
            .await
            .unwrap()
            .is_none()
    );
    batches::finish_batch(&pool, "bat_ledger", "worker", BatchEnd::Completed)
        .await
        .unwrap();
    assert!(
        batches::record_batch_start(&pool, "bat_ledger", "worker", 9, Decimal::ONE)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        batches::record_batch_totals(&pool, "bat_ledger", "worker", None)
            .await
            .unwrap()
            .is_none()
    );
    pool.close().await;
    db.close().await;
}

#[tokio::test]
async fn refusals_and_chain_stamps_commit_or_roll_back_with_the_job() {
    let Some(db) = maverick_testdb::database(&SCHEMA).await else {
        return;
    };
    let pool = db.pool().await;
    claim(&pool, "bat_refusal", "2026-12-02").await;
    batches::record_batch_start(&pool, "bat_refusal", "worker", 4, Decimal::ONE)
        .await
        .unwrap();
    let mut tx = pool.begin().await.unwrap();
    batches::record_batch_totals(&mut *tx, "bat_refusal", "worker", Some("spend_refusal"))
        .await
        .unwrap();
    batches::finish_batch(&mut *tx, "bat_refusal", "worker", BatchEnd::Skipped)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let refused = batches::get_batch_by_id(&pool, "bat_refusal")
        .await
        .unwrap();
    assert_eq!(refused.refusal_reason.as_deref(), Some("spend_refusal"));
    assert_eq!(refused.cells_skipped, 4);
    assert_eq!(refused.actual_usd, Decimal::ZERO);
    assert_eq!(refused.status, "skipped");

    for stage in [
        ChainStage::Rebuild,
        ChainStage::RegressionScan,
        ChainStage::Calibration,
        ChainStage::DriftReport,
        ChainStage::Export,
    ] {
        let mut tx = pool.begin().await.unwrap();
        assert!(
            batches::stamp_chain(&mut *tx, "bat_refusal", stage)
                .await
                .unwrap()
        );
        let pending = batches::get_batch_by_id(&mut *tx, "bat_refusal")
            .await
            .unwrap();
        let stamps = [
            pending.rebuilt_at,
            pending.regression_scanned_at,
            pending.calibrated_at,
            pending.drift_reported_at,
            pending.exported_at,
        ];
        assert_eq!(stamps.iter().filter(|s| s.is_some()).count(), 1);
        assert!(
            match stage {
                ChainStage::Rebuild => pending.rebuilt_at,
                ChainStage::RegressionScan => pending.regression_scanned_at,
                ChainStage::Calibration => pending.calibrated_at,
                ChainStage::DriftReport => pending.drift_reported_at,
                ChainStage::Export => pending.exported_at,
            }
            .is_some()
        );
        tx.rollback().await.unwrap();
    }
    assert_eq!(
        batches::get_batch_by_id(&pool, "bat_refusal")
            .await
            .unwrap(),
        refused
    );
    for stage in [
        ChainStage::Rebuild,
        ChainStage::RegressionScan,
        ChainStage::Calibration,
        ChainStage::DriftReport,
        ChainStage::Export,
    ] {
        assert!(
            batches::stamp_chain(&pool, "bat_refusal", stage)
                .await
                .unwrap()
        );
    }
    let stamped = batches::get_batch_by_id(&pool, "bat_refusal")
        .await
        .unwrap();
    assert!(
        stamped.rebuilt_at.is_some()
            && stamped.regression_scanned_at.is_some()
            && stamped.calibrated_at.is_some()
            && stamped.drift_reported_at.is_some()
            && stamped.exported_at.is_some()
    );
    batches::stamp_chain(&pool, "bat_refusal", ChainStage::Rebuild)
        .await
        .unwrap();
    assert_eq!(
        batches::get_batch_by_id(&pool, "bat_refusal")
            .await
            .unwrap()
            .rebuilt_at,
        stamped.rebuilt_at
    );
    assert!(
        !batches::stamp_chain(&pool, "unknown", ChainStage::Export)
            .await
            .unwrap()
    );
    pool.close().await;
    db.close().await;
}

#[tokio::test]
async fn pages_use_a_stable_time_and_id_keyset_with_all_filters() {
    let Some(db) = maverick_testdb::database(&SCHEMA).await else {
        return;
    };
    let pool = db.pool().await;
    for (id, window) in [
        ("bat_z", "2026-11-28"),
        ("bat_a", "2026-11-29"),
        ("bat_b", "2026-11-30"),
        ("bat_c", "2026-12-01"),
    ] {
        claim(&pool, id, window).await;
    }
    sqlx::query("update batches set created_at = '2026-12-01T00:00:00Z'")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("update batches set created_at = '2026-11-30T00:00:00Z' where id = 'bat_z'")
        .execute(&pool)
        .await
        .unwrap();
    batches::finish_batch(&pool, "bat_b", "worker", BatchEnd::Skipped)
        .await
        .unwrap();
    // Every job kind leases a row here. The newest row is not a batch kind, so a list of
    // the batch kinds never shows it.
    let mut conn = pool.acquire().await.unwrap();
    batches::claim_batch(
        &mut conn,
        &BatchClaim {
            id: "job_rebuild",
            kind: "aggregate_rebuild",
            batch_window: "2026-12-01",
            worker_id: "worker",
            lease_ttl_secs: 600.0,
        },
        |_| false,
    )
    .await
    .unwrap();
    drop(conn);
    let query = BatchPageQuery {
        kinds: &["nightly_smoke", "weekly_sweep"],
        status: "",
        since: None,
        cursor: None,
        page_limit: 2,
    };
    let first = batches::list_batches(&pool, &query).await.unwrap();
    assert_eq!(
        first.iter().map(|b| b.id.as_str()).collect::<Vec<_>>(),
        ["bat_c", "bat_b"]
    );
    let cursor = BatchCursor {
        created_at: first[1].created_at,
        id: first[1].id.clone(),
    };
    let next = batches::list_batches(
        &pool,
        &BatchPageQuery {
            cursor: Some(&cursor),
            ..query
        },
    )
    .await
    .unwrap();
    assert_eq!(
        next.iter().map(|b| b.id.as_str()).collect::<Vec<_>>(),
        ["bat_a", "bat_z"]
    );
    let filtered = batches::list_batches(
        &pool,
        &BatchPageQuery {
            kinds: &["nightly_smoke"],
            status: "skipped",
            ..query
        },
    )
    .await
    .unwrap();
    assert_eq!(filtered.len(), 1);
    assert_eq!(filtered[0].id, "bat_b");
    assert!(
        batches::list_batches(
            &pool,
            &BatchPageQuery {
                kinds: &["weekly_sweep"],
                ..query
            }
        )
        .await
        .unwrap()
        .is_empty()
    );
    assert!(
        batches::list_batches(
            &pool,
            &BatchPageQuery {
                since: Some(Utc.with_ymd_and_hms(2026, 12, 2, 0, 0, 0).unwrap()),
                ..query
            }
        )
        .await
        .unwrap()
        .is_empty()
    );
    let rebuild = batches::list_batches(
        &pool,
        &BatchPageQuery {
            kinds: &["aggregate_rebuild"],
            ..query
        },
    )
    .await
    .unwrap();
    assert_eq!(
        rebuild.iter().map(|b| b.id.as_str()).collect::<Vec<_>>(),
        ["job_rebuild"]
    );
    assert!(
        batches::list_batches(
            &pool,
            &BatchPageQuery {
                kinds: &[],
                ..query
            }
        )
        .await
        .unwrap()
        .is_empty()
    );
    pool.close().await;
    db.close().await;
}
