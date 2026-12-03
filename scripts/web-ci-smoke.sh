#!/usr/bin/env bash
# The smoke for docker/compose.web-ci.yml, the web app CI engine (bead y7zj.5.7;
# docker/README.md, "The web app CI engine").
#
# It brings the compose project up with `--wait`, so every service must be running or
# healthy, then checks:
#   1. GET /up on the public listener;
#   2. GET /internal/v1/tenants: 401 without the token, and the seeded `web-ci` tenant
#      with it;
#   3. the seeded tenant's default pool holds the four seeded columns;
#   4. the seeded read key reads GET /v1/models (the four columns) and gets
#      403 insufficient_scope on a config write.
#
# The project has its own name and random loopback ports, so it never clashes with a
# development copy. No real provider is called. On failure it prints every service's
# logs. `docker compose down` runs on exit.
#
#   WEB_CI_SKIP_BUILD=1 scripts/web-ci-smoke.sh   reuses the maverick:web-ci image
set -Eeuo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

COMPOSE=(docker compose -f docker/compose.web-ci.yml -p "maverick-web-ci-smoke-$$")
TOKEN="web-ci:web-ci-internal-token-not-a-secret"
export MAVERICK_WEB_CI_PUBLIC_PORT=0
export MAVERICK_WEB_CI_INTERNAL_PORT=0

step=0
log() {
    step=$((step + 1))
    printf '==> [%d] %s\n' "$step" "$*"
}

fail() {
    echo "FAIL: $*" >&2
    exit 1
}

cleanup() {
    local status=$?
    if [[ $status -ne 0 ]]; then
        echo "SMOKE FAILED (exit $status) at step $step"
        "${COMPOSE[@]}" ps -a || true
        "${COMPOSE[@]}" logs --no-color --tail 80 || true
    fi
    "${COMPOSE[@]}" down --volumes --remove-orphans --timeout 5 >/dev/null 2>&1 || true
    exit "$status"
}
trap cleanup EXIT

# get <url> [curl args...]: prints the body, then the status on its own last line.
get() {
    local url="$1"
    shift
    curl -sS -w '\n%{http_code}' "$@" "$url"
}

status_of() {
    printf '%s' "${1##*$'\n'}"
}

body_of() {
    printf '%s' "${1%$'\n'*}"
}

log "docker compose up --wait"
build=(--build)
if [[ "${WEB_CI_SKIP_BUILD:-}" == 1 ]]; then
    build=()
fi
"${COMPOSE[@]}" up "${build[@]}" --wait --wait-timeout 300
"${COMPOSE[@]}" ps -a

migrate="$("${COMPOSE[@]}" ps -a -q migrate)"
[[ "$(docker inspect -f '{{.State.ExitCode}}' "$migrate")" == 0 ]] || fail "migrate did not exit 0"
public="$("${COMPOSE[@]}" port engine 8080)"
internal="$("${COMPOSE[@]}" port engine 8081)"
[[ "$public" == 127.0.0.1:* && "$internal" == 127.0.0.1:* ]] \
    || fail "the engine ports are not on 127.0.0.1: $public $internal"

log "GET /up"
reply="$(get "http://$public/up")"
[[ "$(status_of "$reply")" == 200 && "$(body_of "$reply")" == '{"status":"ok"}' ]] \
    || fail "/up answered $reply"

log "GET /internal/v1/tenants"
reply="$(get "http://$internal/internal/v1/tenants")"
[[ "$(status_of "$reply")" == 401 ]] || fail "no token: $reply"
reply="$(get "http://$internal/internal/v1/tenants" -H "Authorization: Bearer $TOKEN")"
echo "tenants: $(body_of "$reply")"
[[ "$(status_of "$reply")" == 200 ]] || fail "with the token: $reply"
[[ "$(body_of "$reply")" == *'"name":"web-ci","status":"active"'* ]] \
    || fail "the web-ci tenant is not listed"

log "the seed: the tenant's default pool"
seed="$("${COMPOSE[@]}" exec -T seed cat /tmp/seed.json)"
tenant_id="$(sed -n 's/.*"tenant_id":"\([^"]*\)".*/\1/p' <<<"$seed")"
key_id="$(sed -n 's/.*"read_key_id":"\([^"]*\)".*/\1/p' <<<"$seed")"
read_key="$(sed -n 's/.*"read_key":"\([^"]*\)".*/\1/p' <<<"$seed")"
[[ "$tenant_id" == ten_* && "$key_id" == key_* && "$read_key" == mk_live_* ]] \
    || fail "the seed file is incomplete"
echo "seed: tenant $tenant_id, read key $key_id"
reply="$(get "http://$internal/internal/v1/tenants/$tenant_id" -H "Authorization: Bearer $TOKEN")"
[[ "$(status_of "$reply")" == 200 ]] || fail "the tenant summary: $reply"
pool="$(body_of "$reply" | grep -o '"model_column_ids":\[[^]]*\]')"
echo "default pool: $pool"
[[ "$(grep -o '"col_' <<<"$pool" | wc -l)" == 4 ]] || fail "the default pool does not hold four columns"
[[ "$(body_of "$reply")" == *"\"id\":\"$key_id\""*'"scope":"read"'* ]] \
    || fail "the read key is not on the tenant"

log "the read key: GET /v1/models, and a config write"
reply="$(get "http://$public/v1/models" -H "Authorization: Bearer $read_key")"
[[ "$(status_of "$reply")" == 200 ]] || fail "GET /v1/models answered $(status_of "$reply")"
for model in web-ci-claude web-ci-gpt web-ci-gemini web-ci-grok; do
    [[ "$(body_of "$reply")" == *"\"model_id\":\"$model\""* ]] || fail "/v1/models misses $model"
done
reply="$(get "http://$public/v1/config/weights" -X PUT -H "Authorization: Bearer $read_key" \
    -H 'Content-Type: application/json' -d '{"weights":[]}')"
echo "PUT /v1/config/weights with the read key: $(status_of "$reply") $(body_of "$reply")"
[[ "$(status_of "$reply")" == 403 && "$(body_of "$reply")" == *'"code":"insufficient_scope"'* ]] \
    || fail "the read key could write the config"

echo "SMOKE PASSED"
