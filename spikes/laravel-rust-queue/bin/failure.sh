#!/usr/bin/env bash
# Failure at the real after-commit handoff of OperationOverdueAlerts::raise(), each scenario on its own fresh private
# setup (Valkey, SQLite, receiver, workers):
#   bin/failure.sh native   the native producer (alert:serve) is down when the adapter's after-commit send runs
#   bin/failure.sh php      the PHP queue broker (the spike Valkey) is down when Laravel's after-commit push runs
#   bin/failure.sh          both, one after the other
# Per scenario: one healthy raise(); then raise() with the dependency down (caller-visible error, the independent
# marker committed in the same transaction); the dependency restarted; whether that alert ever arrives; a fresh raise().
# Exits non-zero on a failed check. Normal-path timings live in bin/raise.sh, not here.
if [[ -z ${1:-} ]]; then
    "$0" native; a=$?; "$0" php; b=$?
    echo "== failure: native exit $a, php exit $b"; exit $(( a || b ))
fi
SCENARIO=$1
case $SCENARIO in native) P=16398 ;; php) P=16399 ;; *) echo "usage: $0 [native|php]"; exit 2 ;; esac
export SPIKE_REDIS_PORT=$P
PORT=$P HOOK_PORT=18260 RUN_NAME=failure-$SCENARIO
export SPIKE_PHP_PORT=18410 SPIKE_HTTP_PORT=18411 SPIKE_HTTP_HOST=127.0.0.1 SPIKE_PHP_WORKERS=2
for port in $SPIKE_PHP_PORT $SPIKE_HTTP_PORT; do
    (exec 3<>/dev/tcp/127.0.0.1/$port) 2>/dev/null && { echo "ABORT: port $port already in use"; exit 2; }
done
export APP_KEY="base64:$(head -c 32 /dev/urandom | base64 -w0)"
. "$(dirname "$0")/common.sh"
qlen() { # db key -> the integer LLEN; any valkey-cli error or non-integer reply aborts the run
    local out; out=$(valkey-cli -p "$PORT" -n "$1" llen "$2" 2>&1)
    [[ $? -eq 0 && $out =~ ^[0-9]+$ ]] || { echo "ABORT: valkey-cli -n $1 llen $2: $out" >&2; kill -TERM $$; exit 2; }
    echo "$out"
}
export CACHE_STORE=file LARAVEL_STORAGE_PATH=$ROOT/php-storage SPIKE_BLOCK_FOR=5
mkdir -p "$LARAVEL_STORAGE_PATH"/{framework/cache/data,framework/views,framework/sessions,logs,app}
export SPIKE_NATIVE_DB=$ROOT/native.sqlite SPIKE_HARNESS=$BASE/php/harness.php SPIKE_COMMIT_LOG=$ROOT/commits.log
cat "$HERE/http/fixtures.sql" "$HERE/http/operation-fixtures.sql" | sqlite3 "$DB_DATABASE" || { echo "ABORT: fixtures"; exit 2; }
sqlite3 "$DB_DATABASE" "create table cache (key varchar not null primary key, value text not null, expiration datetime not null);
  create table spike_commit_markers (marker varchar not null primary key, created_at real not null);"
sqlite3 "$SPIKE_NATIVE_DB" "create table rust_failed_jobs (id integer primary key autoincrement not null, job_id varchar(36) not null unique,
  connection varchar not null, queue varchar not null, payload text not null, error text not null, failed_at datetime not null);"
php "$BASE/php/harness.php" setup >/dev/null || { echo "ABORT: PHP queue setup"; exit 2; }
hook
mkdir -m 0700 "$ROOT/run"; export SPIKE_PRODUCER_SOCKET=$ROOT/run/alerts.sock
start_serve() {
    "$B" alert:serve --socket "$SPIKE_PRODUCER_SOCKET" >>"$ROOT/serve.log" 2>&1 & SP=$!; CHILDREN+=("$SP")
    for _ in $(seq 1 100); do [[ -S $SPIKE_PRODUCER_SOCKET ]] && return 0; sleep 0.05; done
    echo "ABORT: alert:serve did not start"; exit 2
}
start_serve
"$B" queue:work >"$ROOT/native-worker.log" 2>&1 & CHILDREN+=($!)
(cd "$GATEWAY" && exec php artisan horizon:work gateway --queue=tasks --tries=1 --sleep=3) >"$ROOT/php-worker.log" 2>&1 & CHILDREN+=($!)
FRANKEN=$(dirname "$(readlink -f "$(command -v php)")")/frankenphp
"$FRANKEN" run --config "$HERE/http/Caddyfile" --adapter caddyfile >"$ROOT/php-web.log" 2>&1 & CHILDREN+=($!)
"$B" serve >"$ROOT/rust-web.log" 2>&1 & CHILDREN+=($!)
for port in $SPIKE_PHP_PORT $SPIKE_HTTP_PORT; do
    for _ in $(seq 1 300); do (exec 3<>/dev/tcp/127.0.0.1/$port) 2>/dev/null && break; sleep 0.05; done
done
sleep 2

if [[ $SCENARIO == native ]]; then
    export SPIKE_RUST_ALERTS_SOCKET=$SPIKE_PRODUCER_SOCKET   # the adapter: raise() → alert:serve → native worker
    LABEL="native producer (alert:serve) down"
    owned() { [[ $(ps -o args= -p "$SP") == *"alert:serve --socket $SPIKE_PRODUCER_SOCKET"* ]]; }   # this fixture's producer
    stop_dependency() { owned || { echo "ABORT: pid $SP is not this fixture's alert:serve"; exit 2; }; kill -TERM "$SP"; wait "$SP" 2>/dev/null; [[ ! -e $SPIKE_PRODUCER_SOCKET ]]; }
    start_dependency() { start_serve && owned; }
