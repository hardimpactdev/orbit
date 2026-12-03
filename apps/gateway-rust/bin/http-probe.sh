#!/usr/bin/env bash
# activity:show coexistence probe: PHP (FrankenPHP + Octane worker, the production worker shape) and laravel-rust,
# each on its own copy of the same synthetic fixtures, both bound to 127.0.0.1 only. Prints parity, warm latency,
# memory and time to first response; exits non-zero on a parity difference.
#   bin/http-probe.sh [timed-requests=200] [workers=4]
set -uo pipefail
HERE=$(cd "$(dirname "$0")/.." && pwd)
BASE=$HERE/../gateway-rust-queue
TIMED=${1:-200}; export SPIKE_PHP_WORKERS=${2:-4}
mkdir -p /tmp/spike; ROOT=$(mktemp -d /tmp/spike/http.XXXXXX); chmod 700 "$ROOT"
export SPIKE_PHP_PORT=18410 SPIKE_HTTP_PORT=18411 SPIKE_HTTP_HOST=127.0.0.1
. "$BASE/bin/env.sh"
# A fresh 32-byte test key per run: the FrankenPHP worker builds Laravel's encrypter at boot (aes-256-cbc).
export APP_KEY="base64:$(head -c 32 /dev/urandom | base64 -w0)"
B=$HERE/target/release/orbit-gateway-laravel-rust-queue
FRANKEN=$(dirname "$(readlink -f "$(command -v php)")")/frankenphp
CHILDREN=()
cleanup() { for p in "${CHILDREN[@]}"; do kill "$p" 2>/dev/null; done; wait 2>/dev/null; }
trap cleanup EXIT
for port in $SPIKE_PHP_PORT $SPIKE_HTTP_PORT; do
    (exec 3<>/dev/tcp/127.0.0.1/$port) 2>/dev/null && { echo "ABORT: port $port already in use"; exit 2; }
done

for side in php rust; do
    DB_DATABASE=$ROOT/$side.sqlite bash -c 'cd "$GATEWAY" && php artisan migrate --force -q' || { echo "ABORT: migrate"; exit 2; }
    sqlite3 "$ROOT/$side.sqlite" <"$HERE/http/fixtures.sql" || { echo "ABORT: fixtures"; exit 2; }
done
echo "== evidence in $ROOT; fixtures: $(sqlite3 "$ROOT/php.sqlite" 'select count(*) from nodes') nodes, $(sqlite3 "$ROOT/php.sqlite" 'select count(*) from activity_log') activities per copy"

up() { # port pid -> ms until the first HTTP answer
    local s=$1 port=$2 pid=$3
    for _ in $(seq 1 300); do
        kill -0 "$pid" 2>/dev/null || { echo "dead"; return; }
        curl -s -o /dev/null --interface 127.0.10.2 "http://127.0.0.1:$port/api/v1/activities/1" && { echo $(( ($(date +%s%N) - s) / 1000000 )); return; }
        sleep 0.05
    done
    echo "timeout"
}

s=$(date +%s%N)
DB_DATABASE=$ROOT/php.sqlite "$FRANKEN" run --config "$HERE/http/Caddyfile" --adapter caddyfile >"$ROOT/php.log" 2>&1 & PP=$!; CHILDREN+=("$PP")
php_up=$(up "$s" "$SPIKE_PHP_PORT" "$PP")
s=$(date +%s%N)
DB_DATABASE=$ROOT/rust.sqlite "$B" serve >"$ROOT/rust.log" 2>&1 & RP=$!; CHILDREN+=("$RP")
rust_up=$(up "$s" "$SPIKE_HTTP_PORT" "$RP")
echo "{\"first_response_ms\":{\"php\":\"$php_up\",\"rust\":\"$rust_up\"},\"php_workers\":$SPIKE_PHP_WORKERS}" | tee "$ROOT/startup.json"
[[ $php_up =~ ^[0-9]+$ && $rust_up =~ ^[0-9]+$ ]] || { echo "ABORT: a server did not start"; tail -n 20 "$ROOT/php.log" "$ROOT/rust.log"; exit 2; }
for p in "$PP" "$RP"; do ss -ltnp 2>/dev/null | grep "pid=$p," | awk '{print "  listening:", $4}'; done

python3 "$HERE/http/probe.py" "$SPIKE_PHP_PORT" "$SPIKE_HTTP_PORT" "$ROOT" "$TIMED"; rc=$?
echo "{\"after_load\":{\"php\":$(python3 "$BASE/bin/pss.py" --once "$PP"),\"rust\":$(python3 "$BASE/bin/pss.py" --once "$RP")}}" | tee "$ROOT/memory.json"
echo "  PHP read log rows written by RecordCommandActivity during the probe: $(sqlite3 "$ROOT/php.sqlite" "select count(*) from activity_log where id > 3"), Rust: $(sqlite3 "$ROOT/rust.sqlite" "select count(*) from activity_log where id > 3")"
exit $rc
