#!/usr/bin/env bash
# Same workload as ../gateway-rust-queue/bin/bench.sh, on the laravel-rust native queue: N alerts dispatched by PHP
# through the after-commit producer (timed on its own), then worked by `queue:work --concurrency W --stop-when-empty`.
#   bin/bench.sh [jobs=500] [workers=3]
N=${1:-500}; WORKERS=${2:-3}
PORT=16395 HOOK_PORT=18230 RUN_NAME=native-bench
. "$(dirname "$0")/common.sh"
export SPIKE_NATIVE_DB=$ROOT/native.sqlite
sqlite3 "$SPIKE_NATIVE_DB" "create table rust_failed_jobs (id integer primary key autoincrement not null, job_id varchar(36) not null unique,
  connection varchar not null, queue varchar not null, payload text not null, error text not null, failed_at datetime not null);"
hook

echo "== producer: $N PHP transactions, each running alert:dispatch after commit"
s=$(date +%s%N)
php "$BASE/php/harness.php" native-dispatch "$N" >"$ROOT/dispatch.log" 2>&1 || { echo "ABORT: dispatch"; cat "$ROOT/dispatch.log"; exit 2; }
total=$(( ($(date +%s%N) - s) / 1000000 ))
check "producer calls" "$(lines "$SPIKE_PRODUCER_LOG")" "$N"
check "producer failures" "$(jq -s 'map(select(.exit != 0)) | length' "$SPIKE_PRODUCER_LOG")" 0
check "queued" "$(r llen "$Q")" "$N"
echo "{\"producer\":{\"jobs\":$N,\"php_total_ms\":$total,\"per_call_ms\":$(jq -s 'map(.ms) | sort | {median: .[length/2|floor], p95: .[(length*0.95)|floor], max: max, sum: (add|floor)}' "$SPIKE_PRODUCER_LOG")}}" | tee -a "$ROOT/results.jsonl"

echo "== worker: queue:work --concurrency $WORKERS --stop-when-empty"
s=$(date +%s%N)
/usr/bin/time -f '{"wall_s":%e,"user_s":%U,"sys_s":%S,"max_rss_kib_one_proc":%M}' -o "$ROOT/worker.time" \
    "$B" queue:work --concurrency "$WORKERS" --stop-when-empty >"$ROOT/worker.log" 2>&1 &
root=$!
python3 "$BASE/bin/pss.py" "$root" "$ROOT/worker.pss" 0.02 & sampler=$!
wait "$root"; wait "$sampler"
ms=$(( ($(date +%s%N) - s) / 1000000 ))
check "succeeded" "$(q "select count(*) from activity_log where status='succeeded'")" "$N"
check "deliveries" "$(lines "$ROOT/hook.log")" "$N"
check "signatures" "$(jq -r .sig_ok "$ROOT/hook.log" | sort -u)" true
span=$(jq -s 'map(.at) | ((max - min) * 1000 | floor)' "$ROOT/hook.log")
echo "{\"run\":\"laravel-rust\",\"jobs\":$N,\"workers\":$WORKERS,\"start_to_exit_ms\":$ms,\"first_to_last_webhook_ms\":$span,\"time\":$(cat "$ROOT/worker.time"),\"tree\":$(cat "$ROOT/worker.pss")}" | tee -a "$ROOT/results.jsonl"

echo "== idle worker, 8 s after start"
"$B" queue:work --concurrency "$WORKERS" >"$ROOT/idle.log" 2>&1 & root=$!
sleep 8; echo "{\"idle\":\"laravel-rust\",\"at_8s_before_stop\":$(python3 "$BASE/bin/pss.py" --once "$root")}" | tee -a "$ROOT/results.jsonl"
kill -TERM "$root"; wait "$root"

echo "== result: $FAILS failed check(s)"
exit $((FAILS > 0))