else
    unset SPIKE_RUST_ALERTS_SOCKET                           # the ordinary gateway connection → horizon:work
    LABEL="PHP queue broker (Valkey) down"
    owned() { [[ $(valkey-cli -p "$PORT" info server 2>/dev/null | tr -d '\r' | sed -n 's/^process_id://p') == "$VK" && $(ps -o args= -p "$VK") == *":$PORT"* ]]; }
    stop_dependency() { owned || { echo "ABORT: port $PORT is not served by this fixture's valkey $VK"; exit 2; }; kill -TERM "$VK"; wait "$VK" 2>/dev/null; ! valkey-cli -p "$PORT" ping >/dev/null 2>&1; }
    start_dependency() { start_valkey && owned; }   # start_valkey also checks the new pid on this port
fi
raise() { php "$BASE/php/harness.php" raise-observed 10; }

echo "== $SCENARIO: $LABEL (evidence in $ROOT)"
delivered() { jq -s --arg r "$1" '[.[] | select(.request_id == $r and .sig_ok and .served == 200)] | length' "$ROOT/hook.log"; }
healthy=$(raise); rc=$?
check "healthy raise() exits 0" "$rc" 0
HEALTHY=$(jq -r .request_id <<<"$healthy")
for _ in $(seq 1 150); do [[ $(delivered "$HEALTHY") -ge 1 ]] && break; sleep 0.1; done   # bounded: 15 s
check "the healthy control is delivered, signed, before the dependency goes down" "$(delivered "$HEALTHY")" 1
stop_dependency; check "this fixture's dependency stopped" $? 0
failed=$(raise); rc=$?
echo "  caller sees: $(jq -c .error <<<"$failed")"
check "raise() with the dependency down exits non-zero" "$([[ $rc -ne 0 ]] && echo yes)" yes
check "the error is raised after the commit, from the after-commit handoff" "$(jq -r '.committed_at != null and .error != null' <<<"$failed")" true
check "the transaction is closed (level 0)" "$(jq -r .transaction_level <<<"$failed")" 0
check "the independent marker committed in the same transaction" \
    "$(q "select count(*) from spike_commit_markers where marker = '$(jq -r .marker <<<"$failed")'")" 1
LOST=$(jq -r .request_id <<<"$failed")
check "the lost alert has an origin id" "$([[ $LOST =~ ^[0-9a-f-]{36}$ ]] && echo yes)" yes
start_dependency; check "this fixture's dependency restarted" $? 0
sleep 8   # past both workers' 5 s blocking pop and their reconnect back-off
check "after the restart, the alert never arrives: deliveries" "$(jq -s --arg r "$LOST" '[.[] | select(.request_id == $r)] | length' "$ROOT/hook.log")" 0
check "after the restart, no Activity row for it" "$(q "select count(*) from activity_log where request_id = '$LOST'")" 0
for side in "$SPIKE_PHP_PORT" "$SPIKE_HTTP_PORT"; do
    reply=$(curl -s -o "$ROOT/mcp-absence-$side.json" -w '%{http_code}' --interface 127.0.10.2 -H 'Content-Type: application/json' -d \
        "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/call\",\"params\":{\"name\":\"activity-list\",\"arguments\":{\"request_id\":\"$LOST\"}}}" \
        "http://127.0.0.1:$side/mcp")
    verdict=$(jq -r 'if (.result.isError == false) and ((.result.content[0].text | fromjson | .data) == []) then "empty" else "not-empty-or-error" end' \
        "$ROOT/mcp-absence-$side.json" 2>/dev/null || echo unparseable)
    check "after the restart, MCP activity-list on :$side answers HTTP 200, isError false, data []" "$reply:$verdict" "200:empty"
done
check "nothing queued for it on either queue" "$(( $(qlen 1 orbit-gateway:queues:tasks) + $(qlen 2 'queues:{orbit-alerts}') ))" 0
check "no failed job either (it never reached a queue)" "$(sqlite3 "$DB_DATABASE" 'select count(*) from failed_jobs'):$(sqlite3 "$SPIKE_NATIVE_DB" 'select count(*) from rust_failed_jobs')" 0:0
fresh=$(raise); rc=$?
check "a fresh raise() after the restart exits 0" "$rc" 0
FRESH=$(jq -r .request_id <<<"$fresh")
for _ in $(seq 1 150); do [[ $(jq -s --arg r "$FRESH" '[.[] | select(.request_id == $r)] | length' "$ROOT/hook.log") -ge 1 ]] && break; sleep 0.1; done
sleep 1
check "the fresh origin is delivered once, signed" "$(jq -s --arg r "$FRESH" '[.[] | select(.request_id == $r and .sig_ok and .served == 200)] | length' "$ROOT/hook.log")" 1
check "the healthy origin before the failure was delivered once" "$(jq -s --arg r "$HEALTHY" '[.[] | select(.request_id == $r)] | length' "$ROOT/hook.log")" 1
check "markers: 3 committed transactions, alerts delivered: 2" "$(q 'select count(*) from spike_commit_markers'):$(jq -s 'length' "$ROOT/hook.log")" 3:2
echo "== failure $SCENARIO: $FAILS failed check(s)"
exit $((FAILS > 0))
