#!/usr/bin/env bash
# The opt-in durable origin guard on the native job (SPIKE_ALERT_IDEMPOTENCY=1; src/main.rs once_per_origin), on a fresh
# private setup with the outbox. Per origin it counts, separately: dispatches (relay `ok` sends and direct sends to
# alert:serve), worker attempts (the guard's attempt log lines), webhook requests (the receiver), and downstream
# effects (Activity rows), beside the claim row. Phases:
#   A  guard off (control): the relay's crash-after-ack window duplicates the alert
#   B  guard on: that window again; two simultaneous dispatches; the 503 contract; worker death after the claim and
#      after the signed send (each leaves an unresolved claim); an unrelated fresh origin
#   bin/idempotency.sh        (about 2 minutes: the framework's 60 s lease must lapse for the killed workers' jobs)
export SPIKE_REDIS_PORT=16401
PORT=16401 HOOK_PORT=18280 RUN_NAME=idempotency
export SPIKE_PHP_PORT=18410 SPIKE_HTTP_PORT=18411 SPIKE_HTTP_HOST=127.0.0.1 SPIKE_PHP_WORKERS=2
for port in $SPIKE_PHP_PORT $SPIKE_HTTP_PORT; do
    (exec 3<>/dev/tcp/127.0.0.1/$port) 2>/dev/null && { echo "ABORT: port $port already in use"; exit 2; }
done
export APP_KEY="base64:$(head -c 32 /dev/urandom | base64 -w0)"
. "$(dirname "$0")/common.sh"
export CACHE_STORE=file LARAVEL_STORAGE_PATH=$ROOT/php-storage SPIKE_BLOCK_FOR=5
mkdir -p "$LARAVEL_STORAGE_PATH"/{framework/cache/data,framework/views,framework/sessions,logs,app}
export SPIKE_NATIVE_DB=$ROOT/native.sqlite SPIKE_HARNESS=$BASE/php/harness.php SPIKE_COMMIT_LOG=$ROOT/commits.log SPIKE_OUTBOX_LOCK=$ROOT/outbox.lock
cat "$HERE/http/fixtures.sql" "$HERE/http/operation-fixtures.sql" | sqlite3 "$DB_DATABASE" || { echo "ABORT: fixtures"; exit 2; }
sqlite3 "$DB_DATABASE" "create table cache (key varchar not null primary key, value text not null, expiration datetime not null);
  create table spike_commit_markers (marker varchar not null primary key, created_at real not null);
  create table spike_alert_outbox (request_id varchar not null primary key, payload text not null, status varchar not null,
    attempts integer not null, last_error text, created_at real not null, sent_at real);
  create table spike_alert_attempts (request_id varchar not null, at integer not null);
  create table spike_alert_claims (request_id varchar not null primary key, state varchar not null, claimed_at integer not null,
    completed_at integer, skipped_after_completed integer not null, skipped_unresolved integer not null, last_skip_at integer);"
sqlite3 "$SPIKE_NATIVE_DB" "create table rust_failed_jobs (id integer primary key autoincrement not null, job_id varchar(36) not null unique,
  connection varchar not null, queue varchar not null, payload text not null, error text not null, failed_at datetime not null);"
