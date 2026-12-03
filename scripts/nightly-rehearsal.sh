#!/usr/bin/env bash
# The nightly rehearsal (bead y7zj.2.7): two simulated nights end to end, then a missed
# third, so the first live nightly is not the first time the whole path runs.
#
# Builds the real `maverick` binary, then runs crates/e2e/tests/nightly_rehearsal.rs. That
# test starts Postgres 16 (testcontainers) and the fake provider over HTTP with a per-night
# schedule, then runs `maverick migrate`, `serve --worker-only`, `serve --api-only`, and
# the CLI as separate processes:
#
#   1. migrate, three columns and a tenant through the seam, the synthetic mini-corpus;
#   2. night 1 via `maverick batch run`: the ledger row, the chain stamps, the summary;
#   3. night 2, where one column degrades and one improves: the drift deltas, the leader
#      change, the regression alert, the summary, and the batch detail's drift counts;
#   4. night 3 left unrun: the worker's batch_watchdog writes `nightly_missed`;
#   5. metrics: skipped with a logged reason (the e2e harness has no OTLP collector);
#   6. GET /v1/history/drift and rank-changes, and `maverick drift report --night D2`.
#
# It needs Docker. No real provider is called and nothing leaves localhost. The nights are
# real dates next to the wall clock, and every cron is pinned to ten minutes before the
# run, so no scheduled job fires during it except the per-minute watchdog.
#
# Each step prints its UTC start time and PASS. A failure prints FAIL with the step, then
# the last 50 lines of each process log. Process logs and the fake provider's request log
# (prompt hashes only) go to target/nightly-rehearsal/<timestamp>/.
#
# MAVERICK_E2E_BREAK=<step> fails that step on purpose, to check the failure report.
# CARGO names the cargo command (default: cargo; for example `mm-cargo` on a shared host).
set -Eeuo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT_DIR"

read -r -a CARGO_CMD <<<"${CARGO:-cargo}"
export SQLX_OFFLINE="${SQLX_OFFLINE:-true}"
export MAVERICK_TEST_REQUIRE_DB="${MAVERICK_TEST_REQUIRE_DB:-1}"

# The harness checks that both binaries exist, so the proxy is built too.
echo "==> building maverick and maverick-proxy"
"${CARGO_CMD[@]}" build -p maverick -p maverick-proxy

target_dir="$("${CARGO_CMD[@]}" metadata --format-version 1 --no-deps |
    grep -o '"target_directory":"[^"]*"' | cut -d'"' -f4)"
export MAVERICK_E2E_BIN_DIR="${target_dir}/debug"
echo "==> binaries in ${MAVERICK_E2E_BIN_DIR}"

exec "${CARGO_CMD[@]}" test -p maverick-e2e --test nightly_rehearsal -- --ignored --nocapture
