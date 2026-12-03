#!/usr/bin/env bash
# Recovery of the guard's two unresolved crash windows by an explicit operator replay, against a cooperating,
# restartable receiver (http/cooperating_receiver.py) that records one downstream effect per signed origin UUID and
# checks payload identity for repeats. The PHP sender and the default spike receiver are unchanged; the ordinary PHP
# path is the control. Counts, per origin, separately: HTTP requests at the receiver, Activity rows, receiver effects.
# The result depends on the receiver's cooperation (atomic record by origin, identity check); a receiver without it
# would get the replayed request as a new delivery.
#   bin/recovery.sh        (about 2 minutes: the framework's 60 s lease must lapse for the killed workers' jobs)
export SPIKE_REDIS_PORT=16402
PORT=16402 HOOK_PORT=18290 RUN_NAME=recovery
export SPIKE_PHP_PORT=18410 SPIKE_HTTP_PORT=18411 SPIKE_HTTP_HOST=127.0.0.1 SPIKE_PHP_WORKERS=2
for port in $SPIKE_PHP_PORT $SPIKE_HTTP_PORT $HOOK_PORT; do
    (exec 3<>/dev/tcp/127.0.0.1/$port) 2>/dev/null && { echo "ABORT: port $port already in use"; exit 2; }
done
export APP_KEY="base64:$(head -c 32 /dev/urandom | base64 -w0)"
. "$(dirname "$0")/common.sh"   # ORBIT_RELEASE_ALERT_WEBHOOK_URL points at $HOOK_PORT: the cooperating receiver below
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

RDB=$ROOT/receiver.sqlite; RLOG=$ROOT/receiver.log; RX=""
start_receiver() {
    python3 "$HERE/http/cooperating_receiver.py" "$HOOK_PORT" spike-secret "$RDB" "$RLOG" >>"$ROOT/receiver.out" 2>&1 & RX=$!; CHILDREN+=("$RX")
    for _ in $(seq 1 50); do (exec 3<>/dev/tcp/127.0.0.1/$HOOK_PORT) 2>/dev/null && return 0; sleep 0.1; done; return 1
}
stop_receiver() { [[ $(ps -o args= -p "$RX") == *"cooperating_receiver.py $HOOK_PORT"* ]] || { echo "ABORT: $RX is not this fixture's receiver"; exit 2; }
    kill -TERM "$RX"; wait "$RX" 2>/dev/null; true; }
start_receiver || { echo "ABORT: receiver"; exit 2; }
mkdir -m 0700 "$ROOT/run"; export SPIKE_PRODUCER_SOCKET=$ROOT/run/alerts.sock; SOCKET=$SPIKE_PRODUCER_SOCKET
"$B" alert:serve --socket "$SOCKET" >"$ROOT/serve.log" 2>&1 & CHILDREN+=($!)
for _ in $(seq 1 100); do [[ -S $SOCKET ]] && break; sleep 0.05; done
NW=""
start_worker() { env SPIKE_ALERT_ATTEMPTS=1 SPIKE_ALERT_IDEMPOTENCY=1 "$@" "$B" queue:work --concurrency 2 >>"$ROOT/native-worker.log" 2>&1 & NW=$!; CHILDREN+=("$NW"); sleep 1; }
start_worker
(cd "$GATEWAY" && exec php artisan horizon:work gateway --queue=tasks --tries=1 --sleep=3) >"$ROOT/php-worker.log" 2>&1 & CHILDREN+=($!)
H="$BASE/php/harness.php"
requests() { jq -s --arg r "$1" '[.[] | select(.request_id == $r)] | length' "$RLOG"; }
kinds() { jq -s -r --arg r "$1" '[.[] | select(.request_id == $r) | .kind] | join(",")' "$RLOG"; }
rows() { q "select count(*) from activity_log where command = 'operation:overdue-alert' and request_id = '$1'"; }
effects() { sqlite3 "$RDB" "select count(*) from effects where request_id = '$1'"; }
claim() { q "select coalesce((select state from spike_alert_claims where request_id = '$1'), 'none')"; }
tally() { echo "$(requests "$1"):$(rows "$1"):$(effects "$1"):$(claim "$1")"; }
show() { echo "  $1 — receiver HTTP requests $(requests "$2") [$(kinds "$2")], Activity rows $(rows "$2"), receiver effects $(effects "$2"), claim $(claim "$2")"; }
payload() { q "select payload from spike_alert_outbox where request_id = '$1'"; }
echo "== evidence in $ROOT; receiver db $RDB"

echo "== control: the ordinary PHP path (unchanged sender) to the cooperating receiver"
P=$(php "$H" raise-observed 10 | jq -r .request_id); sleep 3
show "PHP control" "$P"
check "PHP control: one request, one row, one effect (no guard on this path)" "$(tally "$P")" "1:1:1:none"