php "$BASE/php/harness.php" setup >/dev/null || { echo "ABORT: PHP queue setup"; exit 2; }
# Rejects the first delivery of every Operation-11 alert (the 503 contract); holds Operation-13 responses until released.
hook --fail-operation 11 --hold-operation 13 --hold-file "$ROOT/release"
mkdir -m 0700 "$ROOT/run"; export SPIKE_PRODUCER_SOCKET=$ROOT/run/alerts.sock
SOCKET=$SPIKE_PRODUCER_SOCKET
"$B" alert:serve --socket "$SOCKET" >"$ROOT/serve.log" 2>&1 & CHILDREN+=($!)
for _ in $(seq 1 100); do [[ -S $SOCKET ]] && break; sleep 0.05; done
NW=""
start_worker() { # env assignments for the worker -> starts this fixture's native worker
    env SPIKE_ALERT_ATTEMPTS=1 "$@" "$B" queue:work --concurrency 2 >>"$ROOT/native-worker.log" 2>&1 & NW=$!; CHILDREN+=("$NW"); sleep 1
}
stop_worker() {
    [[ $(ps -o args= -p "$NW" 2>/dev/null) == *"$B queue:work"* ]] || { echo "  (native worker $NW already gone)"; return 0; }
    kill -TERM "$NW"; wait "$NW" 2>/dev/null; true
}
start_worker SPIKE_ALERT_IDEMPOTENCY=0
"$B" serve >"$ROOT/rust-web.log" 2>&1 & CHILDREN+=($!)
for _ in $(seq 1 300); do (exec 3<>/dev/tcp/127.0.0.1/$SPIKE_HTTP_PORT) 2>/dev/null && break; sleep 0.05; done
export SPIKE_RUST_ALERTS_SOCKET=$SOCKET SPIKE_ALERT_OUTBOX=1
H="$BASE/php/harness.php"
commit() { php "$H" raise-observed "$1" | jq -r .request_id; }                 # one committed outbox row, pending
payload() { q "select payload from spike_alert_outbox where request_id = '$1'"; }
relay() { php "$H" outbox-relay 10 5 >/dev/null; }
crash_relay() { SPIKE_OUTBOX_CRASH_AFTER_ACK=1 php "$H" outbox-relay 10 5 >/dev/null; }
resend() { python3 "$HERE/http/send_lines.py" "$SOCKET" "$(payload "$1")" "${2:-1}" "$ROOT/client.log"; }
settle() { sleep "${1:-2}"; }
dispatches() { echo $(( $(jq -s --arg r "$1" '[.[] | select(.request_id == $r and .mode == "outbox-relay" and .outcome == "ok")] | length' "$SPIKE_PRODUCER_LOG") \
    + $( [[ -f $ROOT/client.log ]] && jq -s --arg r "$1" '[.[] | select(.request_id == $r and .reply == "ok")] | length' "$ROOT/client.log" || echo 0) )); }
attempts() { q "select count(*) from spike_alert_attempts where request_id = '$1'"; }   # durable, written first
webhooks() { jq -s --arg r "$1" '[.[] | select(.request_id == $r)] | length' "$ROOT/hook.log"; }
effects() { q "select count(*) from activity_log where command = 'operation:overdue-alert' and request_id = '$1'"; }
claim() { q "select coalesce((select state || ':' || skipped_after_completed || ':' || skipped_unresolved from spike_alert_claims where request_id = '$1'), 'none')"; }
report() { # label origin -> one line, and the "d:a:w:e:claim" tuple on stdout's last line for checks
    local t="$(dispatches "$2"):$(attempts "$2"):$(webhooks "$2"):$(effects "$2"):$(claim "$2")"
    echo "  $1 — dispatches $(dispatches "$2"), worker attempts $(attempts "$2"), webhook requests $(webhooks "$2"), Activity rows $(effects "$2"), claim $(claim "$2")" >&2
    echo "$t"
}
echo "== evidence in $ROOT"

echo "== A. guard off (control): the relay dies after the ack and before marking the row"
A=$(commit 10); crash_relay; settle; relay; settle 3
check "control: one origin, dispatched twice, attempted twice, two webhooks, two Activity rows, no claim" "$(report "control" "$A")" "2:2:2:2:none"

echo "== B. guard on"
stop_worker; start_worker SPIKE_ALERT_IDEMPOTENCY=1
B1=$(commit 10); crash_relay; settle; relay; settle 3
check "crash-after-ack duplicate: dispatched twice, attempted twice, one webhook, one row, claim completed, one skip after completion" \
    "$(report "duplicate window" "$B1")" "2:2:1:1:completed:1:0"
B2=$(commit 10); relay; settle 2; replies=$(resend "$B2" 2); settle 3
check "the same origin dispatched twice more at once: both accepted by the producer" "$replies" "ok,ok"
check "three dispatches, three attempts, still one webhook and one row, two skips after completion" "$(report "simultaneous" "$B2")" "3:3:1:1:completed:2:0"
B3=$(commit 11); relay; settle 3; resend "$B3" >/dev/null; settle 3
check "503 contract with the guard: one webhook served 503, a failed row with the receipt, claim completed, the resend skipped" \
    "$(report "503" "$B3"):$(jq -s --arg r "$B3" '[.[] | select(.request_id == $r)][0].served' "$ROOT/hook.log"):$(q "select status || ':' || error_code || ':' || json_extract(properties, '$.webhook.http_status') from activity_log where request_id = '$B3'")" \
    "2:2:1:1:completed:1:0:503:failed:operation.alert_webhook_failed:503"

