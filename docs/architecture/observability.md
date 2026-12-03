# Observability

The engine and the proxy emit structured traces and metrics. The one hard rule is that nothing customer-sensitive is emitted. See [Privacy and zero retention](privacy-and-zero-retention.md) for the redaction guarantee this builds on.

## Tracing

Both binaries use `tracing` with a JSON subscriber, so every log line is a structured event that a collector can parse. Spans carry request context (ids, the tenant, the workload capability), never content.

The redaction rule is enforced at the span boundary:

- Every `#[tracing::instrument]` uses `skip_all` and names an explicit allowlist of fields. A function argument is captured only if it is on the allowlist, so a prompt, a body, or a key is never captured by accident.
- The `instrument-lint` crate is a CI check (D19) that fails the build for any `#[instrument]` without `skip_all`.
- In tests, `test-support` captures the emitted traces and runs a secret-leak guard, so a test fails if a known secret appears in the logs.

## OTLP export

When `MAVERICK_OTEL_EXPORTER_ENDPOINT` is set, the engine exports traces and metrics over OTLP with `opentelemetry-otlp` and `tracing-opentelemetry`. An empty endpoint disables the export, so a local run needs no collector. `MAVERICK_OTEL_SERVICE_NAME` sets the service name (default `maverick`). The proxy has its own OTLP settings (`MAVERICK_PROXY_OTLP_ENDPOINT`, `MAVERICK_PROXY_OTLP_SERVICE_NAME`). It exports no spans. For each settled request, including one that dispatched nothing, it exports a `maverick.recommendation` log record and counts the request in `maverick_proxy_recommendations_total` (labels `measured` and `classification_method`). It continues the caller's W3C trace context into the engine and the providers (D31). A request whose recommendation says `telemetry: false` (the D39 opt-out) exports no record and is not counted (D43). A request that fails before the engine answers has no opt-out flag, so it is recorded.

The privacy acceptance suite (`maverick-acceptance`) points the engine's and the proxy's exporters at one mock OTLP collector. Its canary test flushes both pipelines and checks that no canary appears in any exported span, log record, or metric label.

## Metrics

The engine records operational metrics at their producers (batch progress, spend, job outcomes, queue depth) through the same OTLP pipeline. Metric labels follow the same redaction rule: no prompt, no completion, no credential, and no unbounded customer value as a label.

### Batch metrics

Each benchmark batch (`nightly_smoke`, `weekly_sweep`) records five metrics when it finishes. A dashboard or an alert rule can watch the nights with them and never read the database. The batch watchdog and the nightly summary are the alerts that read the database.

| Metric (OTLP) | Prometheus name | Type | Attributes | Value |
|---|---|---|---|---|
| `maverick.batch.duration_seconds` | `maverick_batch_duration_seconds` | histogram | `kind`, `status` | The wall-clock time of the delivery that finished the batch. `status` is `completed` or `skipped` (a spend refusal). |
| `maverick.batch.runs` | `maverick_batch_runs_total` | counter | `kind`, `status` | The batch's runs by run status: `ok`, `provider_error`, `timeout`, or `parse_failure`. |
| `maverick.batch.cells_skipped` | `maverick_batch_cells_skipped_total` | counter | `kind` | The planned cells that got no run. A refused batch skips every cell. |
| `maverick.batch.spend_usd` | `maverick_batch_spend_usd_total` | counter | `kind`, `component` | The spend in USD. `component` is `runs` (the G8 guard's actual spend) or `judge` (grading spend). |
| `maverick.batch.chain_lag_seconds` | `maverick_batch_chain_lag_seconds` | histogram | `kind` | The time from the batch's completion to its `drift_report` stamp, the end of its chain. |

- The values come from the batch's ledger row, the same numbers `maverick batch status` prints. A redelivered batch that finds its window finished records nothing.
- The Prometheus names assume the Collector's default name translation: dots become underscores, and a counter gets `_total`.
- The two histograms have buckets from 1 second to 16 hours. The SDK default stops under 3 hours, which is shorter than a weekly sweep can run.
- The attribute allowlist is `kind`, `status`, `capability`, and `component`. Each value comes from a fixed set. No batch metric uses `capability` yet. No batch metric carries a column id, a tenant id, a secret, or a prompt.
- The acceptance test `crates/acceptance/tests/batch_metrics.rs` checks this. It points the engine's OTLP pipeline at the mock collector, runs a fake night through the whole job chain, and decodes the export. It checks each metric's name and attribute keys, and that no task prompt is in the export.
- The older `maverick_batch_spend_usd` histogram (one point per batch, run spend only) stays as it is.

`docs/ops/grafana/nightly.json` is an example Grafana dashboard over the Prometheus names. Import it and pick the Prometheus data source that the Collector writes to. It shows the finished batches by status, the duration and chain lag p95, the runs by status, the failed run share, the spend by component, and the skipped cells. A `kind` variable filters every panel.

## Alerts

`maverick-alerts` turns operational conditions (a regression, a spend-cap trip, a failed batch) into alert rows and delivers them by SMTP (`MAVERICK_SMTP_URL`) and by a signed HMAC webhook (`MAVERICK_ALERTS_WEBHOOK_URL`, `MAVERICK_ALERTS_WEBHOOK_SECRET`). Alerts are the human-facing side of observability, separate from the trace and metric streams a collector ingests.

An unresolved classifier makes no classifier calls, so the classifier's failure-rate alert cannot fire. The engine raises its own `classifier_degraded` alert instead: critical, with subject `reason: "unresolved"`, once the classifier has been unresolved for 5 min. A later resolution writes an `info` alert of the same kind (`reason: "resolved"`). See D41 in [Request path](request-path.md).

The zero-retention classifier column (`classifier.zero_retention_column`) is watched like a pool member. When it resolves but holds no valid zero evidence, the engine writes a critical `classifier_degraded` alert with `reason: "zero_retention_evidence"`. The subject also names `classifier_column`, `column_id`, and `zero_retention_column`. When the evidence is valid again, it writes an `info` alert of the same kind (`reason: "zero_retention_evidence_restored"`). The check runs at boot, every 5 min, and after each `PUT /internal/v1/columns/{id}`. See spec §8.3 and "Zero-retention evidence" in [Operations](../operations.md).
