#!/usr/bin/env bash
# An opt-in transactional outbox for the overdue alert only (SPIKE_ALERT_OUTBOX=1 on top of the opt-in adapter), on a
# fresh private setup. raise() captures the alert's payload and origin id in spike_alert_outbox inside the business
# transaction; a bounded relay (harness `outbox-relay`, one fixture lock) sends pending rows to the native producer.
# Controls: the direct adapter send and the ordinary PHP connection, in the same setup.
#   bin/outbox.sh
export SPIKE_REDIS_PORT=16400
PORT=16400 HOOK_PORT=18270 RUN_NAME=outbox
export SPIKE_PHP_PORT=18410 SPIKE_HTTP_PORT=18411 SPIKE_HTTP_HOST=127.0.0.1 SPIKE_PHP_WORKERS=2
for port in $SPIKE_PHP_PORT $SPIKE_HTTP_PORT; do
    (exec 3<>/dev/tcp/127.0.0.1/$port) 2>/dev/null && { echo "ABORT: port $port already in use"; exit 2; }
done
export APP_KEY="base64:$(head -c 32 /dev/urandom | base64 -w0)"
. "$(dirname "$0")/common.sh"
export CACHE_STORE=file LARAVEL_STORAGE_PATH=$ROOT/php-storage SPIKE_BLOCK_FOR=5
mkdir -p "$LARAVEL_STORAGE_PATH"/{framework/cache/data,framework/views,framework/sessions,logs,app}
export SPIKE_NATIVE_DB=$ROOT/native.sqlite SPIKE_HARNESS=$BASE/php/harness.php SPIKE_COMMIT_LOG=$ROOT/commits.log
export SPIKE_OUTBOX_LOCK=$ROOT/outbox.lock
cat "$HERE/http/fixtures.sql" "$HERE/http/operation-fixtures.sql" | sqlite3 "$DB_DATABASE" || { echo "ABORT: fixtures"; exit 2; }
sqlite3 "$DB_DATABASE" "create table cache (key varchar not null primary key, value text not null, expiration datetime not null);
  create table spike_commit_markers (marker varchar not null primary key, created_at real not null);
  create table spike_alert_outbox (request_id varchar not null primary key, payload text not null, status varchar not null,
    attempts integer not null, last_error text, created_at real not null, sent_at real);"
sqlite3 "$SPIKE_NATIVE_DB" "create table rust_failed_jobs (id integer primary key autoincrement not null, job_id varchar(36) not null unique,
  connection varchar not null, queue varchar not null, payload text not null, error text not null, failed_at datetime not null);"
php "$BASE/php/harness.php" setup >/dev/null || { echo "ABORT: PHP queue setup"; exit 2; }
hook
mkdir -m 0700 "$ROOT/run"; export SPIKE_PRODUCER_SOCKET=$ROOT/run/alerts.sock
SOCKET=$SPIKE_PRODUCER_SOCKET
start_serve() {
    "$B" alert:serve --socket "$SOCKET" >>"$ROOT/serve.log" 2>&1 & SP=$!; CHILDREN+=("$SP")
    for _ in $(seq 1 100); do [[ -S $SOCKET ]] && break; sleep 0.05; done
    [[ $(ps -o args= -p "$SP") == *"alert:serve --socket $SOCKET"* ]]
}
stop_serve() { [[ $(ps -o args= -p "$SP") == *"alert:serve --socket $SOCKET"* ]] || { echo "ABORT: $SP is not this fixture's producer"; exit 2; }
    kill -TERM "$SP"; wait "$SP" 2>/dev/null; [[ ! -e $SOCKET ]]; }
