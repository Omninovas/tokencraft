#!/usr/bin/env bash
set -euo pipefail
umask 077

if [[ -r /etc/secrets/tokencraft.env ]]; then
    set -a
    source /etc/secrets/tokencraft.env
    set +a
fi

: "${DATABASE_URL:?Set the Render Postgres external URL with sslmode=verify-full}"
: "${APP_BASE_URL:?Set the public HTTPS origin for the console}"
: "${SESSION_SECRET:?Set an independent 32-byte hex secret}"
: "${TOKENCRAFT_DEMO_PAYLOAD_KEY:?Set an independent 32-byte hex secret}"
: "${TOKENCRAFT_CONNECTOR_TOKEN_EXAMPLE:?Set an independent bearer token}"

export FOUNDATION_ENV=staging COOKIE_SECURE=true
export TOKENCRAFT_LISTEN_IP="${TOKENCRAFT_LISTEN_IP:-0.0.0.0}"
export API_GATEWAY_PORT="${PORT:-10000}"
bundle_dir="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
export TOKENCRAFT_CORE_CATALOG="$bundle_dir/catalog.json"
export TOKENCRAFT_CONNECTORS="$bundle_dir/bindings.json"

connector=
gateway=
migration=
state=

stop_child() {
    local pid=$1 name=$2 grace=$3
    local deadline=$((SECONDS + grace))
    local status=0
    if [[ -z "$pid" ]] || ! kill -TERM "$pid" 2>/dev/null; then
        return 0
    fi
    while kill -0 "$pid" 2>/dev/null; do
        if (( SECONDS >= deadline )); then
            printf '%s did not stop within %s seconds\n' "$name" "$grace" >&2
            kill -KILL "$pid" 2>/dev/null || true
            wait "$pid" 2>/dev/null || true
            return 1
        fi
        sleep 0.1
    done
    wait "$pid" 2>/dev/null || status=$?
    if (( status == 143 )); then
        return 0
    fi
    return "$status"
}

cleanup() {
    local status=$?
    trap - EXIT
    trap '' TERM INT
    # Keep the connector alive while the gateway drains its in-flight requests.
    stop_child "$gateway" api-gateway 20 || status=1
    stop_child "$connector" connector 2 || status=1
    stop_child "$migration" 'schema initializer' 2 || status=1
    if [[ -n "$state" ]]; then
        rm -rf -- "$state"
    fi
    exit "$status"
}
trap cleanup EXIT
trap 'exit 0' TERM INT

case "${TOKENCRAFT_RENDER_MIGRATE_ON_START:-false}" in
    true)
        admin-cli initialize-demo &
        migration=$!
        wait "$migration"
        migration=
        ;;
    false) ;;
    *) echo "Set TOKENCRAFT_RENDER_MIGRATE_ON_START to true or false" >&2; exit 2 ;;
esac

if [[ -n "${TOKENCRAFT_EXAMPLE_CONNECTOR_DATABASE_URL:-}" ]]; then
    if [[ "$TOKENCRAFT_EXAMPLE_CONNECTOR_DATABASE_URL" == "$DATABASE_URL" ]]; then
        echo "Use a separate PostgreSQL login for the example connector" >&2
        exit 2
    fi
    connector_storage=--postgres
else
    state="$(mktemp -d)"
    connector_storage="$state"
fi
(
    # Forward only the connector's own credentials.
    while IFS= read -r name; do
        case "$name" in
            PATH|TOKENCRAFT_CONNECTOR_TOKEN_EXAMPLE|TOKENCRAFT_EXAMPLE_CONNECTOR_DATABASE_URL) ;;
            *) export -n "$name" ;;
        esac
    done < <(compgen -e)
    exec tokencraft example-connector "$connector_storage"
) &
connector=$!
api-gateway &
gateway=$!
if wait -n "$gateway" "$connector"; then
    echo "A Render demo process stopped unexpectedly" >&2
    exit 1
else
    exit "$?"
fi
