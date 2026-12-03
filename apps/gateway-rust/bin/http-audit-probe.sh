#!/usr/bin/env bash
# activity:show with the read audit on both sides: PHP's RecordCommandActivity (FrankenPHP + Octane) and the Rust port
# (src/read_audit.rs). PHP samples successful reads through its production `file` cache store in a private storage
# path; Rust through its framework's database cache store on its own private fixture copy. Checks parity of responses and audit rows, a concurrent same-key burst, a restart of both
# servers inside the 60 s window, failures, and a new sample after expiry; then times warm requests with audit on.
# Takes about 90 s. Exits non-zero on any failed check.
#   bin/http-audit-probe.sh [timed-requests=200] [workers=4]
set -uo pipefail
HERE=$(cd "$(dirname "$0")/.." && pwd)
BASE=$HERE/../gateway-rust-queue
TIMED=${1:-200}; export SPIKE_PHP_WORKERS=${2:-4}
mkdir -p /tmp/spike; ROOT=$(mktemp -d /tmp/spike/http-audit.XXXXXX); chmod 700 "$ROOT"
export SPIKE_PHP_PORT=18410 SPIKE_HTTP_PORT=18411 SPIKE_HTTP_HOST=127.0.0.1
. "$BASE/bin/env.sh"
export APP_KEY="base64:$(head -c 32 /dev/urandom | base64 -w0)"
# PHP keeps its production cache driver, `file` (GatewayCacheStore refuses `database`: its locks must hold across
# processes), in a private per-run storage path; laravel-rust uses its database store on its own fixture copy.
export CACHE_STORE=file LARAVEL_STORAGE_PATH=$ROOT/php-storage
mkdir -p "$LARAVEL_STORAGE_PATH"/{framework/cache/data,framework/views,framework/sessions,logs,app}
B=$HERE/target/release/orbit-gateway-laravel-rust-queue
FRANKEN=$(dirname "$(readlink -f "$(command -v php)")")/frankenphp
A="python3 $HERE/http/audit.py"
FAILS=0; PP=""; RP=""
check() { if [[ "$2" == "$3" ]]; then echo "  ok   $1 = $2"; else echo "  FAIL $1 = $2 (expected $3)"; FAILS=$((FAILS + 1)); fi; }
cleanup() { for p in $PP $RP; do kill "$p" 2>/dev/null; done; wait 2>/dev/null; }
trap cleanup EXIT
for port in $SPIKE_PHP_PORT $SPIKE_HTTP_PORT; do
    (exec 3<>/dev/tcp/127.0.0.1/$port) 2>/dev/null && { echo "ABORT: port $port already in use"; exit 2; }
done

for side in php rust; do
    DB_DATABASE=$ROOT/$side.sqlite bash -c 'cd "$GATEWAY" && php artisan migrate --force -q' || { echo "ABORT: migrate"; exit 2; }
    sqlite3 "$ROOT/$side.sqlite" <"$HERE/http/fixtures.sql" || { echo "ABORT: fixtures"; exit 2; }
done
# laravel-rust's database cache table (its schema: timestamp expiration).
sqlite3 "$ROOT/rust.sqlite" "create table cache (key varchar not null primary key, value text not null, expiration datetime not null);
  create index cache_expiration_index on cache (expiration);"
FIRST=3
echo "== evidence in $ROOT"

wait_up() { # port pid -> ms since $2... prints ms or fails
    local s=$1 port=$2 pid=$3
    for _ in $(seq 1 300); do
        kill -0 "$pid" 2>/dev/null || { echo dead; return; }
        (exec 3<>/dev/tcp/127.0.0.1/$port) 2>/dev/null && { echo $(( ($(date +%s%N) - s) / 1000000 )); return; }
        sleep 0.02
    done
    echo timeout
}
start_php() { local s; s=$(date +%s%N); DB_DATABASE=$ROOT/php.sqlite "$FRANKEN" run --config "$HERE/http/Caddyfile" --adapter caddyfile >>"$ROOT/php.log" 2>&1 & PP=$!; PHP_UP=$(wait_up "$s" "$SPIKE_PHP_PORT" "$PP"); }
start_rust() { local s; s=$(date +%s%N); DB_DATABASE=$ROOT/rust.sqlite "$B" serve >>"$ROOT/rust.log" 2>&1 & RP=$!; RUST_UP=$(wait_up "$s" "$SPIKE_HTTP_PORT" "$RP"); }
start_php; start_rust
echo "  listening (ms to accept): php $PHP_UP, rust $RUST_UP"
[[ $PHP_UP =~ ^[0-9]+$ && $RUST_UP =~ ^[0-9]+$ ]] || { echo "ABORT: a server did not start"; tail -n 20 "$ROOT/php.log" "$ROOT/rust.log"; exit 2; }

