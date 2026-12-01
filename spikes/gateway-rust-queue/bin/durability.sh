#!/usr/bin/env bash
# Durability scenarios for the Rust worker on the Gateway's Laravel Redis queue, against a spike-owned Valkey
# (own port, data directory and PID) and a dedicated SQLite file. The system Valkey is never touched.
# Exits non-zero when any assertion fails. Run from anywhere: bin/durability.sh
set -uo pipefail
cd "$(dirname "$0")/.."
mkdir -p /tmp/spike; ROOT=$(mktemp -d /tmp/spike/dur.XXXXXX)
export SPIKE_REDIS_PORT=16390 DB_DATABASE=$ROOT/gateway.sqlite
. bin/env.sh
W=$PWD/target/release/gateway-rust-worker
Q=rust-tasks; K=orbit-gateway:queues:$Q
FAILS=0; VK=""; CHILDREN=()

r() { valkey-cli -p "$SPIKE_REDIS_PORT" -n 1 "$@"; }
check() { if [[ "$2" == "$3" ]]; then echo "  ok   $1 = $2"; else echo "  FAIL $1 = $2 (expected $3)"; FAILS=$((FAILS + 1)); fi; }
q() { sqlite3 "$DB_DATABASE" "$1"; }
start_valkey() {
    valkey-server --port "$SPIKE_REDIS_PORT" --bind 127.0.0.1 --dir "$ROOT/valkey" --appendonly yes --appendfsync everysec \
        --save '' --maxmemory-policy noeviction --daemonize no >>"$ROOT/valkey.log" 2>&1 &
    VK=$!
    for _ in $(seq 1 40); do
        kill -0 "$VK" 2>/dev/null || { echo "ABORT: spike valkey $VK exited"; exit 2; }
        pid=$(r info server 2>/dev/null | tr -d '\r' | sed -n 's/^process_id://p')
        if [[ -n $pid ]]; then
            [[ $pid == "$VK" ]] || { echo "ABORT: port $SPIKE_REDIS_PORT answers as pid $pid, not our child $VK"; exit 2; }
            return
        fi
        sleep 0.25
    done
    echo "ABORT: valkey did not start"; exit 2
}
hook() { # port [args]: sets H to the webhook's PID
    python3 bin/webhook.py "$1" spike-secret "$ROOT/hook-$1.log" "${@:2}" >>"$ROOT/hook.out" 2>&1 &
    H=$!; CHILDREN+=("$H"); sleep 0.4
}
deliveries() { [[ -f "$ROOT/hook-$1.log" ]] && wc -l <"$ROOT/hook-$1.log" || echo 0; }
cleanup() { for p in "${CHILDREN[@]}"; do kill "$p" 2>/dev/null; done; [[ -n $VK ]] && kill "$VK" 2>/dev/null; wait 2>/dev/null; }
trap cleanup EXIT

mkdir -p "$ROOT/valkey"; chmod 700 "$ROOT"; echo "== evidence in $ROOT"
start_valkey
(cd "$GATEWAY" && php artisan migrate --force -q) || { echo "ABORT: migrate failed"; exit 2; }
php php/harness.php setup >/dev/null || { echo "ABORT: setup failed"; exit 2; }
echo "== setup: spike Valkey pid $VK, persistence: $(r config get appendonly | tr '\n' ' ')$(r config get appendfsync | tr '\n' ' ')$(r config get save | tr '\n' ' ')"
check "PHP queue endpoint" "$(php php/harness.php endpoint)" "127.0.0.1:$SPIKE_REDIS_PORT/1"
check "Rust queue endpoint" "$SPIKE_REDIS_URL" "redis://127.0.0.1:$SPIKE_REDIS_PORT/1"
check "SQLite file" "$DB_DATABASE" "$ROOT/gateway.sqlite"
[[ $FAILS -eq 0 ]] || { echo "ABORT: endpoints not isolated"; exit 2; }

echo "== 0. a rolled-back PHP transaction enqueues nothing (after_commit)"
php php/harness.php rollback $Q >/dev/null
check "waiting jobs" "$(r llen $K)" 0

