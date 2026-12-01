#!/usr/bin/env bash
# Same-workload comparison of the PHP worker (horizon:work, the binary Horizon runs) and the Rust worker on one
# spike-owned Valkey and SQLite file. Prints JSON lines; exits non-zero on a failed check.
#   bin/bench.sh [jobs=500] [workers=3]
set -uo pipefail
cd "$(dirname "$0")/.."
N=${1:-500}; WORKERS=${2:-3}
mkdir -p /tmp/spike; ROOT=$(mktemp -d /tmp/spike/bench.XXXXXX); chmod 700 "$ROOT"
export SPIKE_REDIS_PORT=16391 DB_DATABASE=$ROOT/gateway.sqlite ORBIT_RELEASE_ALERT_WEBHOOK_URL=http://127.0.0.1:18190/hook
. bin/env.sh
W=$PWD/target/release/gateway-rust-worker
FAILS=0; CHILDREN=()
r() { valkey-cli -p "$SPIKE_REDIS_PORT" -n 1 "$@"; }
q() { sqlite3 "$DB_DATABASE" "$1"; }
check() { if [[ "$2" == "$3" ]]; then echo "  ok   $1 = $2"; else echo "  FAIL $1 = $2 (expected $3)"; FAILS=$((FAILS + 1)); fi; }
cleanup() { for p in "${CHILDREN[@]}"; do kill "$p" 2>/dev/null; done; wait 2>/dev/null; }
trap cleanup EXIT

valkey-server --port "$SPIKE_REDIS_PORT" --bind 127.0.0.1 --dir "$ROOT" --appendonly yes --appendfsync everysec --save '' \
    --maxmemory-policy noeviction >"$ROOT/valkey.log" 2>&1 &
VK=$!; CHILDREN+=("$VK")
for _ in $(seq 1 40); do pid=$(r info server 2>/dev/null | tr -d '\r' | sed -n 's/^process_id://p'); [[ -n $pid ]] && break; sleep 0.25; done
[[ ${pid:-} == "$VK" ]] || { echo "ABORT: port $SPIKE_REDIS_PORT is not our valkey ($VK)"; exit 2; }
python3 bin/webhook.py 18190 spike-secret "$ROOT/hook.log" >"$ROOT/hook.out" 2>&1 & CHILDREN+=($!)
(cd "$GATEWAY" && php artisan migrate --force -q) || exit 2
php php/harness.php setup >/dev/null || exit 2
[[ $(php php/harness.php endpoint) == "127.0.0.1:$SPIKE_REDIS_PORT/1" ]] || { echo "ABORT: PHP endpoint"; exit 2; }
echo "== evidence in $ROOT; valkey $VK on $SPIKE_REDIS_PORT (appendonly yes, everysec)"

echo "== differential: one payload, worked once by PHP (queue tasks) and once by Rust (queue rust-tasks)"
php php/harness.php dispatch 1 tasks >/dev/null
raw=$(r lindex orbit-gateway:queues:tasks 0)
r rpush orbit-gateway:queues:rust-tasks "$raw" >/dev/null; r rpush orbit-gateway:queues:rust-tasks:notify 1 >/dev/null
(cd "$GATEWAY" && php artisan horizon:work gateway --queue=tasks --stop-when-empty --tries=1 >"$ROOT/diff-php.log" 2>&1)
SPIKE_WORKERS=1 SPIKE_STOP_WHEN_EMPTY=1 SPIKE_BLOCK_FOR=0 "$W" >"$ROOT/diff-rust.log" 2>&1
check "activity rows" "$(q "select count(*) from activity_log")" 2
check "distinct properties bytes" "$(q "select count(distinct properties) from activity_log")" 1
check "same status/error/log_name/description/command/request_id" "$(q "select count(distinct status||coalesce(error_code,'')||log_name||description||command||request_id) from activity_log")" 1
check "succeeded rows" "$(q "select count(*) from activity_log where status='succeeded'")" 2
check "webhook deliveries" "$(wc -l <"$ROOT/hook.log")" 2
if [[ $(wc -l <"$ROOT/hook.log") -eq 2 ]]; then
    check "distinct webhook body sha256" "$(jq -r .body_sha "$ROOT/hook.log" | sort -u | wc -l)" 1
    check "signatures ok" "$(jq -r .sig_ok "$ROOT/hook.log" | sort -u)" true