echo "== the two crash windows, guard on (outbox + native worker)"
export SPIKE_RUST_ALERTS_SOCKET=$SOCKET SPIKE_ALERT_OUTBOX=1
C1=$(php "$H" raise-observed 10 | jq -r .request_id)
kill -TERM "$NW"; wait "$NW" 2>/dev/null; start_worker SPIKE_GUARD_CRASH=after-claim:$C1
php "$H" outbox-relay 10 5 >/dev/null; sleep 3
C2=$(php "$H" raise-observed 10 | jq -r .request_id)
start_worker SPIKE_GUARD_CRASH=after-send:$C2
php "$H" outbox-relay 10 5 >/dev/null; sleep 3
start_worker
echo "  waiting 62 s for the killed workers' reservations to lapse"; sleep 62
show "after-claim" "$C1"; show "after-send" "$C2"
check "after-claim: nothing reached the receiver, the claim is unresolved (missed delivery)" "$(tally "$C1")" "0:0:0:claimed"
check "after-send: delivered once, one effect, the claim is unresolved" "$(tally "$C2")" "1:1:1:claimed"

echo "== the receiver restarts; its effects are durable"
stop_receiver; start_receiver; check "receiver restarted" $? 0
check "effects survive the restart" "$(effects "$C2"):$(sqlite3 "$RDB" 'select count(*) from effects')" "1:2"

echo "== explicit replay of the two unresolved origins"
q "update spike_alert_claims set state = 'replay-requested' where state = 'claimed' and request_id in ('$C1', '$C2')"
for o in "$C1" "$C2"; do python3 "$HERE/http/send_lines.py" "$SOCKET" "$(payload "$o")" 1 "$ROOT/client.log" >/dev/null; done
sleep 4
show "after-claim, replayed" "$C1"; show "after-send, replayed" "$C2"
check "after-claim replayed: the missed delivery is recovered — one request, one row, one effect, claim completed" "$(tally "$C1")" "1:1:1:completed"
check "after-send replayed: a second request and a second Activity row, but still one effect (same body acknowledged)" "$(tally "$C2"):$(kinds "$C2")" "2:2:1:completed:effect-created,repeat-same-body"
check "the replayed bodies are identical to the first ones (same SHA-256)" "$(jq -s -r --arg r "$C2" '[.[] | select(.request_id == $r) | .body_sha] | unique | length' "$RLOG")" 1
python3 "$HERE/http/send_lines.py" "$SOCKET" "$(payload "$C1")" 1 "$ROOT/client.log" >/dev/null; sleep 3
check "a further dispatch without a replay request is skipped by the guard" "$(tally "$C1")" "1:1:1:completed"

echo "== the receiver's own checks"
changed=$(payload "$C2" | jq -c '.text = "changed text"')
check "a validly signed repeat with a changed body: 409, the stored receipt not reused" \
    "$(python3 "$HERE/http/signed_post.py" "http://127.0.0.1:$HOOK_PORT/hook" spike-secret "$changed"):$(effects "$C2"):$(sqlite3 "$RDB" "select conflicts from effects where request_id = '$C2'")" "409:1:1"
fresh=$(jq -cn '{request_id: "00000000-0000-4000-8000-00000000bad5", event: "operation.overdue"}')
check "a badly signed request: 401, nothing recorded" \
    "$(python3 "$HERE/http/signed_post.py" "http://127.0.0.1:$HOOK_PORT/hook" spike-secret "$fresh" --bad-signature):$(effects 00000000-0000-4000-8000-00000000bad5)" "401:0"

CONC=00000000-0000-4000-8000-0000000c0c0c
body=$(jq -cn --arg r "$CONC" '{request_id: $r, event: "operation.overdue", operation_id: 10}')
check "two identical signed requests at once for a fresh origin: both 200, one effect, one repeat" \
    "$(python3 "$HERE/http/signed_post.py" "http://127.0.0.1:$HOOK_PORT/hook" spike-secret "$body" --concurrent 2):$(effects "$CONC"):$(jq -s -r --arg r "$CONC" '[.[] | select(.request_id == $r) | .kind] | sort | join(",")' "$RLOG")" \
    "200,200:1:effect-created,repeat-same-body"
for bad in '[1,2]' '"text"' 'not json' '{"request_id":"not-a-uuid"}' '{"event":"no origin"}'; do
    check "a validly signed malformed body ($bad): controlled 400, no effect" \
        "$(python3 "$HERE/http/signed_post.py" "http://127.0.0.1:$HOOK_PORT/hook" spike-secret "$bad")" 400
done
check "no effect recorded for any malformed or badly signed request" "$(sqlite3 "$RDB" "select count(*) from effects where request_id not in ('$P', '$C1', '$C2', '$CONC')")" 0

echo "== reconciliation"
check "receiver HTTP requests: PHP 1 + after-send 2 + after-claim 1 + changed body 1 + bad signature 1 + concurrent 2 + malformed 5" "$(jq -s 'length' "$RLOG")" 13
check "receiver effects: one per delivered origin (PHP, after-claim, after-send) and the concurrent pair's one" "$(sqlite3 "$RDB" 'select count(*) from effects')" 4
check "the PHP control sent with its own User-Agent; the native path with laravel-rust's" \
    "$(jq -s -r --arg p "$P" --arg c "$C1" '[(.[] | select(.request_id == $p) | .ua), (.[] | select(.request_id == $c) | .ua)] | join(" | ")' "$RLOG")" "GuzzleHttp/8 | Laravel-Rust/0.1.1"
echo "== recovery: $FAILS failed check(s)"
exit $((FAILS > 0))
