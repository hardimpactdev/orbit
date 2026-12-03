#!/usr/bin/env bash
# activity:list: PHP (FrankenPHP + Octane) vs the laravel-rust port, each on its own copy of fixed private fixtures
# (http/fixtures.sql + http/list-fixtures.sql) and its own sampling cache, both on 127.0.0.1 only. Compares responses,
# then the audit rows both sides wrote, then warm timings. Exits non-zero on an unexpected difference.
#   bin/list-probe.sh [timed-requests=200]
set -uo pipefail
HERE=$(cd "$(dirname "$0")/.." && pwd)
BASE=$HERE/../gateway-rust-queue
TIMED=${1:-200}
mkdir -p /tmp/spike; ROOT=$(mktemp -d /tmp/spike/list.XXXXXX); chmod 700 "$ROOT"
export SPIKE_PHP_PORT=18410 SPIKE_HTTP_PORT=18411 SPIKE_HTTP_HOST=127.0.0.1 SPIKE_PHP_WORKERS=4
. "$BASE/bin/env.sh"
export APP_KEY="base64:$(head -c 32 /dev/urandom | base64 -w0)" CACHE_STORE=file LARAVEL_STORAGE_PATH=$ROOT/php-storage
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
    cat "$HERE/http/fixtures.sql" "$HERE/http/list-fixtures.sql" | sqlite3 "$ROOT/$side.sqlite" || { echo "ABORT: fixtures"; exit 2; }
done
sqlite3 "$ROOT/rust.sqlite" "create table cache (key varchar not null primary key, value text not null, expiration datetime not null);"
DB_DATABASE=$ROOT/php.sqlite "$FRANKEN" run --config "$HERE/http/Caddyfile" --adapter caddyfile >"$ROOT/php.log" 2>&1 & PP=$!
DB_DATABASE=$ROOT/rust.sqlite "$B" serve >"$ROOT/rust.log" 2>&1 & RP=$!
for port in $SPIKE_PHP_PORT $SPIKE_HTTP_PORT; do
    for _ in $(seq 1 300); do (exec 3<>/dev/tcp/127.0.0.1/$port) 2>/dev/null && break; sleep 0.05; done
done
echo "== evidence in $ROOT"
P="python3 $HERE/http/list_probe.py $SPIKE_PHP_PORT $SPIKE_HTTP_PORT $ROOT"
last() { sqlite3 "$ROOT/$1.sqlite" "select max(id) from activity_log"; }
echo "== parity (matching cases; the first is the unfiltered first page, before any audit row exists)"
$P parity; prc=$?
echo "== audit rows of the parity requests, compared right after them (row 140 is the last fixture)"
python3 "$HERE/http/audit.py" compare "$ROOT/php.sqlite" "$ROOT/rust.sqlite" "$ROOT/response-ids-parity.json" 140; arc=$?
echo "  list successes sampled: php $(sqlite3 "$ROOT/php.sqlite" "select count(*) from activity_log where id > 140 and command = 'activity:list' and status = 'succeeded'"), rust $(sqlite3 "$ROOT/rust.sqlite" "select count(*) from activity_log where id > 140 and command = 'activity:list' and status = 'succeeded'")"
echo "  audit input of the sparse-append case: php $(sqlite3 "$ROOT/php.sqlite" "select properties from activity_log where request_id = 'd4000000-0000-4000-8000-000000000025'")"
echo "                                         rust $(sqlite3 "$ROOT/rust.sqlite" "select properties from activity_log where request_id = 'd4000000-0000-4000-8000-000000000025'")"
MP=$(last php); MR=$(last rust)
echo "== deliberate divergences, checked on their own"
$P divergent; drc=$?
echo "  their audit rows: php $(sqlite3 "$ROOT/php.sqlite" "select coalesce(group_concat(status || ':' || coalesce(error_code, '-'), ' '), 'none (successes already sampled)') from activity_log where id > $MP"); rust $(sqlite3 "$ROOT/rust.sqlite" "select coalesce(group_concat(status || ':' || coalesce(error_code, '-'), ' '), 'none') from activity_log where id > $MR")"
echo "== timing (fixture-bounded pages only)"
$P timing "$TIMED" | sed -n '/warm latency/,$p'; trc=${PIPESTATUS[0]}
echo "{\"after_load\":{\"php\":$(python3 "$BASE/bin/pss.py" --once "$PP"),\"rust\":$(python3 "$BASE/bin/pss.py" --once "$RP")}}"
exit $(( prc || arc || drc || trc ))
