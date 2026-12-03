-- class: online-safe
-- tables: batches
--
-- Bead y7zj.3.7 (gap plan §3.2): the night a batch's drift report covered. A
-- nightly_smoke window is its night, but a weekly_sweep window is an ISO week, and its
-- night (the cron firing day, or the CLI --window date) was only in the job payload. The
-- drift_report job sets it in the transaction that stamps drift_reported_at, so
-- GET /internal/v1/batches/{id} can show that night's drift counts. Older rows keep null.
alter table batches
  add column drift_night date;
