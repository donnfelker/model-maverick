//! Job metrics (spec §14.3). They go through the global meter provider, which
//! `maverick serve` installs when OTel export is on; without one they are no-ops. Each
//! label is a fixed, low-cardinality value (D19): a job kind or an outcome name.

use std::time::Duration;

use opentelemetry::{KeyValue, global};

use crate::JobKind;

const METER: &str = "maverick";

/// A handler's wall-clock duration by kind and outcome (`ok`, `error`, `timeout`), and a
/// failure count for the other two.
pub(crate) fn job_finished(kind: JobKind, outcome: &'static str, elapsed: Duration) {
    let meter = global::meter(METER);
    let labels = [
        KeyValue::new("kind", kind.as_str()),
        KeyValue::new("outcome", outcome),
    ];
    meter
        .f64_histogram("maverick_job_duration_ms")
        .with_unit("ms")
        .with_description("Job handler duration by kind and outcome")
        .build()
        .record(elapsed.as_secs_f64() * 1000.0, &labels);
    if outcome != "ok" {
        meter
            .u64_counter("maverick_job_failures_total")
            .with_description("Failed job deliveries by kind and outcome")
            .build()
            .add(1, &labels);
    }
}

/// A delivery that took a lease over from an earlier delivery (a crash, a timeout, or a
/// graceful stop) and resumes its window.
pub(crate) fn lease_recovered(kind: JobKind) {
    global::meter(METER)
        .u64_counter("maverick_job_recoveries_total")
        .with_description("Batch leases taken over to resume a window, by kind")
        .build()
        .add(1, &[KeyValue::new("kind", kind.as_str())]);
}

/// The actual provider spend of a completed batch.
pub(crate) fn batch_spend(kind: JobKind, actual_usd: f64) {
    global::meter(METER)
        .f64_histogram("maverick_batch_spend_usd")
        .with_unit("USD")
        .with_description("Actual provider spend per completed batch, by kind")
        .build()
        .record(actual_usd, &[KeyValue::new("kind", kind.as_str())]);
}

// ---- The batch metrics (bead y7zj.2.6) ----
//
// Dotted OTel names. A Prometheus pipeline shows them with underscores, counters with
// `_total` (`maverick_batch_runs_total`). The attributes are `kind`, `status`, and
// `component`, each from a fixed set (D19): never a column, a tenant, or a prompt.

/// The `status` of each `maverick.batch.runs` point, with the ledger column it counts.
const RUN_STATUSES: [&str; 4] = ["ok", "provider_error", "timeout", "parse_failure"];

/// Bucket bounds in seconds for the batch duration and the chain lag: a second to 16
/// hours. The SDK default stops at 10,000 (under 3 hours), short of a weekly sweep.
const SECONDS_BUCKETS: [f64; 15] = [
    1.0, 5.0, 15.0, 30.0, 60.0, 120.0, 300.0, 600.0, 1200.0, 1800.0, 3600.0, 7200.0, 14400.0,
    28800.0, 57600.0,
];

/// A benchmark batch that finished, from its ledger row: `status` is `completed` or
/// `skipped`, and `elapsed` is this delivery's wall-clock time.
pub(crate) fn batch_finished(
    kind: JobKind,
    status: &'static str,
    elapsed: Duration,
    ledger: &maverick_store::batches::Batch,
) {
    let meter = global::meter(METER);
    let kind_label = KeyValue::new("kind", kind.as_str());
    meter
        .f64_histogram("maverick.batch.duration_seconds")
        .with_unit("s")
        .with_boundaries(SECONDS_BUCKETS.to_vec())
        .with_description("Benchmark batch duration by kind and batch status")
        .build()
        .record(
            elapsed.as_secs_f64(),
            &[kind_label.clone(), KeyValue::new("status", status)],
        );
    let runs = meter
        .u64_counter("maverick.batch.runs")
        .with_description("Benchmark runs by kind and run status")
        .build();
    let counts = [
        ledger.runs_ok,
        ledger.runs_failed,
        ledger.runs_timeout,
        ledger.runs_parse_failure,
    ];
    for (run_status, count) in RUN_STATUSES.into_iter().zip(counts) {
        runs.add(
            u64::try_from(count).unwrap_or(0),
            &[kind_label.clone(), KeyValue::new("status", run_status)],
        );
    }
    meter
        .u64_counter("maverick.batch.cells_skipped")
        .with_description("Planned benchmark cells with no run, by kind")
        .build()
        .add(
            u64::try_from(ledger.cells_skipped).unwrap_or(0),
            std::slice::from_ref(&kind_label),
        );
    let spend = meter
        .f64_counter("maverick.batch.spend_usd")
        .with_description("Benchmark spend in USD by kind and component (runs or judge)")
        .build();
    for (component, usd) in [("runs", ledger.actual_usd), ("judge", ledger.judge_usd)] {
        spend.add(
            maverick_store::numeric_to_f64(usd),
            &[kind_label.clone(), KeyValue::new("component", component)],
        );
    }
}

/// The time from a benchmark batch's completion to its `drift_report` stamp, the end of
/// its chain.
pub(crate) fn chain_lag(kind: &str, lag: Duration) {
    let Some(kind) = JobKind::ALL
        .into_iter()
        .find(|known| known.as_str() == kind && known.is_batch())
    else {
        return;
    };
    global::meter(METER)
        .f64_histogram("maverick.batch.chain_lag_seconds")
        .with_unit("s")
        .with_boundaries(SECONDS_BUCKETS.to_vec())
        .with_description("Benchmark batch completion to drift_report, by kind")
        .build()
        .record(lag.as_secs_f64(), &[KeyValue::new("kind", kind.as_str())]);
}
