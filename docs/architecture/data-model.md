# Data model and store

`maverick-store` is the only crate with SQL. It holds the sqlx pool, the migrations, the compile-time checked queries, and the transactions. Postgres holds all state, including the job queue. There is no Redis.

## Migrations

Migrations live in `crates/maverick-store/migrations/` and run in order through the sqlx `Migrator`.

| Migration | Purpose |
|---|---|
| `0001_baseline.sql` | The frozen Go schema head (the goose migrations concatenated). sqlx checksums it, so it is never edited. |
| `0002_batches.sql` | The `batches` lease table and `model_columns.execution_aliases`. |
| `0003_model_columns_retention.sql` | Retention columns on `model_columns` and `endpoint_used` on outcomes. |
| `0004_model_columns_param_constraints.sql` | Parameter constraints on `model_columns` (D29). |
| `0005_debug_captures_capture_key_version.sql` | The capture key version, for key rotation. |
| `0006_outcomes_completed_unchecked.sql` | The `completed_unchecked` outcome value (D16). |
| `0007_tenants_classification_quota_override.sql` | A per-tenant classifier quota override. |
| `0008_classifier_usage.sql` | Daily per-tenant classifier quota and spend counters. |
| `0009_tenant_constraints_telemetry_opt_out.sql` | The telemetry opt-out flag (D39). |
| `0010_conversation_affinity.sql` | The `conversation_affinity` table, `tenant_constraints.affinity_cost_aware`, and the `recommendations.affinity` trace block (D44). |
| `0011_matrix_imports.sql` | The `matrix_imports` table: imported bundle metadata, with at most one active bundle (D49). |
| `0012_upgrades.sql` | The `upgrades` history that `maverick upgrade` records and one `serve_heartbeats` row per running `serve` (D50). |
| `0013_batch_ledger.sql` | Batch run counts, spend, refusals, and chain timestamps. |
| `0014_api_key_scope.sql` | API key scopes: `api_keys.scope` is `full` (default) or `read` (D53). |
| `0016_drift.sql` | The nightly drift results: `drift_deltas` and `drift_rank_changes`. |
| `0017_batch_drift_night.sql` | `batches.drift_night`: the night each batch's drift report covered. |
| `0018_tenant_limits.sql` | Per-tenant rate limit and history retention overrides: `tenants.rpm_override` and `tenants.retention_days_override` (D57). |

`maverick migrate` runs these, then runs `graphile_worker`'s own migrations on the same database.

## The main tables

**Tenants and access**

- `tenants`: the tenant record (status, the prompt HMAC key, and the rate limit, history retention, and classifier quota overrides).
- `api_keys`: public API keys (a sha256 hash, the last four characters, a status, and a scope (`full` or `read`)).
- `pools`, `tenant_weights`, `tenant_constraints`: the tenant's model pools, per-capability value weights and quality bar, and the max cost, max latency, zero-retention flag, telemetry opt-out, and cost-aware affinity setting.

**The catalog and the corpus**

- `model_columns`: the model catalog. Each column is a provider, model, and endpoint with its settings, status lifecycle, pricing snapshot, retention mode, parameter constraints, and execution aliases.
- `corpus_versions`: the corpus snapshots, with exactly one active.
- `tasks`: the authored benchmark tasks (the prompt, the grader specs, the dimension weights, the pass threshold, the tier).

**The benchmark results**

