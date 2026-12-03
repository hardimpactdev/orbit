#!/usr/bin/env bash
# Records PHP's /mcp reference for activity-show (FrankenPHP + Octane on private fixtures), with the audit rows its
# inner API requests write. Usage: bin/mcp-reference.sh [out.json]
set -uo pipefail
HERE=$(cd "$(dirname "$0")/.." && pwd)
BASE=$HERE/../gateway-rust-queue
mkdir -p /tmp/spike; ROOT=$(mktemp -d /tmp/spike/mcp-ref.XXXXXX); chmod 700 "$ROOT"
OUT=${1:-$ROOT/php-mcp.json}
export SPIKE_PHP_PORT=18410 SPIKE_PHP_WORKERS=2
. "$BASE/bin/env.sh"
export APP_KEY="base64:$(head -c 32 /dev/urandom | base64 -w0)" CACHE_STORE=file LARAVEL_STORAGE_PATH=$ROOT/php-storage
mkdir -p "$LARAVEL_STORAGE_PATH"/{framework/cache/data,framework/views,framework/sessions,logs,app}
FRANKEN=$(dirname "$(readlink -f "$(command -v php)")")/frankenphp
(exec 3<>/dev/tcp/127.0.0.1/$SPIKE_PHP_PORT) 2>/dev/null && { echo "ABORT: port in use"; exit 2; }
DB_DATABASE=$ROOT/php.sqlite bash -c 'cd "$GATEWAY" && php artisan migrate --force -q' || exit 2
sqlite3 "$ROOT/php.sqlite" <"$HERE/http/fixtures.sql" || exit 2
DB_DATABASE=$ROOT/php.sqlite "$FRANKEN" run --config "$HERE/http/Caddyfile" --adapter caddyfile >"$ROOT/php.log" 2>&1 & PP=$!
trap 'kill $PP 2>/dev/null; wait 2>/dev/null' EXIT
for _ in $(seq 1 200); do (exec 3<>/dev/tcp/127.0.0.1/$SPIKE_PHP_PORT) 2>/dev/null && break; sleep 0.05; done
python3 "$HERE/http/mcp_probe.py" "$SPIKE_PHP_PORT" "$OUT"
echo "== audit rows written: $(sqlite3 "$ROOT/php.sqlite" "select group_concat(command || ':' || status || ':' || coalesce(error_code,'-') || ':' || caller_ip, ' | ') from activity_log where id > 3")"
echo "== evidence in $ROOT, reference in $OUT"