echo "== 1. SIGKILL mid-job, then a restart: the reservation expires, attempt 2 exceeds tries=1, no second webhook"
hook 18181 --delay 4
php php/harness.php dispatch 1 $Q >/dev/null
ORBIT_RELEASE_ALERT_WEBHOOK_URL=http://127.0.0.1:18181/hook SPIKE_RETRY_AFTER=3 SPIKE_WORKERS=1 "$W" >"$ROOT/w1.log" 2>&1 &
WP=$!; sleep 1; kill -9 "$WP"; wait "$WP" 2>/dev/null
check "reserved after SIGKILL" "$(r zcard $K:reserved)" 1
check "activity after SIGKILL" "$(q "select group_concat(status) from activity_log")" running
sleep 3
SPIKE_RETRY_AFTER=3 SPIKE_WORKERS=1 SPIKE_STOP_WHEN_EMPTY=1 SPIKE_BLOCK_FOR=0 "$W" >"$ROOT/w1b.log" 2>&1
check "reserved after restart" "$(r zcard $K:reserved)" 0
check "failed_jobs exception" "$(q "select substr(exception,1,instr(exception,':')-1) from failed_jobs")" 'Illuminate\Queue\MaxAttemptsExceededException'
sleep 3.5
check "webhook deliveries" "$(deliveries 18181)" 1

echo "== 2. PHP's queue:retry re-queues the job Rust failed; Rust completes it"
hook 18182
(cd "$GATEWAY" && php artisan queue:retry all >"$ROOT/retry.log" 2>&1)
check "failed_jobs after queue:retry" "$(q "select count(*) from failed_jobs")" 0
check "attempts reset by PHP" "$(r lindex $K 0 | jq .attempts)" 0
ORBIT_RELEASE_ALERT_WEBHOOK_URL=http://127.0.0.1:18182/hook SPIKE_WORKERS=1 SPIKE_STOP_WHEN_EMPTY=1 SPIKE_BLOCK_FOR=0 "$W" >"$ROOT/w2.log" 2>&1
check "activity statuses" "$(q "select group_concat(status) from activity_log order by id")" running,succeeded
check "webhook deliveries" "$(deliveries 18182)" 1

echo "== 3. SIGTERM mid-job: the job in hand finishes and is acked, the next one stays queued"
q "delete from activity_log"; hook 18183 --delay 2
php php/harness.php dispatch 2 $Q >/dev/null
ORBIT_RELEASE_ALERT_WEBHOOK_URL=http://127.0.0.1:18183/hook SPIKE_WORKERS=1 "$W" >"$ROOT/w3.log" 2>&1 &
WP=$!; sleep 0.7; kill -TERM "$WP"; wait "$WP"; check "worker exit" $? 0
check "reserved" "$(r zcard $K:reserved)" 0
check "waiting" "$(r llen $K)" 1
check "activity" "$(q "select group_concat(status) from activity_log")" succeeded
r del $K $K:notify >/dev/null

echo "== 4. Valkey SIGKILL and restart from its AOF, with jobs waiting and a worker blocked in BLPOP"
q "delete from activity_log"; hook 18184
php php/harness.php dispatch 5 $Q >/dev/null
sleep 1.5   # appendfsync everysec
kill -9 "$VK"; wait "$VK" 2>/dev/null; start_valkey
check "jobs after broker crash" "$(r llen $K)" 5
ORBIT_RELEASE_ALERT_WEBHOOK_URL=http://127.0.0.1:18184/hook SPIKE_WORKERS=2 "$W" >"$ROOT/w4.log" 2>&1 &
WP=$!; sleep 1
kill "$VK"; wait "$VK" 2>/dev/null
php php/harness.php dispatch 1 $Q >"$ROOT/dispatch-down.log" 2>&1; rc=$?
check "PHP dispatch while broker down fails" "$([[ $rc -ne 0 ]] && echo yes)" yes
check "PHP error" "$(grep -o 'Connection refused' "$ROOT/dispatch-down.log" | head -1)" "Connection refused"
sleep 2; start_valkey
php php/harness.php dispatch 3 $Q >/dev/null; sleep 3
kill -TERM "$WP"; wait "$WP"
check "worker DONE lines" "$(grep -c DONE "$ROOT/w4.log")" 8
check "worker reconnect logged" "$(grep -cm1 -E 'reconnecting|unavailable' "$ROOT/w4.log")" 1
check "activity succeeded" "$(q "select count(*) from activity_log where status='succeeded'")" 8
check "webhook deliveries" "$(deliveries 18184)" 8
check "duplicate request_ids" "$(jq -r .request_id "$ROOT/hook-18184.log" | sort | uniq -d | wc -l)" 0
check "signatures verified" "$(jq -r .sig_ok "$ROOT/hook-18184.log" | sort -u)" true

echo "== result: $FAILS failed assertion(s)"
exit $((FAILS > 0))