- `runs`: one row per (batch, task, column, repeat) with the raw output, tokens, latency, cost, and status.
- `scores`: the per-run, per-grader, per-dimension grade values (0 to 1) with detail.
- `aggregates`: the append-only folded cells (the EWMA, the Welford variance, the count, the measured flag) keyed by (column, capability, tier, dimension, as-of). The current value is the row with the greatest as-of.
- `predictions` and `calibration`: the pre-batch locked pass probabilities per cell, and the Brier score and overconfidence per (batch, capability).
- `drift_deltas`: one row per measured cell and dimension per night, keyed by (column, capability, tier, dimension, as-of). It has the previous and current EWMA, the change from the previous night (`delta_prev`) and from the 7 and 30 night means (`delta_7d`, `delta_30d`, null with no measured night in the window), the z score, the direction (`improved`, `degraded`, or `none`, by the dimension's sense), the significance flag, the batch (null on a replica), and the matrix version.
- `drift_rank_changes`: the leader changes and top-k moves per capability and tier per night. Ranks are zero based over the full quality-mode ranking, and null when the column is not ranked. A `leader_changed` row is the new leader, with the earlier leader as `other_column_id`. When no column leads now, the row is the earlier leader with a null `to_rank`.

**Serving and outcomes**

- `recommendations`: the verbatim decision records (the candidates and the response, with the prompt text excluded), plus the affinity block when the request sent `affinity`.
- `conversation_affinity`: the last pick per conversation (D44), keyed by tenant and the HMAC of the caller's affinity key, never the key. A row expires a set time after its last use.
- `outcomes`: the telemetry-derived outcome rows, each with a foreign key to a recommendation.
- `classification_cache`: cached prompt classifications.

**Operations**

- `batches`: the engine-owned lease and uniqueness row per (kind, batch window). See [Jobs and scheduling](jobs-and-scheduling.md).
- `classifier_usage`: the daily per-tenant classifier quota and spend counters.
- `capture_windows`, `debug_captures`, `capture_access_log`: the debug-capture subsystem, with AES-256-GCM ciphertext, a key version, and an access audit trail.
- `alerts`: operator alerts (kind, severity, subject, message, acknowledged-at).

The nightly smoke and weekly sweep rows carry the measurement ledger. Other job kinds keep their lease metadata and default counters. The ledger adds these fields to the lease row:

| Fields | Meaning |
|---|---|
| `started_at` | First claim or recorded start. A takeover retains it. Older rows may have no value. |
| `cells_planned`, `cells_skipped` | Distinct (column, capability, tier) cells in the first composition, and planned cells with no persisted run. Any run status counts as an attempted cell. |
| `runs_ok`, `runs_failed`, `runs_timeout`, `runs_parse_failure` | Counts of persisted runs with status `ok`, `provider_error`, `timeout`, and `parse_failure`. A resume recomputes them from the whole batch. |
| `projected_usd`, `actual_usd` | Full batch projection and sum of `runs.cost`, in USD with six decimal places. The first projection survives a retry. Older rows have no projection. |
| `judge_usd` | Sum of returned judge token usage priced with the catalog snapshot read before each call. A malformed judge reply still counts. A provider error with no usage has no known cost. This field is separate from the G8 cap calculation. |
| `refusal_reason` | `spend_refusal` when the guard refuses the batch. The window is `skipped`. |
| `rebuilt_at`, `regression_scanned_at`, `calibrated_at`, `drift_reported_at`, `exported_at` | First successful completion of each follow-up on the original benchmark row. Database stages stamp in their result transaction. Export stamps after immutable publication succeeds. Drift stamps are reserved for the drift job. |
| `drift_night` | The night the drift report covered, set with `drift_reported_at`, and the first one is kept. A weekly sweep's window is an ISO week, so this is the only stored copy of its night. Older rows have no value. |

Counts and actual spend start at zero. The migration does not backfill older completed batches. Each completion transaction refreshes totals from persisted runs, so a resumed delivery cannot double count them. Judge costs accrue when replies arrive, before grading parses them. A failed grading can run again and incur another judge cost. Reads use `get_batch_by_id` or `get_batch`; `list_batches` has kind, status, and since filters and a descending `(created_at, id)` keyset for the API pagination contract.

The `drift_report` job writes a night with `drift::replace_night`. It deletes and inserts the night's rows in both tables in one transaction (a savepoint inside the caller's transaction), so a rerun leaves the same rows. `list_deltas` orders by night descending, then `|z|` descending, then capability, tier, column, and dimension. `list_rank_changes` orders by night descending, then capability, tier, kind, and column. Both use a keyset for the API pagination contract. `night_summary` counts a night's deltas, significant improvements and degradations, leader changes, and moves. `batch_night` reads a stamped batch's `drift_night`, and the batch API's drift block counts that night. `history_prune` never deletes either table.

## Compile-time checked queries and offline mode

Queries use `sqlx::query!` and `query_as!`, so the compiler checks every SQL statement against the schema. The checks read a cache in `.sqlx/` at the workspace root (over a hundred query JSON files), written by `scripts/sqlx-prepare.sh` (`cargo sqlx prepare --workspace` against a migrated database, spinning up a throwaway Postgres 16 when none is configured). CI and the scripts set `SQLX_OFFLINE=true`, so the workspace compiles with no database. `scripts/sqlx-prepare.sh --check` verifies the cache is current, and the fast tier fails when it is stale.

Store and job tests run against a real Postgres through `maverick-testdb`: one testcontainers Postgres 16 per test binary, a migrated template, and an isolated database per test.
