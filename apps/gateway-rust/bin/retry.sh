#!/usr/bin/env bash
# Retry discovery on fresh private fixtures: a controlled rejected webhook delivery per worker (the receiver answers 503
# to the first delivery of operation 7001), followed through MCP activity-list/show by its origin, then a separate alert
# that succeeds. PHP's job semantics (tries=1, send() never throws) are the reference: see http/retry.py.
# Both workers block on Redis for 5 s when idle (PHP: the `gateway` connection's block_for 5; Rust: SPIKE_BLOCK_FOR=5).
#   bin/retry.sh

export SPIKE_REDIS_PORT=16397
PORT=16397 HOOK_PORT=18250 RUN_NAME=retry
export SPIKE_PHP_PORT=18410 SPIKE_HTTP_PORT=18411 SPIKE_HTTP_HOST=127.0.0.1 SPIKE_PHP_WORKERS=4
for port in $SPIKE_PHP_PORT $SPIKE_HTTP_PORT; do
    (exec 3<>/dev/tcp/127.0.0.1/$port) 2>/dev/null && { echo "ABORT: port $port already in use"; exit 2; }
done
export APP_KEY="base64:$(head -c 32 /dev/urandom | base64 -w0)"
. "$(dirname "$0")/common.sh"   # private Valkey (PID-checked), migrated $ROOT/gateway.sqlite, webhook helper
export CACHE_STORE=file LARAVEL_STORAGE_PATH=$ROOT/php-storage SPIKE_BLOCK_FOR=5
mkdir -p "$LARAVEL_STORAGE_PATH"/{framework/cache/data,framework/views,framework/sessions,logs,app}
export SPIKE_NATIVE_DB=$ROOT/native.sqlite SPIKE_HARNESS=$BASE/php/harness.php SPIKE_COMMIT_LOG=$ROOT/commits.log
sqlite3 "$DB_DATABASE" <"$HERE/http/fixtures.sql" || { echo "ABORT: fixtures"; exit 2; }
sqlite3 "$DB_DATABASE" "create table cache (key varchar not null primary key, value text not null, expiration datetime not null);"
sqlite3 "$SPIKE_NATIVE_DB" "create table rust_failed_jobs (id integer primary key autoincrement not null, job_id varchar(36) not null unique,
  connection varchar not null, queue varchar not null, payload text not null, error text not null, failed_at datetime not null);"
php "$BASE/php/harness.php" setup >/dev/null || { echo "ABORT: PHP queue setup"; exit 2; }
[[ $(php "$BASE/php/harness.php" endpoint) == "127.0.0.1:$PORT/1" ]] || { echo "ABORT: PHP queue endpoint"; exit 2; }
hook --fail-operation 7001

mkdir -m 0700 "$ROOT/run"; export SPIKE_PRODUCER_SOCKET=$ROOT/run/alerts.sock
"$B" alert:serve --socket "$SPIKE_PRODUCER_SOCKET" >"$ROOT/serve.log" 2>&1 & CHILDREN+=($!)
for _ in $(seq 1 100); do [[ -S $SPIKE_PRODUCER_SOCKET ]] && break; sleep 0.05; done

echo "== the queue keys and logical DBs the workers use: one known job each, enqueued before either worker starts"
qlen() { # db key -> the integer LLEN; any valkey-cli error or non-integer reply aborts
    local out; out=$(valkey-cli -p "$PORT" -n "$1" llen "$2" 2>&1) && [[ $out =~ ^[0-9]+$ ]] || { echo "ABORT: valkey-cli -n $1 llen $2: $out" >&2; return 1; }
    echo "$out"
}
n0=$(qlen 2 'queues:{orbit-alerts}') && p0=$(qlen 1 orbit-gateway:queues:tasks) || exit 2
[[ $n0 == 0 && $p0 == 0 ]] || { echo "ABORT: queues not empty at start ($n0, $p0)"; exit 2; }
SPIKE_OPERATION_ID=7999 php "$BASE/php/harness.php" native-dispatch 1 >/dev/null || { echo "ABORT: native known job"; exit 2; }
SPIKE_OPERATION_ID=7999 php "$BASE/php/harness.php" dispatch 1 tasks >/dev/null || { echo "ABORT: PHP known job"; exit 2; }
n1=$(qlen 2 'queues:{orbit-alerts}') && p1=$(qlen 1 orbit-gateway:queues:tasks) || exit 2
[[ $n1 == 1 && $p1 == 1 ]] || { echo "ABORT: known jobs not where expected: native db 2 queues:{orbit-alerts} = $n1, PHP db 1 orbit-gateway:queues:tasks = $p1"; exit 2; }
echo "  ok   native db 2 'queues:{orbit-alerts}' holds its known job ($n1); PHP db 1 'orbit-gateway:queues:tasks' holds its known job ($p1)"

"$B" queue:work >"$ROOT/native-worker.log" 2>&1 & CHILDREN+=($!)
(cd "$GATEWAY" && exec php artisan horizon:work gateway --queue=tasks --tries=1 --sleep=3) >"$ROOT/php-worker.log" 2>&1 & CHILDREN+=($!)
FRANKEN=$(dirname "$(readlink -f "$(command -v php)")")/frankenphp
"$FRANKEN" run --config "$HERE/http/Caddyfile" --adapter caddyfile >"$ROOT/php-web.log" 2>&1 & CHILDREN+=($!)
"$B" serve >"$ROOT/rust-web.log" 2>&1 & CHILDREN+=($!)
for port in $SPIKE_PHP_PORT $SPIKE_HTTP_PORT; do
    for _ in $(seq 1 300); do (exec 3<>/dev/tcp/127.0.0.1/$port) 2>/dev/null && break; sleep 0.05; done
done
known=0
for _ in $(seq 1 300); do   # bounded: up to 30 s for both workers to deliver their known job
    known=$(jq -s '[.[] | select(.operation_id == 7999 and .served == 200 and .sig_ok)] | length' "$ROOT/hook.log" 2>/dev/null || echo 0)
    [[ $known == 2 ]] && break
    sleep 0.1
done
[[ $known == 2 ]] || { echo "ABORT: the known jobs were not both delivered ($known)"; exit 2; }
n2=$(qlen 2 'queues:{orbit-alerts}') && p2=$(qlen 1 orbit-gateway:queues:tasks) || exit 2
echo "  ok   both workers delivered their known job; the same keys now read $n2 and $p2"
echo "== idle behaviour: PHP horizon:work on 'gateway' (block_for 5, BLPOP); laravel-rust queue:work (block_for 5, BLPOP)"
python3 "$HERE/http/retry.py" "$ROOT" "$SPIKE_PHP_PORT" "$SPIKE_HTTP_PORT" "$PORT"; rc=$?
echo "== failed jobs: php $(sqlite3 "$DB_DATABASE" 'select count(*) from failed_jobs'), rust $(sqlite3 "$SPIKE_NATIVE_DB" 'select count(*) from rust_failed_jobs')"
exit $rc