start_workers() {
    "$B" queue:work >>"$ROOT/native-worker.log" 2>&1 & NW=$!; CHILDREN+=("$NW")
    (cd "$GATEWAY" && exec php artisan horizon:work gateway --queue=tasks --tries=1 --sleep=3) >>"$ROOT/php-worker.log" 2>&1 & PW=$!; CHILDREN+=("$PW")
}
stop_workers() { # only this fixture's two workers, by pid and command line
    [[ $(ps -o args= -p "$NW") == *"$B queue:work"* && $(ps -o args= -p "$PW") == *"horizon:work gateway"* ]] || { echo "ABORT: workers not this fixture's"; exit 2; }
    kill -TERM "$NW" "$PW"; wait "$NW" "$PW" 2>/dev/null; true
}
start_serve || { echo "ABORT: alert:serve"; exit 2; }
start_workers
FRANKEN=$(dirname "$(readlink -f "$(command -v php)")")/frankenphp
"$FRANKEN" run --config "$HERE/http/Caddyfile" --adapter caddyfile >"$ROOT/php-web.log" 2>&1 & CHILDREN+=($!)
"$B" serve >"$ROOT/rust-web.log" 2>&1 & CHILDREN+=($!)
for port in $SPIKE_PHP_PORT $SPIKE_HTTP_PORT; do
    for _ in $(seq 1 300); do (exec 3<>/dev/tcp/127.0.0.1/$port) 2>/dev/null && break; sleep 0.05; done
done
sleep 2

H="$BASE/php/harness.php"
deliveries() { jq -s --arg r "$1" '[.[] | select(.request_id == $r)] | length' "$ROOT/hook.log"; }
signed() { jq -s --arg r "$1" '[.[] | select(.request_id == $r and .sig_ok and .served == 200)] | length' "$ROOT/hook.log"; }
wait_deliveries() { for _ in $(seq 1 150); do [[ $(deliveries "$1") -ge $2 ]] && break; sleep 0.1; done; sleep 1; }   # bounded
row() { q "select coalesce((select status || ':' || attempts from spike_alert_outbox where request_id = '$1'), 'none')"; }
pending() { q "select count(*) from spike_alert_outbox where status = 'pending'"; }
relay() { php "$H" outbox-relay "${1:-10}" "${2:-5}"; }
mcp_attempts() { # port origin -> "isError:count" from MCP activity-list, requiring HTTP 200
    local code; code=$(curl -s -o "$ROOT/mcp.json" -w '%{http_code}' --interface 127.0.10.2 -H 'Content-Type: application/json' \
        -d "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/call\",\"params\":{\"name\":\"activity-list\",\"arguments\":{\"request_id\":\"$2\"}}}" "http://127.0.0.1:$1/mcp")
    echo "$code:$(jq -r '"\(.result.isError):\(.result.content[0].text | fromjson | .data | length)"' "$ROOT/mcp.json")"
}
outbox_on() { export SPIKE_RUST_ALERTS_SOCKET=$SOCKET SPIKE_ALERT_OUTBOX=1; }
echo "== evidence in $ROOT"

echo "== controls (same setup): the direct adapter send and the ordinary PHP connection, no outbox row"
export SPIKE_RUST_ALERTS_SOCKET=$SOCKET; unset SPIKE_ALERT_OUTBOX
CONTROLS=()
r=$(php "$H" raise-observed 10 | jq -r .request_id); wait_deliveries "$r" 1; CONTROLS+=("$r")
check "direct adapter: one signed delivery, no outbox row" "$(signed "$r"):$(row "$r")" "1:none"
unset SPIKE_RUST_ALERTS_SOCKET
r=$(php "$H" raise-observed 10 | jq -r .request_id); wait_deliveries "$r" 1; CONTROLS+=("$r")
check "ordinary PHP connection: one signed delivery, no outbox row" "$(signed "$r"):$(row "$r")" "1:none"

echo "== outbox, producer down"
outbox_on
stop_serve; check "this fixture's producer stopped" $? 0
before=$(q "select count(*) from spike_alert_outbox")
rolled=$(php "$H" raise-rollback 10 | awk '{print $3}')
check "rollback: no outbox row (the adapter saw the push $rolled inside the transaction)" "$(q "select count(*) from spike_alert_outbox"):$(row "$rolled")" "$before:none"
out=$(php "$H" raise-observed 10); rc=$?
ORIGIN=$(jq -r .request_id <<<"$out"); MARKER=$(jq -r .marker <<<"$out")
check "commit with the producer down succeeds for the caller (nothing is sent at commit)" "$rc:$(jq -r .error <<<"$out")" "0:null"
check "the marker and the pending outbox row committed together" "$(q "select count(*) from spike_commit_markers where marker = '$MARKER'"):$(row "$ORIGIN")" "1:pending:0"
check "the row holds raise()'s own payload for that origin" \
    "$(q "select json_extract(payload, '$.request_id') || ':' || json_extract(payload, '$.operation_id') || ':' || json_extract(payload, '$.event') from spike_alert_outbox where request_id = '$ORIGIN'")" \
    "$ORIGIN:10:operation.overdue"
