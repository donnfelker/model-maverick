-- class: online-safe
-- tables: batches
-- Additive nightly ledger. Defaults preserve existing lease rows.
alter table batches
  add column started_at timestamptz,
  add column cells_planned int not null default 0,
  add column cells_skipped int not null default 0,
  add column runs_ok int not null default 0,
  add column runs_failed int not null default 0,
  add column runs_timeout int not null default 0,
  add column runs_parse_failure int not null default 0,
  add column projected_usd numeric(12,6),
  add column actual_usd numeric(12,6) not null default 0,
  add column judge_usd numeric(12,6) not null default 0,
  add column refusal_reason text,
  add column rebuilt_at timestamptz,
  add column regression_scanned_at timestamptz,
  add column calibrated_at timestamptz,
  add column drift_reported_at timestamptz,
  add column exported_at timestamptz;
