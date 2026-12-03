-- class: online-safe
-- tables: drift_deltas, drift_rank_changes
--
-- Bead y7zj.3.5 (gap plan §3.2): the nightly drift results. `drift_deltas` has one row per
-- measured cell and dimension per night. `drift_rank_changes` has the leader changes and
-- top-k moves per capability and tier. The drift_report job replaces a whole night in one
-- transaction. Neither table is ever pruned, like aggregates.
create table drift_deltas (
  as_of            date not null,
  model_column_id  text not null references model_columns(id),
  capability       text not null,
  difficulty_tier  smallint not null,
  dimension        text not null,
  prev             real not null,
  curr             real not null,
  delta_prev       real not null,
  delta_7d         real,
  delta_30d        real,
  z                real not null,
  direction        text not null check (direction in ('improved', 'degraded', 'none')),
  significant      boolean not null,
  batch_id         text,
  matrix_version   text not null,
  created_at       timestamptz not null default now(),
  primary key (model_column_id, capability, difficulty_tier, dimension, as_of)
);

create index drift_deltas_as_of_significant on drift_deltas (as_of desc, significant);

create table drift_rank_changes (
  as_of            date not null,
  capability       text not null,
  difficulty_tier  smallint not null,
  kind             text not null check (kind in ('leader_changed', 'rank_moved')),
  model_column_id  text not null references model_columns(id),
  from_rank        int,
  to_rank          int,
  other_column_id  text references model_columns(id),
  matrix_version   text not null,
  created_at       timestamptz not null default now(),
  primary key (as_of, capability, difficulty_tier, kind, model_column_id)
);

create index drift_rank_changes_as_of_capability on drift_rank_changes (as_of desc, capability);