stop_workers; start_workers; sleep 2
check "after restarting the queue workers (the committing process had already exited), the row is still pending" "$(row "$ORIGIN")" "pending:0"
counts=$(relay 10 2)
check "a bounded drain with the producer down: definitely unsent, the row stays pending" \
    "$(jq -c '{ok, unsent, ambiguous}' <<<"$counts"):$(row "$ORIGIN"):$(deliveries "$ORIGIN")" '{"ok":0,"unsent":1,"ambiguous":0}:pending:1:0'

echo "== recovery: the producer back, a bounded drain"
start_serve; check "this fixture's producer restarted" $? 0
counts=$(relay 10 5)
check "the drain sends the row: ok, marked sent" "$(jq -c '{ok, unsent, ambiguous}' <<<"$counts"):$(row "$ORIGIN")" '{"ok":1,"unsent":0,"ambiguous":0}:sent:2'
wait_deliveries "$ORIGIN" 1
check "the native job ran: one signed delivery for that same origin" "$(signed "$ORIGIN")" 1
for port in $SPIKE_PHP_PORT $SPIKE_HTTP_PORT; do
    check "MCP activity-list on :$port finds one attempt for the origin" "$(mcp_attempts "$port" "$ORIGIN")" "200:false:1"
done
check "the attempt names Operation 10" "$(q "select json_extract(properties, '$.operation_id') || ':' || status from activity_log where request_id = '$ORIGIN' and command = 'operation:overdue-alert'")" "10:succeeded"
counts=$(relay 10 3); sleep 2
check "a second drain finds nothing pending and sends nothing" "$(jq -c '{ok, unsent, ambiguous}' <<<"$counts"):$(pending):$(deliveries "$ORIGIN")" '{"ok":0,"unsent":0,"ambiguous":0}:0:1'

echo "== overlapping drains are serialized by the outbox lock"
O2=$(php "$H" raise-observed 10 | jq -r .request_id)
relay 10 5 >"$ROOT/relay-a.json" & A=$!; relay 10 5 >"$ROOT/relay-b.json" & Bp=$!; wait "$A" "$Bp"
wait_deliveries "$O2" 1
check "two concurrent drains send it once in total" "$(( $(jq .ok "$ROOT/relay-a.json") + $(jq .ok "$ROOT/relay-b.json") )):$(row "$O2"):$(deliveries "$O2")" "1:sent:1:1"

echo "== lost acknowledgement: the line is written, no reply comes back"
mkdir -m 0700 "$ROOT/run2"; FAKE=$ROOT/run2/fake.sock
python3 "$HERE/http/fake_producer.py" "$FAKE" "$ROOT/fake.log" & FP=$!; CHILDREN+=("$FP")
for _ in $(seq 1 50); do [[ -S $FAKE ]] && break; sleep 0.05; done
O3=$(php "$H" raise-observed 10 | jq -r .request_id)
counts=$(SPIKE_PRODUCER_SOCKET=$FAKE relay 10 8)
check "classified ambiguous and parked, not pending" "$(jq -c '{ok, unsent, ambiguous}' <<<"$counts"):$(row "$O3")" '{"ok":0,"unsent":0,"ambiguous":1}:ambiguous:1'
check "the fake producer did receive the complete line" "$(jq -s --arg r "$O3" '[.[] | select(.request_id == $r)] | length' "$ROOT/fake.log")" 1
counts=$(relay 10 3); sleep 2
check "the next drain (real producer) does not resend it; it awaits an operator" "$(jq .ok <<<"$counts"):$(row "$O3"):$(deliveries "$O3")" "0:ambiguous:1:0"

echo "== the duplicate window: a relay that dies after the ack and before marking the row"
O4=$(php "$H" raise-observed 10 | jq -r .request_id)
SPIKE_OUTBOX_CRASH_AFTER_ACK=1 relay 10 5 >/dev/null; rc=$?
wait_deliveries "$O4" 1
check "the relay exited after an ok (3), the row is still pending, the alert was delivered" "$rc:$(row "$O4"):$(deliveries "$O4")" "3:pending:0:1"
relay 10 5 >/dev/null; wait_deliveries "$O4" 2
check "the next drain sends it again: two deliveries for one origin" "$(row "$O4"):$(signed "$O4")" "sent:1:2"
check "and MCP shows two attempts for that origin" "$(mcp_attempts "$SPIKE_HTTP_PORT" "$O4")" "200:false:2"