echo "== 1. response parity (the 14 cases, plus a failing read with query input)"
python3 "$HERE/http/probe.py" "$SPIKE_PHP_PORT" "$SPIKE_HTTP_PORT" "$ROOT" "$TIMED" parity || FAILS=$((FAILS + 1))
echo "== 2. audit rows of those requests: same content, order and sampling on both sides"
$A compare "$ROOT/php.sqlite" "$ROOT/rust.sqlite" "$ROOT/response-ids.json" "$FIRST" || FAILS=$((FAILS + 1))
check "php audit rows" "$(sqlite3 "$ROOT/php.sqlite" "select count(*) from activity_log where id > $FIRST")" 13
MARK_PHP=$(sqlite3 "$ROOT/php.sqlite" "select max(id) from activity_log"); MARK_RUST=$(sqlite3 "$ROOT/rust.sqlite" "select max(id) from activity_log")

echo "== 3. concurrent same-key burst: 20 successful reads at once, one sample per side"
T0=$(date +%s)
for side in php rust; do
    port=$SPIKE_PHP_PORT; [[ $side == rust ]] && port=$SPIKE_HTTP_PORT
    check "$side burst statuses (status count)" "$($A burst "$port" 127.0.10.1 2 20)" "200 20"
done
check "php samples after burst" "$($A count "$ROOT/php.sqlite" "$MARK_PHP" 127.0.10.1 api/v1/activities/2 succeeded)" 1
check "rust samples after burst" "$($A count "$ROOT/rust.sqlite" "$MARK_RUST" 127.0.10.1 api/v1/activities/2 succeeded)" 1

echo "== 4. restart both servers inside the window: the same key is not sampled again"
kill -TERM "$PP" "$RP"; wait "$PP" "$RP" 2>/dev/null
start_php; start_rust
echo "  restarted (ms to accept): php $PHP_UP, rust $RUST_UP"
for side in php rust; do
    port=$SPIKE_PHP_PORT; [[ $side == rust ]] && port=$SPIKE_HTTP_PORT
    check "$side read after restart" "$($A burst "$port" 127.0.10.1 2 1)" "200 1"
done
check "php samples after restart" "$($A count "$ROOT/php.sqlite" "$MARK_PHP" 127.0.10.1 api/v1/activities/2 succeeded)" 1
check "rust samples after restart" "$($A count "$ROOT/rust.sqlite" "$MARK_RUST" 127.0.10.1 api/v1/activities/2 succeeded)" 1

echo "== 5. failures are always recorded: 5 concurrent 403s per side"
for side in php rust; do
    port=$SPIKE_PHP_PORT; [[ $side == rust ]] && port=$SPIKE_HTTP_PORT
    $A burst "$port" 127.0.10.3 2 5 >/dev/null
done
check "php failed rows" "$($A count "$ROOT/php.sqlite" "$MARK_PHP" 127.0.10.3 api/v1/activities/2 failed)" 5
check "rust failed rows" "$($A count "$ROOT/rust.sqlite" "$MARK_RUST" 127.0.10.3 api/v1/activities/2 failed)" 5

echo "== 6. after the 60 s window expires, the same key is sampled once more"
left=$(( T0 + 62 - $(date +%s) )); [[ $left -gt 0 ]] && { echo "  waiting ${left}s"; sleep "$left"; }
for side in php rust; do
    port=$SPIKE_PHP_PORT; [[ $side == rust ]] && port=$SPIKE_HTTP_PORT
    $A burst "$port" 127.0.10.1 2 3 >/dev/null
done
check "php samples after expiry" "$($A count "$ROOT/php.sqlite" "$MARK_PHP" 127.0.10.1 api/v1/activities/2 succeeded)" 2
check "rust samples after expiry" "$($A count "$ROOT/rust.sqlite" "$MARK_RUST" 127.0.10.1 api/v1/activities/2 succeeded)" 2

echo "== 7. warm latency with the read audit on both sides (failures write a row; successes are sampled)"
BEFORE_PHP=$(sqlite3 "$ROOT/php.sqlite" "select count(*) from activity_log"); BEFORE_RUST=$(sqlite3 "$ROOT/rust.sqlite" "select count(*) from activity_log")
python3 "$HERE/http/probe.py" "$SPIKE_PHP_PORT" "$SPIKE_HTTP_PORT" "$ROOT" "$TIMED" timing || FAILS=$((FAILS + 1))
echo "{\"after_load\":{\"php\":$(python3 "$BASE/bin/pss.py" --once "$PP"),\"rust\":$(python3 "$BASE/bin/pss.py" --once "$RP")}}" | tee "$ROOT/memory.json"
TIMING_PHP=$(( $(sqlite3 "$ROOT/php.sqlite" "select count(*) from activity_log") - BEFORE_PHP )); TIMING_RUST=$(( $(sqlite3 "$ROOT/rust.sqlite" "select count(*) from activity_log") - BEFORE_RUST ))
echo "  audit rows written in the timing phase: php $TIMING_PHP, rust $TIMING_RUST (table totals: php $((BEFORE_PHP + TIMING_PHP)), rust $((BEFORE_RUST + TIMING_RUST)), incl. 3 fixture rows)"
check "timing-phase rows equal" "$TIMING_PHP" "$TIMING_RUST"
echo "== result: $FAILS failed check(s)"
exit $((FAILS > 0))
