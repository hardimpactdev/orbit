#!/usr/bin/env bash
# Persistent producer: PHP's after-commit callback writes each alert to `alert:serve` over a private Unix socket instead
# of spawning `alert:dispatch`. Same payload, same queue, same worker. Compares enqueue cost with the spawn baseline.
#   bin/socket.sh [jobs=500] [workers=3]
N=${1:-500}; WORKERS=${2:-3}
PORT=16396 HOOK_PORT=18240 RUN_NAME=native-socket
. "$(dirname "$0")/common.sh"
export SPIKE_NATIVE_DB=$ROOT/native.sqlite
sqlite3 "$SPIKE_NATIVE_DB" "create table rust_failed_jobs (id integer primary key autoincrement not null, job_id varchar(36) not null unique,
  connection varchar not null, queue varchar not null, payload text not null, error text not null, failed_at datetime not null);"
mkdir -m 0700 "$ROOT/run"
export SPIKE_PRODUCER_SOCKET=$ROOT/run/alerts.sock
"$B" alert:serve --socket "$SPIKE_PRODUCER_SOCKET" >"$ROOT/serve.log" 2>&1 & SP=$!; CHILDREN+=("$SP")
for _ in $(seq 1 40); do [[ -S $SPIKE_PRODUCER_SOCKET ]] && break; sleep 0.1; done
check "socket mode" "$(stat -c %a "$SPIKE_PRODUCER_SOCKET")" 600
check "socket directory mode" "$(stat -c %a "$ROOT/run")" 700
check "socket owner" "$(stat -c %U "$SPIKE_PRODUCER_SOCKET")" "$(id -un)"
hook

echo "== rollback: nothing written to the socket, nothing queued, no webhook"
php "$BASE/php/harness.php" native-rollback >/dev/null
check "producer calls" "$(lines "$SPIKE_PRODUCER_LOG")" 0
check "queued" "$(r llen "$Q")/$(r hlen "$Q:payloads")" 0/0

echo "== commit, then $N committed alerts through the kept-open socket"
php "$BASE/php/harness.php" native-dispatch 1 >/dev/null
want=$(jq -r .request_id "$SPIKE_PRODUCER_LOG")
check "payload request_id" "$(r hvals "$Q:payloads" | jq -r .data.payload.request_id)" "$want"
: >"$SPIKE_PRODUCER_LOG"
s=$(date +%s%N)
php "$BASE/php/harness.php" native-dispatch "$N" >"$ROOT/dispatch.log" 2>&1 || { echo "ABORT: dispatch"; cat "$ROOT/dispatch.log"; exit 2; }
total=$(( ($(date +%s%N) - s) / 1000000 ))
check "producer calls" "$(lines "$SPIKE_PRODUCER_LOG")" "$N"
check "producer refusals" "$(jq -s 'map(select(.exit != 0)) | length' "$SPIKE_PRODUCER_LOG")" 0
check "queued" "$(r llen "$Q")" $((N + 1))
echo "{\"producer\":{\"mode\":\"socket\",\"jobs\":$N,\"php_total_ms\":$total,\"per_call_ms\":$(jq -s 'map(.ms) | sort | {median: .[length/2|floor], p95: .[(length*0.95)|floor], max: max, sum: (add*10|floor/10)}' "$SPIKE_PRODUCER_LOG")}}" | tee -a "$ROOT/results.jsonl"
echo "{\"serve_pss_after_batch\":$(python3 "$BASE/bin/pss.py" --once "$SP")}" | tee -a "$ROOT/results.jsonl"

echo "== the same native worker delivers all of them"
timeout 120 "$B" queue:work --concurrency "$WORKERS" --stop-when-empty >"$ROOT/worker.log" 2>&1; check "worker exit" $? 0
check "deliveries" "$(lines "$ROOT/hook.log")" $((N + 1))
check "first delivery request_id" "$(jq -r .request_id "$ROOT/hook.log" | grep -c "^$want$")" 1
check "signatures" "$(jq -r .sig_ok "$ROOT/hook.log" | sort -u)" true
check "duplicate request_ids" "$(jq -r .request_id "$ROOT/hook.log" | sort | uniq -d | wc -l)" 0
check "activity succeeded" "$(q "select count(*) from activity_log where status='succeeded'")" $((N + 1))

echo "== edge cases: collisions, bounded reads, shutdown with an idle client, cleanup of only our own socket"
C="python3 $HERE/bin/sockclient.py"
mkdir -m 0700 "$ROOT/edge"
echo keep >"$ROOT/edge/plain"
"$B" alert:serve --socket "$ROOT/edge/plain" >"$ROOT/edge-plain.log" 2>&1; rc=$?
check "serve on an existing ordinary file exits non-zero" "$([[ $rc -ne 0 ]] && echo yes)" yes
check "ordinary file untouched" "$(cat "$ROOT/edge/plain")" keep
"$B" alert:serve --socket "$ROOT/edge/live.sock" >"$ROOT/edge-live.log" 2>&1 & E1=$!; CHILDREN+=("$E1")
for _ in $(seq 1 40); do [[ -S $ROOT/edge/live.sock ]] && break; sleep 0.1; done
ino=$(stat -c %i "$ROOT/edge/live.sock")
"$B" alert:serve --socket "$ROOT/edge/live.sock" >"$ROOT/edge-second.log" 2>&1; rc=$?
check "second serve on a live socket exits non-zero" "$([[ $rc -ne 0 ]] && echo yes)" yes
check "live socket inode unchanged" "$(stat -c %i "$ROOT/edge/live.sock")" "$ino"
check "partial request line" "$($C "$ROOT/edge/live.sock" partial | cut -c1-40)" "err request line not complete within 5 s"
check "oversize request line" "$($C "$ROOT/edge/live.sock" oversize | cut -c1-35)" "err request line longer than 64 KiB"
check "live server still serving" "$(kill -0 "$E1" 2>/dev/null && echo yes)" yes
$C "$ROOT/edge/live.sock" idle 30 >"$ROOT/edge-idle.out" 2>&1 & IC=$!; CHILDREN+=("$IC"); sleep 0.5
s=$(date +%s%N); kill -TERM "$E1"; wait "$E1"; rc=$?; stop_ms=$(( ($(date +%s%N) - s) / 1000000 ))
check "SIGTERM with an idle connected client: exit" "$rc" 0
check "SIGTERM with an idle connected client: under 2 s" "$([[ $stop_ms -lt 2000 ]] && echo yes)" yes
echo "  stop took ${stop_ms} ms"
check "own socket removed on exit" "$([[ -e $ROOT/edge/live.sock ]] && echo present || echo gone)" gone
kill "$IC" 2>/dev/null
"$B" alert:serve --socket "$ROOT/edge/moved.sock" >"$ROOT/edge-moved.log" 2>&1 & E2=$!; CHILDREN+=("$E2")
for _ in $(seq 1 40); do [[ -S $ROOT/edge/moved.sock ]] && break; sleep 0.1; done
mv "$ROOT/edge/moved.sock" "$ROOT/edge/aside.sock"; echo replacement >"$ROOT/edge/moved.sock"
kill -TERM "$E2"; wait "$E2"
check "a path replaced while serving is left alone" "$(cat "$ROOT/edge/moved.sock")" replacement

kill -TERM "$SP"; wait "$SP"; check "serve exit on SIGTERM" $? 0
check "socket removed" "$([[ -e $SPIKE_PRODUCER_SOCKET ]] && echo present || echo gone)" gone
echo "== result: $FAILS failed assertion(s)"
exit $((FAILS > 0))