echo "== relay limits are validated at entry"
for args in "0 5" "10 0" "10 -1" "10 nan" "10 inf" "abc 5"; do
    php "$H" outbox-relay $args >/dev/null 2>"$ROOT/relay-invalid.err"; rc=$?
    check "outbox-relay $args is refused" "$rc:$(grep -c 'InvalidArgumentException' "$ROOT/relay-invalid.err")" "1:1"
done

echo "== outbox timing, with its relay cadence (separate from the direct-adapter and PHP references in bin/raise.sh)"
stamp() { date +%s.%N; }
( while :; do php "$H" outbox-relay 10 1 >/dev/null 2>&1; sleep 0.2; done ) & RL=$!; CHILDREN+=("$RL")
samples=()
for i in $(seq 1 20); do
    out=$(php "$H" raise-observed 10); o=$(jq -r .request_id <<<"$out"); c=$(jq -r .committed_at <<<"$out")
    for _ in $(seq 1 200); do [[ $(deliveries "$o") -ge 1 ]] && break; sleep 0.02; done
    at=$(jq -s --arg r "$o" '[.[] | select(.request_id == $r)][0].at // empty' "$ROOT/hook.log")
    [[ -n $at ]] && samples+=("$(python3 -c "print(round(($at - $c) * 1000, 1))")")
done
kill "$RL" 2>/dev/null; wait "$RL" 2>/dev/null
check "outbox timing: all 20 committed alerts delivered by the relay loop" "${#samples[@]}" 20
# Median: the middle sample, or the mean of the two middle samples for an even count. p95: nearest rank, the
# ceil(0.95 n)-th sorted sample (the 19th of 20).
echo "  outbox (relay loop: one PHP drain process, then 0.2 s sleep, repeated): commit → signed delivery $(printf '%s\n' "${samples[@]}" | sort -n | awk '{a[NR]=$1} END {m = NR % 2 ? a[(NR+1)/2] : (a[NR/2] + a[NR/2+1]) / 2; r = int(0.95 * NR); if (r < 0.95 * NR) r++; printf "median %.1f ms, p95 (nearest rank, %d of %d) %s ms, max %s ms", m, r, NR, a[r], a[NR]}')"

echo "== reconciliation"
check "every outbox row is settled: sent, or parked ambiguous" "$(q "select group_concat(status || '=' || n, ',') from (select status, count(*) n from spike_alert_outbox group by status order by status)")" "ambiguous=1,sent=23"
known=$(q "select group_concat('\"' || request_id || '\"') from spike_alert_outbox")
check "receiver requests, all counted: 2 controls + 22 outbox origins once + the duplicate-window origin twice" "$(jq -s 'length' "$ROOT/hook.log")" 26
check "every receiver request carried a valid signature and was answered 200" "$(jq -s '[.[] | select(.sig_ok != true or .served != 200)] | length' "$ROOT/hook.log")" 0
check "no receiver request for an origin outside the controls and the outbox" \
    "$(jq -s --argjson k "[$known]" --argjson c "$(printf '%s\n' "${CONTROLS[@]}" | jq -R . | jq -s .)" '[.[] | select((.request_id as $r | ($k + $c) | index($r)) | not)] | length' "$ROOT/hook.log")" 0
check "every sent row's origin has exactly one signed delivery, except the duplicate-window one (two)" \
    "$(for o in $(q "select request_id from spike_alert_outbox where status = 'sent'"); do signed "$o"; done | sort | uniq -c | awk '{printf "%s×%s ", $1, $2}')" "22×1 1×2 "
check "nothing queued on either queue" "$(( $(valkey-cli -p "$PORT" -n 1 llen orbit-gateway:queues:tasks) + $(valkey-cli -p "$PORT" -n 2 llen 'queues:{orbit-alerts}') ))" 0
echo "== outbox: $FAILS failed check(s)"
exit $((FAILS > 0))
