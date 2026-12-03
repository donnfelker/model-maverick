-- class: online-safe
-- tables: tenants
--
-- Per-tenant overrides of the public rate limit and the history retention
-- (v1.1 spec §4.2, bead model-maverick-y7zj.5.2). Set through
-- PUT /internal/v1/tenants/{id}/limits, which checks the bounds (1 to 10000
-- requests a minute, 30 to 3650 days). Null means the config default applies:
-- ratelimit.rpm (MAVERICK_RATELIMIT_RPM) and history.retention_days
-- (MAVERICK_HISTORY_RETENTION_DAYS).

alter table tenants
  add column rpm_override int,
  add column retention_days_override int;
