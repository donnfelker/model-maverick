//! Rank-change goldens use hand-ordered snapshots. Quality is raw EWMA, before x100.

use maverick_domain::drift::{DriftConfig, RankChange, RankColumn, rank_changes};

fn column(id: &str, quality: f64) -> RankColumn {
    RankColumn {
        column_id: id.into(),
        family: "openai".into(),
        status: "active".into(),
        measured: true,
        quality,
        cost_per_run_usd: Some(1.0),
        latency_p95_ms: Some(100.0),
        availability: None,
    }
}

fn leader(from: Option<&str>, to: Option<&str>) -> RankChange {
    RankChange::LeaderChanged {
        from: from.map(str::to_owned),
        to: to.map(str::to_owned),
    }
}

fn moved(id: &str, from_rank: Option<usize>, to_rank: Option<usize>) -> RankChange {
    RankChange::RankMoved {
        column_id: id.into(),
        from_rank,
        to_rank,
    }
}

fn changes(previous: &[RankColumn], current: &[RankColumn], top_k: usize) -> Vec<RankChange> {
    rank_changes(
        previous,
        current,
        &DriftConfig {
            top_k,
            ..DriftConfig::default()
        },
    )
}

#[test]
fn leader_swaps_do_not_report_moves_within_the_top_three() {
    let before = [column("a", 0.95), column("b", 0.90), column("c", 0.80)];
    let after = [column("a", 0.85), column("b", 0.90), column("c", 0.80)];
    assert_eq!(
        rank_changes(&before, &after, &DriftConfig::default()),
        [leader(Some("a"), Some("b"))]
    );
    assert!(changes(&before, &before, 3).is_empty());
}

#[test]
fn entering_and_leaving_top_three_keep_the_full_ranks() {
    let before = [
        column("a", 0.95),
        column("b", 0.90),
        column("c", 0.80),
        column("d", 0.70),
    ];
    let after = [
        column("a", 0.95),
        column("b", 0.90),
        column("c", 0.80),
        column("d", 0.85),
    ];
    assert_eq!(
        changes(&before, &after, 3),
        [moved("c", Some(2), Some(3)), moved("d", Some(3), Some(2))]
    );
    let new_column = [
        column("a", 0.95),
        column("b", 0.90),
        column("c", 0.80),
        column("e", 0.85),
    ];
    assert_eq!(
        changes(&before, &new_column, 3),
        [moved("c", Some(2), Some(3)), moved("e", None, Some(2))]
    );
}

#[test]
fn losing_measured_or_runnable_status_is_a_disappearance() {
    let before = [
        column("a", 0.95),
        column("b", 0.90),
        column("c", 0.80),
        column("d", 0.70),
    ];
    for (status, measured) in [("retired", true), ("unknown", true), ("active", false)] {
        let mut after = before.clone();
        after[2].status = status.into();
        after[2].measured = measured;
        assert_eq!(
            changes(&before, &after, 3),
            [moved("c", Some(2), None), moved("d", Some(3), Some(2))]
        );
    }
    assert_eq!(
        changes(&before, &before[..2], 3),
        [moved("c", Some(2), None)]
    );
}

#[test]
fn a_newly_measured_column_can_enter_without_a_previous_rank() {
    let mut before = [
        column("a", 0.95),
        column("b", 0.90),
        column("c", 0.80),
        column("new", 0.85),
    ];
    before[3].measured = false;
    let mut after = before.clone();
    after[3].measured = true;
    assert_eq!(
        changes(&before, &after, 3),
        [moved("c", Some(2), Some(3)), moved("new", None, Some(2))]
    );
}

#[test]
fn every_runnable_status_is_eligible_and_bad_columns_never_lead() {
    for status in ["cold_start", "active", "deprecated"] {
        let mut eligible = column("a", 0.95);
        eligible.status = status.into();
        let mut retired = column("retired", 1.0);
        retired.status = "retired".into();
        let mut predicted = column("predicted", 1.0);
        predicted.measured = false;
        let current = [eligible, retired, predicted];
        assert_eq!(
            changes(&[], &current, 3),
            [leader(None, Some("a")), moved("a", None, Some(0))]
        );
    }
}

