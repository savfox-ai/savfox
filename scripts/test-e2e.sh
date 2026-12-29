#!/bin/bash
# Run against an isolated, loopback-only gateway and its own credential store.
set -euo pipefail
cd "$(dirname "$0")/.."
if [[ "${1:-}" == --port ]]; then shift; fi
port="${E2E_PORT:-${1:-}}"
if [[ -z "$port" ]]; then
    port=$(python3 -c 'import socket; s=socket.socket(); s.bind(("127.0.0.1", 0)); print(s.getsockname()[1])')
fi
export E2E_GATEWAY_URL="http://127.0.0.1:$port"
E2E_GATEWAY_TOKEN=$(python3 -c 'import secrets; print(secrets.token_hex(32))')
export E2E_GATEWAY_TOKEN
cargo build --locked -p savfox-gateway-server --bin savfox-gateway
target=$(cargo metadata --no-deps --format-version 1 | python3 -c 'import json,sys; print(json.load(sys.stdin)["target_directory"])')
home=$(mktemp -d "$target/gateway-e2e.XXXXXXXX")
cleanup() {
    if [[ -n "${pid:-}" ]]; then
        kill "$pid" 2>/dev/null || true
        wait "$pid" 2>/dev/null || true
    fi
    rm -rf -- "$home"
}
trap cleanup EXIT
export SAVFOX_HOME="$home"
SAVFOX_GATEWAY_TOKEN="$E2E_GATEWAY_TOKEN" "$target/debug/savfox-gateway" gateway --host 127.0.0.1 --port "$port" &
pid=$!
for ((attempt=0; attempt<60; attempt++)); do
    kill -0 "$pid"
    if curl -fsS --max-time 2 "$E2E_GATEWAY_URL/health" >/dev/null 2>&1; then
        kill -0 "$pid"
        cargo test --locked -p savfox-gateway-server --test e2e_gateway -- --ignored --test-threads=1
        export SAVFOX_HOME="$home/lifecycle"
        mkdir -p "$SAVFOX_HOME"
        cargo test --locked -p savfox-gateway-server --test gateway_lifecycle_test -- --ignored
        exit 0
    fi
    sleep 1
done
echo 'Gateway failed to become ready' >&2
exit 1
