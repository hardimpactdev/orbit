#!/usr/bin/env bash
# End to end on fresh private fixtures: PHP commits an overdue alert; the native path (persistent socket producer →
# laravel-rust worker) and the PHP reference (Laravel job → horizon:work) each deliver a signed webhook and write the
# Activity row; each alert is discovered by its origin request id through MCP activity-list and its attempts fetched
# through MCP activity-show on PHP and Rust. Rollback is the negative case.
# Both workers block on Redis for 5 s when idle (PHP: the `gateway` connection's block_for 5; Rust: SPIKE_BLOCK_FOR=5).
#   bin/e2e.sh [alerts-per-path=20]
N=${1:-20}
export SPIKE_REDIS_PORT=16397
PORT=16397 HOOK_PORT=18250 RUN_NAME=e2e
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
hook

mkdir -m 0700 "$ROOT/run"; export SPIKE_PRODUCER_SOCKET=$ROOT/run/alerts.sock
"$B" alert:serve --socket "$SPIKE_PRODUCER_SOCKET" >"$ROOT/serve.log" 2>&1 & CHILDREN+=($!)
"$B" queue:work >"$ROOT/native-worker.log" 2>&1 & CHILDREN+=($!)
(cd "$GATEWAY" && exec php artisan horizon:work gateway --queue=tasks --tries=1 --sleep=3) >"$ROOT/php-worker.log" 2>&1 & CHILDREN+=($!)
FRANKEN=$(dirname "$(readlink -f "$(command -v php)")")/frankenphp
"$FRANKEN" run --config "$HERE/http/Caddyfile" --adapter caddyfile >"$ROOT/php-web.log" 2>&1 & CHILDREN+=($!)
"$B" serve >"$ROOT/rust-web.log" 2>&1 & CHILDREN+=($!)
for _ in $(seq 1 100); do [[ -S $SPIKE_PRODUCER_SOCKET ]] && break; sleep 0.05; done
for port in $SPIKE_PHP_PORT $SPIKE_HTTP_PORT; do
    for _ in $(seq 1 300); do (exec 3<>/dev/tcp/127.0.0.1/$port) 2>/dev/null && break; sleep 0.05; done
done
sleep 2   # let both queue workers reach their blocking pop
echo "== idle behaviour: PHP horizon:work on 'gateway' (block_for 5, BLPOP); laravel-rust queue:work (block_for 5, BLPOP)"
python3 "$HERE/http/e2e.py" "$ROOT" "$SPIKE_PHP_PORT" "$SPIKE_HTTP_PORT" "$N"; rc=$?
echo "== failed jobs: php $(sqlite3 "$DB_DATABASE" 'select count(*) from failed_jobs'), rust $(sqlite3 "$SPIKE_NATIVE_DB" 'select count(*) from rust_failed_jobs')"
exit $rc
