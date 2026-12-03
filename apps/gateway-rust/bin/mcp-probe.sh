#!/usr/bin/env bash
# MCP activity-show: PHP's /mcp (FrankenPHP + Octane) as the reference and the Rust one-tool /mcp, each on its own
# private fixture copy and sampling cache, both on 127.0.0.1 only. Records the same exchange sequence on each and
# compares them (http/mcp_compare.py). Exits non-zero on an unexpected difference.
#   bin/mcp-probe.sh [timed-calls=100]
set -uo pipefail
HERE=$(cd "$(dirname "$0")/.." && pwd)
BASE=$HERE/../gateway-rust-queue
TIMED=${1:-100}
mkdir -p /tmp/spike; ROOT=$(mktemp -d /tmp/spike/mcp.XXXXXX); chmod 700 "$ROOT"
export SPIKE_PHP_PORT=18410 SPIKE_HTTP_PORT=18411 SPIKE_HTTP_HOST=127.0.0.1 SPIKE_PHP_WORKERS=4
. "$BASE/bin/env.sh"
export APP_KEY="base64:$(head -c 32 /dev/urandom | base64 -w0)" CACHE_STORE=file LARAVEL_STORAGE_PATH=$ROOT/php-storage
export SPIKE_MCP_MANIFEST=$GATEWAY/resources/mcp/tools.json
mkdir -p "$LARAVEL_STORAGE_PATH"/{framework/cache/data,framework/views,framework/sessions,logs,app}
B=$HERE/target/release/orbit-gateway-laravel-rust-queue
FRANKEN=$(dirname "$(readlink -f "$(command -v php)")")/frankenphp
PP=""; RP=""
trap 'for p in $PP $RP; do kill $p 2>/dev/null; done; wait 2>/dev/null' EXIT
for port in $SPIKE_PHP_PORT $SPIKE_HTTP_PORT; do
    (exec 3<>/dev/tcp/127.0.0.1/$port) 2>/dev/null && { echo "ABORT: port $port already in use"; exit 2; }
done
for side in php rust; do
    DB_DATABASE=$ROOT/$side.sqlite bash -c 'cd "$GATEWAY" && php artisan migrate --force -q' || { echo "ABORT: migrate"; exit 2; }
    sqlite3 "$ROOT/$side.sqlite" <"$HERE/http/fixtures.sql" || { echo "ABORT: fixtures"; exit 2; }
done
sqlite3 "$ROOT/rust.sqlite" "create table cache (key varchar not null primary key, value text not null, expiration datetime not null);"
DB_DATABASE=$ROOT/php.sqlite "$FRANKEN" run --config "$HERE/http/Caddyfile" --adapter caddyfile >"$ROOT/php.log" 2>&1 & PP=$!
DB_DATABASE=$ROOT/rust.sqlite "$B" serve >"$ROOT/rust.log" 2>&1 & RP=$!
for port in $SPIKE_PHP_PORT $SPIKE_HTTP_PORT; do
    for _ in $(seq 1 300); do (exec 3<>/dev/tcp/127.0.0.1/$port) 2>/dev/null && break; sleep 0.05; done
done
echo "== evidence in $ROOT"
echo "== PHP reference"; python3 "$HERE/http/mcp_probe.py" "$SPIKE_PHP_PORT" "$ROOT/php-mcp.json" "$TIMED" | cut -c1-150; [[ ${PIPESTATUS[0]} -eq 0 ]] || { echo "FAIL: PHP timed replies"; exit 1; }
echo "== Rust"; python3 "$HERE/http/mcp_probe.py" "$SPIKE_HTTP_PORT" "$ROOT/rust-mcp.json" "$TIMED" | cut -c1-150; [[ ${PIPESTATUS[0]} -eq 0 ]] || { echo "FAIL: Rust timed replies"; exit 1; }
echo "== comparison"
python3 "$HERE/http/mcp_compare.py" "$ROOT/php-mcp.json" "$ROOT/rust-mcp.json" "$ROOT/php.sqlite" "$ROOT/rust.sqlite" 3
