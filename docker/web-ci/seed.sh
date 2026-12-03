#!/bin/sh
# The seed for docker/compose.web-ci.yml (bead y7zj.5.7; docker/README.md, "The web app CI
# engine"). POSIX sh: it runs in the curlimages/curl image.
#
# Everything goes through the seam (the internal listener), as the web app's own calls do:
#   1. four catalog columns, one per provider, each set to `active`;
#   2. the `web-ci` tenant: creation gives it a default pool with every active column;
#   3. a read-scoped API key for that tenant (the dashboard's key).
# Then it writes /tmp/seed.json ({"tenant_id", "tenant_name", "read_key_id", "read_key"})
# and stays up, so `docker compose exec -T seed cat /tmp/seed.json` can read it.
#
# A second run against the same database finds the tenant by name and only issues a new
# read key. The raw key is never printed: only its id.
set -eu

PUBLIC="${MAVERICK_PUBLIC_URL:?}"
INTERNAL="${MAVERICK_INTERNAL_URL:?}"
TOKEN="${MAVERICK_INTERNAL_TOKEN:?}"
TENANT_NAME="web-ci"
OUT=/tmp/seed.json
REPLY=/tmp/seed-reply.json

say() {
    printf 'seed: %s\n' "$*"
}

fail() {
    printf 'seed: FAIL: %s\n' "$*" >&2
    exit 1
}

# seam <method> <path> <expected status> [json body]: the reply body goes to $REPLY.
seam() {
    method="$1"
    path="$2"
    want="$3"
    if [ "$#" -ge 4 ]; then
        status="$(curl -sS -o "$REPLY" -w '%{http_code}' -X "$method" \
            -H "Authorization: Bearer $TOKEN" -H 'X-Maverick-Acting-Party: web-ci-seed' \
            -H 'Content-Type: application/json' --data "$4" "$INTERNAL$path")"
    else
        status="$(curl -sS -o "$REPLY" -w '%{http_code}' -X "$method" \
            -H "Authorization: Bearer $TOKEN" -H 'X-Maverick-Acting-Party: web-ci-seed' \
            "$INTERNAL$path")"
    fi
    [ "$status" = "$want" ] || fail "$method $path answered $status, not $want: $(cat "$REPLY")"
}

# field <name>: the string value of the JSON field <name> in $REPLY.
field() {
    value="$(sed -n "s/.*\"$1\"[[:space:]]*:[[:space:]]*\"\([^\"]*\)\".*/\1/p" "$REPLY")"
    [ -n "$value" ] || fail "no \"$1\" in $(cat "$REPLY")"
    printf '%s' "$value"
}

say "waiting for the engine"
ready=""
i=0
while [ "$i" -lt 120 ]; do
    up="$(curl -s -o /dev/null -w '%{http_code}' "$PUBLIC/up" || true)"
    seam_up="$(curl -s -o /dev/null -w '%{http_code}' -H "Authorization: Bearer $TOKEN" \
        "$INTERNAL/internal/v1/tenants?limit=1" || true)"
    if [ "$up" = 200 ] && [ "$seam_up" = 200 ]; then
        ready=1
        break
    fi
    i=$((i + 1))
    sleep 1
done
[ -n "$ready" ] || fail "the engine did not answer /up and the seam within 120 s"

seam GET "/internal/v1/tenants?limit=200" 200
tenant_id="$(grep -o "\"id\":\"ten_[^\"]*\",\"name\":\"$TENANT_NAME\"" "$REPLY" |
    head -n 1 | cut -d'"' -f4 || true)"

if [ -n "$tenant_id" ]; then
    say "tenant $TENANT_NAME exists ($tenant_id); issuing a new read key only"
else
    for column in \
        'anthropic web-ci-claude 3.0 15.0' \
        'openai web-ci-gpt 1.25 10.0' \
        'google web-ci-gemini 1.25 5.0' \
        'xai web-ci-grok 3.0 15.0'; do
        # shellcheck disable=SC2086 # split the four words on purpose
        set -- $column
        seam POST /internal/v1/columns 201 \
            "{\"provider\":\"$1\",\"model_id\":\"$2\",\"endpoint\":\"direct\",\"pricing\":{\"input_per_mtok\":$3,\"output_per_mtok\":$4}}"
        column_id="$(field column_id)"
        seam PUT "/internal/v1/columns/$column_id" 200 '{"status":"active"}'
        say "column $column_id: $1 $2, active"
    done
    seam POST /internal/v1/tenants 201 "{\"name\":\"$TENANT_NAME\"}"
    tenant_id="$(grep -o '"tenant":{"id":"ten_[^"]*"' "$REPLY" | cut -d'"' -f6)"
    [ -n "$tenant_id" ] || fail "no tenant id in $(cat "$REPLY")"
    say "tenant $tenant_id: $TENANT_NAME, with a default pool of the four columns"
fi

seam POST "/internal/v1/tenants/$tenant_id/api-keys" 201 '{"name":"web-ci-dashboard","scope":"read"}'
key_id="$(field id)"
key="$(field key)"
printf '{"tenant_id":"%s","tenant_name":"%s","read_key_id":"%s","read_key":"%s"}\n' \
    "$tenant_id" "$TENANT_NAME" "$key_id" "$key" >"$OUT.tmp"
mv "$OUT.tmp" "$OUT"
rm -f "$REPLY"
say "read key $key_id issued; the seed is in $OUT"
say "done"

while :; do
    sleep 3600
done
