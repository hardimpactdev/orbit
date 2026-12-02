#!/usr/bin/env bash
# operation:show: PHP (FrankenPHP + Octane) vs the laravel-rust port, each on its own copy of the synthetic fixtures
# (http/fixtures.sql + http/operation-fixtures.sql) and its own sampling cache, both on 127.0.0.1 only. Compares responses,
# then the audit rows both sides wrote, then warm timings. Exits non-zero on an unexpected difference.
#   bin/operation-probe.sh [timed-requests=200]
set -uo pipefail
HERE=$(cd "$(dirname "$0")/.." && pwd)
BASE=$HERE/../gateway-rust-queue
TIMED=${1:-200}
mkdir -p /tmp/spike; ROOT=$(mktemp -d /tmp/spike/operation.XXXXXX); chmod 700 "$ROOT"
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
    cat "$HERE/http/fixtures.sql" "$HERE/http/operation-fixtures.sql" | sqlite3 "$ROOT/$side.sqlite" || { echo "ABORT: fixtures"; exit 2; }
done
sqlite3 "$ROOT/rust.sqlite" "create table cache (key varchar not null primary key, value text not null, expiration datetime not null);"
DB_DATABASE=$ROOT/php.sqlite "$FRANKEN" run --config "$HERE/http/Caddyfile" --adapter caddyfile >"$ROOT/php.log" 2>&1 & PP=$!
DB_DATABASE=$ROOT/rust.sqlite "$B" serve >"$ROOT/rust.log" 2>&1 & RP=$!
for port in $SPIKE_PHP_PORT $SPIKE_HTTP_PORT; do
    for _ in $(seq 1 300); do (exec 3<>/dev/tcp/127.0.0.1/$port) 2>/dev/null && break; sleep 0.05; done
done
echo "== evidence in $ROOT"
P="python3 $HERE/http/operation_probe.py $SPIKE_PHP_PORT $SPIKE_HTTP_PORT $ROOT"
echo "== parity"
$P parity; prc=$?
echo "== audit rows of the parity requests, compared right after them (row 3 is the last fixture row)"
python3 "$HERE/http/audit.py" compare "$ROOT/php.sqlite" "$ROOT/rust.sqlite" "$ROOT/response-ids.json" 3; arc=$?
for side in php rust; do
    echo "  $side: $(sqlite3 "$ROOT/$side.sqlite" "select count(*) || ' rows; ' || sum(subject_type = 'App\Models\Operation') || ' with the Operation as subject' from activity_log where id > 3")"
    nn=$(sqlite3 "$ROOT/$side.sqlite" "select count(*) from activity_log where request_id = 'e5000000-0000-4000-8000-000000000021'")
    [[ $nn == 0 ]] && echo "  ok   $side: no audit row for the non-numeric request" || { echo "  FAIL $side: $nn audit row(s) for the non-numeric request"; arc=1; }
done
echo "== timing"
$P timing "$TIMED"; trc=$?
echo "{\"after_load\":{\"php\":$(python3 "$BASE/bin/pss.py" --once "$PP"),\"rust\":$(python3 "$BASE/bin/pss.py" --once "$RP")}}"
exit $(( prc || arc || trc ))