#[test]
fn empty_nights_report_creation_and_loss_without_inventing_a_leader() {
    assert!(changes(&[], &[], 3).is_empty());
    let one = [column("a", 0.90)];
    assert_eq!(
        changes(&one, &[], 3),
        [leader(Some("a"), None), moved("a", Some(0), None)]
    );
    let mut unmeasured = one.clone();
    unmeasured[0].measured = false;
    assert_eq!(changes(&one, &unmeasured, 3), changes(&one, &[], 3));
}

#[test]
fn zero_one_and_large_top_k_have_distinct_membership_boundaries() {
    let before = [column("a", 0.95), column("b", 0.90)];
    let after = [column("a", 0.85), column("b", 0.90)];
    assert_eq!(changes(&before, &after, 0), [leader(Some("a"), Some("b"))]);
    assert_eq!(
        changes(&before, &after, 1),
        [
            leader(Some("a"), Some("b")),
            moved("a", Some(0), Some(1)),
            moved("b", Some(1), Some(0))
        ]
    );
    assert_eq!(
        changes(&before, &after, usize::MAX),
        [leader(Some("a"), Some("b"))]
    );
    let extra = [column("a", 0.95), column("b", 0.90), column("c", 0.70)];
    assert!(changes(&before, &extra, 0).is_empty());
    assert_eq!(
        changes(&before, &extra, usize::MAX),
        [moved("c", None, Some(2))]
    );
}

#[test]
fn exact_ties_keep_catalog_id_order_regardless_of_input_order() {
    let before = [column("b", 0.95), column("a", 0.90)];
    let after = [column("b", 0.90), column("a", 0.90)];
    assert_eq!(changes(&before, &after, 3), [leader(Some("b"), Some("a"))]);
    let reversed = [after[1].clone(), after[0].clone()];
    assert!(changes(&after, &reversed, 3).is_empty());
}

#[test]
fn the_noise_tie_pass_keeps_the_engine_family_and_price_rules() {
    // Quality display: a=90, b=89.5, c=89.4, d=50. b is cheapest, but c is
    // a cheaper same-family sibling of a, so the existing tie pass puts c first.
    let mut before = [
        column("a", 0.90),
        column("b", 0.895),
        column("c", 0.894),
        column("d", 0.50),
    ];
    before[0].cost_per_run_usd = Some(4.0);
    before[1].family = "anthropic".into();
    before[1].cost_per_run_usd = Some(1.0);
    before[2].cost_per_run_usd = Some(2.0);
    before[3].family = "google".into();
    before[3].cost_per_run_usd = Some(0.1);
    let mut after = before.clone();
    after[2].cost_per_run_usd = Some(5.0);
    assert_eq!(changes(&before, &after, 3), [leader(Some("c"), Some("b"))]);
}

#[test]
fn equal_quality_uses_latency_and_quality_mode_keeps_its_default_band() {
    let mut before = [column("a", 0.90), column("b", 0.90)];
    before[1].latency_p95_ms = Some(10.0);
    let mut after = before.clone();
    after[1].latency_p95_ms = Some(1000.0);
    assert_eq!(changes(&before, &after, 3), [leader(Some("b"), Some("a"))]);

    // A one-point quality lead is outside the 0.75-point noise band. Cost and
    // latency cannot turn b into a quality-mode leader; balanced mode would.
    let mut before = [column("a", 0.90), column("b", 0.89), column("d", 0.50)];
    before[0].cost_per_run_usd = Some(10.0);
    before[0].latency_p95_ms = Some(1000.0);
    before[1].latency_p95_ms = Some(10.0);
    before[2].cost_per_run_usd = Some(5.0);
    before[2].latency_p95_ms = Some(500.0);
    let mut after = before.clone();
    after[0].cost_per_run_usd = Some(1.0);
    after[0].latency_p95_ms = Some(10.0);
    after[1].cost_per_run_usd = Some(10.0);
    after[1].latency_p95_ms = Some(1000.0);
    assert!(changes(&before, &after, 3).is_empty());
}

#[test]
fn availability_uses_the_engine_floor_without_tenant_policy() {
    let before = [column("a", 0.95), column("b", 0.80)];
    let mut after = before.clone();
    after[0].availability = Some(0.8);
    after[1].availability = Some(0.99);
    assert_eq!(
        changes(&before, &after, 1),
        [
            leader(Some("a"), Some("b")),
            moved("a", Some(0), Some(1)),
            moved("b", Some(1), Some(0))
        ]
    );
}