echo "== B. in-flight contention: a second worker sees the origin while the first holds its claim, mid-send"
Q=$(commit 13); relay
for _ in $(seq 1 300); do [[ $(claim "$Q") == claimed:0:0 && $(webhooks "$Q") == 1 ]] && break; sleep 0.02; done   # bounded
check "the first attempt holds the claim and its request is held at the receiver" "$(claim "$Q"):$(webhooks "$Q")" "claimed:0:0:1"
env SPIKE_ALERT_ATTEMPTS=1 SPIKE_ALERT_IDEMPOTENCY=1 "$B" queue:work --concurrency 1 >>"$ROOT/native-worker-2.log" 2>&1 & NW2=$!; CHILDREN+=("$NW2")
resend "$Q" >/dev/null
for _ in $(seq 1 300); do [[ $(attempts "$Q") == 2 && $(claim "$Q") == claimed:0:1 ]] && break; sleep 0.02; done   # bounded
check "a second attempt observed the origin while the claim was unresolved, and skipped it" "$(attempts "$Q"):$(claim "$Q")" "2:claimed:0:1"
touch "$ROOT/release"; settle 3
check "released: one webhook, one row; the claim is now completed (the skip was an in-flight one)" "$(report "in-flight" "$Q")" "2:2:1:1:completed:0:1"
[[ $(ps -o args= -p "$NW2") == *"$B queue:work"* ]] && { kill -TERM "$NW2"; wait "$NW2" 2>/dev/null; }

echo "== B. worker death after the claim, and after the signed send (each before the claim is confirmed)"
C1=$(commit 10); stop_worker; start_worker SPIKE_ALERT_IDEMPOTENCY=1 SPIKE_GUARD_CRASH=after-claim:$C1; relay; settle 3
check "the worker died at the claim" "$(ps -o args= -p "$NW" 2>/dev/null | grep -c queue:work)" 0
C2=$(commit 10); start_worker SPIKE_ALERT_IDEMPOTENCY=1 SPIKE_GUARD_CRASH=after-send:$C2; relay; settle 3
check "the worker died after the send" "$(ps -o args= -p "$NW" 2>/dev/null | grep -c queue:work)" 0
start_worker SPIKE_ALERT_IDEMPOTENCY=1
echo "  waiting 62 s for the killed workers' reservations to lapse (the framework's 60 s lease)"; sleep 62
check "both killed jobs end as failed jobs (tries=1: attempted again only to fail, without running)" \
    "$(sqlite3 "$SPIKE_NATIVE_DB" "select count(*) from rust_failed_jobs where payload like '%$C1%' or payload like '%$C2%'")" 2
resend "$C1" >/dev/null; resend "$C2" >/dev/null; settle 3
check "after-claim: no webhook, no row, the claim unresolved, the resend skipped as unresolved: a missed delivery" \
    "$(report "after-claim" "$C1")" "2:2:0:0:claimed:0:1"   # attempts: the first (died at the claim), the resend
check "after-send: one webhook and one succeeded row, the claim unresolved, the resend skipped: no duplicate" \
    "$(report "after-send" "$C2"):$(q "select status from activity_log where request_id = '$C2'")" "2:2:1:1:claimed:0:1:succeeded"

echo "== B. an unrelated fresh origin still delivers"
F=$(commit 10); relay; settle 3
check "fresh origin: one dispatch, one attempt, one signed webhook, one row, claim completed" \
    "$(report "fresh" "$F"):$(jq -s --arg r "$F" '[.[] | select(.request_id == $r and .sig_ok and .served == 200)] | length' "$ROOT/hook.log")" "1:1:1:1:completed:0:0:1"

echo "== reconciliation"
check "every receiver request counted: control 2 + B1 1 + B2 1 + B3 1 + in-flight 1 + C2 1 + fresh 1" "$(jq -s 'length' "$ROOT/hook.log")" 8
check "every receiver request was signed; statuses are 200 except the one 503" \
    "$(jq -s '[.[] | select(.sig_ok != true)] | length' "$ROOT/hook.log"):$(jq -s -c '[.[].served | tostring] | group_by(.) | map({(.[0]): length}) | add' "$ROOT/hook.log")" '0:{"200":7,"503":1}'
echo "== idempotency: $FAILS failed check(s)"
exit $((FAILS > 0))