fi
# Genuine differences are reported, not hidden.
echo "  parity: user-agent php=$(jq -r .ua "$ROOT/hook.log" | sed -n 1p) rust=$(jq -r .ua "$ROOT/hook.log" | sed -n 2p)"
echo "  parity: timestamps $(q "select group_concat(created_at||'/'||updated_at, ' vs ') from activity_log")"

run() { # name queue command...
    local name=$1 queue=$2; shift 2
    q "delete from activity_log"; : >"$ROOT/hook.log"
    php php/harness.php dispatch "$N" "$queue" >/dev/null
    check "$name waiting before start" "$(r llen orbit-gateway:queues:$queue)" "$N"
    local s; s=$(date +%s%N)
    /usr/bin/time -f '{"wall_s":%e,"user_s":%U,"sys_s":%S,"max_rss_kib_one_proc":%M}' -o "$ROOT/$name.time" "$@" >"$ROOT/$name.log" 2>&1 &
    local root=$!
    python3 bin/pss.py "$root" "$ROOT/$name.pss" 0.02 &
    local sampler=$!
    wait "$root"; wait "$sampler"
    local ms=$(( ($(date +%s%N) - s) / 1000000 ))
    check "$name succeeded" "$(q "select count(*) from activity_log where status='succeeded'")" "$N"
    check "$name deliveries" "$(wc -l <"$ROOT/hook.log")" "$N"
    # Processing speed on this batch: first to last successful webhook, independent of worker boot and drain.
    local span; span=$(jq -s 'map(.at) | ((max - min) * 1000 | floor)' "$ROOT/hook.log")
    echo "{\"run\":\"$name\",\"jobs\":$N,\"workers\":$WORKERS,\"start_to_exit_ms\":$ms,\"first_to_last_webhook_ms\":$span,\"time\":$(cat "$ROOT/$name.time"),\"tree\":$(cat "$ROOT/$name.pss")}" | tee -a "$ROOT/results.jsonl"
}

php_workers() {
    cd "$GATEWAY" || exit 1
    for _ in $(seq 1 "$WORKERS"); do php artisan horizon:work gateway --queue=tasks --stop-when-empty --tries=1 --memory=256 --timeout=1700 & done
    wait
}
export -f php_workers; export WORKERS GATEWAY
echo "== loaded: $N jobs, $WORKERS workers. PHP: horizon:work --stop-when-empty (connection block_for=5, so each worker waits 5 s on an empty queue before exiting; --sleep 3 unused with BLPOP). Rust: SPIKE_BLOCK_FOR=0, exits at once when empty"
run php tasks bash -c php_workers
run rust rust-tasks env SPIKE_WORKERS="$WORKERS" SPIKE_STOP_WHEN_EMPTY=1 SPIKE_BLOCK_FOR=0 "$W"

echo "== optional idle topology (separate from the loaded run): full Horizon (6 queues, 5 supervisors, 11 workers) vs one Rust worker process with 3 loops"
idle() { # name command...
    local name=$1; shift
    "$@" >"$ROOT/idle-$name.log" 2>&1 &
    local root=$!
    python3 bin/pss.py "$root" "$ROOT/idle-$name.pss" 0.5 &
    local sampler=$!
    sleep 8; local at8; at8=$(python3 bin/pss.py --once "$root")
    kill -TERM "$root"; wait "$root" 2>/dev/null; wait "$sampler"
    echo "{\"idle\":\"$name\",\"at_8s_before_stop\":$at8,\"tree\":$(cat "$ROOT/idle-$name.pss")}" | tee -a "$ROOT/results.jsonl"
}
idle horizon bash -c 'cd "$GATEWAY" && exec php artisan horizon'
idle rust env SPIKE_WORKERS=3 "$W"

echo "== result: $FAILS failed check(s)"
exit $((FAILS > 0))
