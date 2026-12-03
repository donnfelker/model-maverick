# Nightly benchmark

Every night the engine benchmarks the models against the active corpus, scores the results, and refreshes the aggregates that the next day's recommendations are computed from. The whole chain runs as `graphile_worker` jobs (see [Jobs and scheduling](jobs-and-scheduling.md)) under a batch lease, so it survives a worker crash and resumes where it left off.

## The chain

```mermaid
flowchart TD
    lock["02:50 prediction_lock<br/>snapshot pass probabilities"] --> smoke
    smoke["03:00 nightly_smoke<br/>claim lease, spend guard, run, grade"] --> rebuild
    rebuild["aggregate_rebuild<br/>score, observe, fold EWMA/Welford"] --> scan["regression_scan"]
    rebuild --> cal["calibration_score"]
    rebuild --> drift["drift_report"]
    scan --> alerts["alerts"]
    cal --> calib[("calibration")]
    drift --> driftrows[("drift_deltas<br/>drift_rank_changes")]
    scan --> summary["nightly_summary<br/>after both stages"]
    drift --> summary
    rebuild --> agg[("aggregates")]
    agg -.->|"read on demand"| serve["recommend / policies"]
```

## The steps

1. **02:50, `prediction_lock`.** For each scheduled cell, the job snapshots the pass probability implied by its pass-rate EWMA into `predictions`. The first lock for the night wins. This is the "before" picture that `calibration_score` later checks.

2. **03:00, `nightly_smoke`.** The job claims the `batches` lease for the night's window, composes the task groups, and projects the run's cost. The **spend guard (G8)** runs first: over the cap, the batch refuses, writes a `skipped` status, and raises a critical `spend_refusal` alert; at eighty percent or more of the cap it raises a `spend_warning` and runs. The batch then drives the groups through the runner under a deterministic batch id, with resume and heartbeats, and grades the new runs into `scores` through the domain grader registry. The `judge_rubric` grader calls the judge pool. While the judge pool does not resolve against the catalog, those gradings fail. The engine retries the resolution in the background every 30 s and swaps the grader in without a restart (D41). In one transaction with the lease completion (D11) it records the run totals on the batch's ledger row, writes any failure-tail alerts, and enqueues `aggregate_rebuild`.

3. **`aggregate_rebuild`.** This is the choke point. It reads the batch's runs and scores, scores each run (the variance and ambiguity penalties, autofail), observes each cell (quality, ambiguity, pass rate, availability, latency p50 and p95, cost), and folds the observations into the append-only `aggregates` with an EWMA and Welford variance update. In one transaction it folds every cell, completes the lease, stamps the batch's `rebuilt_at`, and chains `regression_scan`, `calibration_score`, and `drift_report`. A retry redoes the whole night.

4. **`regression_scan`.** It detects per-cell quality regressions, with dedup and a severity set by each tenant's quality bar, and runs the parse-failure watch. The alerts commit with the lease completion and the batch's `regression_scanned_at` stamp, and notify after the commit.

5. **`calibration_score`.** It compares the night's locked predictions with the observed outcomes per capability and writes the Brier score and overconfidence to `calibration`. It stamps the batch's `calibrated_at`.

6. **`drift_report`.** It computes the night's drift results from the stored aggregates (gap plan §3.2). For every cell dimension folded on the night, it compares the night's EWMA with the previous night and with the trailing 7 and 30 night means, and marks a significant change by a z score and a floor. For every capability and tier folded on the night, it ranks the measured, runnable columns in quality mode as of the night before and as of the night, and records a leader change and the columns that enter or leave the top k. It replaces the night's rows in `drift_deltas` and `drift_rank_changes`, completes its lease, and stamps the batch's `drift_reported_at` and `drift_night` in one transaction. The job is keyed by the batch, like the other follow-ups. On Sundays the nightly and the weekly batch both rebuild the same night, so each runs a report; a per-night lock serializes them, and the last one reads both rebuilds. On a replica, a matrix import enqueues the job for the active bundle's night instead, with no batch.

7. **The summary.** `regression_scan` and `drift_report` run in parallel, so each checks the ledger after its own commit. The one that finishes second finds both stamps and writes the batch's one info `nightly_summary` alert: the runs, the spend, the regressions, and the drift. A skipped batch, and a batch with nothing to run, chain nothing, so the batch job writes theirs at once. See "Nightly summary" in `docs/operations.md`.

## The ledger

Each batch has one row in `batches` for its kind and window (D10). The batch job and each follow-up write to it in the transaction that completes their own work, so the row always agrees with what committed:

- the status (`running`, `completed`, or `skipped`), the attempt, and the refusal reason of a skipped batch;
- the cells planned and skipped, and the runs by result (`ok`, `provider_error`, `timeout`, `parse_failure`);
- the projected, actual, and judge spend;
- one stamp per follow-up stage: `rebuilt_at`, `regression_scanned_at`, `calibrated_at`, `drift_reported_at`, and `exported_at` on an origin that exports.

The operator reads the ledger with `maverick batch status` and `GET /internal/v1/batches`. The hourly `batch_watchdog` reads it too. It raises `nightly_missed` when a due window has no `completed` or `skipped` batch, and `chain_incomplete` when a completed batch is missing a chain stamp (rebuild, regression scan, calibration, drift report, and the export when the origin exports). The `maverick.batch.*` OTel metrics come from the row when the batch finishes, and the chain lag when `drift_report` stamps it. See "Nightly runs" in `docs/operations.md` for the routine.

## The runner

The runner (`maverick-runner`) drives a batch of task by column by repeat. Providers run concurrently, but each provider has a bounded worker pool with a rate-limit pacer, and all repeats of one pair run in order on one worker, because the repeats measure variance and not throughput. The default is three repeats, each wrapped in a per-run timeout (120 s by default). Each call produces one `runs` row with the output, tokens, latency, cost, and a status of `ok`, `provider_error`, or `timeout`. The runner never writes `parse_failure`; grading is a separate step in the batch job. Only runnable columns (cold start, active, deprecated) run, and a resumed batch skips runs already done.

## Rankings are not stored

The rankings and the banded policy table are not stored. They are recomputed on demand from the latest `aggregates` when `GET /v1/policies` or `POST /v1/recommend` is served (see [Request path](request-path.md)). The nightly chain's job is to keep those aggregates fresh and correct. This is why an `aggregate_rebuild` is the pivot of the night: once the cells are folded, the next day's recommendations already reflect them.

## Determinism and cost control

The benchmark uses operator keys, never MM-owned keys for customer traffic, and it never runs a real provider in CI (the tests use the deterministic fake provider). Live spend is bounded by the nightly and weekly caps (`MAVERICK_SPEND_NIGHTLY_CAP_USD`, `MAVERICK_SPEND_WEEKLY_CAP_USD`), enforced by the spend guard before any provider call.
