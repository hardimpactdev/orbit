#!/usr/bin/env bash
set -Eeuo pipefail
trap 'printf "vault runtime failed at line %s\n" "$LINENO" >&2' ERR
umask 077
base=$1
owner=$2
mkdir "$base/bin" "$base/vault-data"
cat >"$base/bin/npx" <<'DISPATCH'
#!/usr/bin/env bash
set -eu
[[ $# -ge 3 && $1 == --yes && $2 == --package=@bitwarden/cli@2026.6.0 && $3 == bw ]]
shift 3
exec "$ORBIT_PROOF_BW_BIN" "$@"
DISPATCH
chmod 700 "$base/bin/npx"
export PATH="$base/bin:$base:$PATH" LD_LIBRARY_PATH="$base"
export ORBIT_PROOF_BW_BIN="$base/bitwarden/node_modules/.bin/bw"
[[ $("$ORBIT_PROOF_BW_BIN" --version 2>"$base/bw-version.log") == 2026.6.0 ]]
export DATA_FOLDER="$base/vault-data" ROCKET_ADDRESS=127.0.0.1 ROCKET_PORT=8222 WEB_VAULT_ENABLED=false SIGNUPS_ALLOWED=true LOG_LEVEL=off
# The paired suite creates more disposable CLI sessions than the production one-per-minute budget.
export LOGIN_RATELIMIT_SECONDS=1
"$base/vaultwarden" >"$base/vaultwarden.log" 2>&1 &
timeout 20 bash -c 'until curl --noproxy "*" -fs -o /dev/null http://127.0.0.1:8222/alive; do sleep .3; done'
node "$base/seed.mjs" "$base/credentials.json" >"$base/account.log" 2>&1

cd "$base/repo"
swamp serve --repo-dir "$base/repo" --port 9418 --host 127.0.0.1 --auth-mode token --admins user:nckrtl \
    --club-api-key-file "$SWAMP_API_KEY_FILE" --trusted-hosts swamp.orbit --remote-only >"$base/serve.log" 2>&1 &
timeout 20 bash -c 'until curl --noproxy "*" -fs -o /dev/null http://127.0.0.1:9418/ready; do sleep .3; done'
swamp worker connect ws://127.0.0.1:9418 --token-file="$base/enrollment.token" --server-token-file="$base/worker-access.token" \
    --cache-dir="$base/worker-cache" --concurrency 1 --label role=swamp --label node=1 >"$base/worker.log" 2>&1 &
for attempt in {1..15}; do
    if swamp worker list --server ws://127.0.0.1:9418 --token-file "$base/serve-driver.token" --json >"$base/workers.json" 2>"$base/list.log" &&
        python3 -c 'import json,sys; assert "swamp" in str(json.load(sys.stdin))' <"$base/workers.json" 2>/dev/null; then
        touch "$base/enrolled"; break
    fi
    sleep 1
done
test -e "$base/enrolled"
export ORBIT_SWAMP_ADDRESS=127.0.0.1 ORBIT_SWAMP_CA_PATH="$base/root.pem"
export ORBIT_SWAMP_RUN_TOKEN ORBIT_SWAMP_READ_TOKEN
read -r ORBIT_SWAMP_RUN_TOKEN <"$base/user-run.token"
read -r ORBIT_SWAMP_READ_TOKEN <"$base/user-read.token"

cat >"$base/Caddyfile" <<CADDY
{
    admin off
    auto_https disable_redirects
    persist_config off
}
https://swamp.orbit {
    bind 127.0.0.1
    tls $base/root.pem $base/tls.key
    reverse_proxy 127.0.0.1:9418
}
https://reverb.orbit {
    bind 127.0.0.1
    tls $base/root.pem $base/tls.key
    reverse_proxy 127.0.0.1:18080
}
https://vault-proof.orbit {
    bind 127.0.0.1
    tls $base/root.pem $base/tls.key
    @outside not path /identity/connect/token /api/sync
    @login path /identity/connect/token
    @sync path /api/sync
    log_skip @outside
    log_append @login phase login
    log_append @sync phase sync
    log {
        output file $base/vault-status.log {
            mode 0600
        }
        format filter {
            wrap json
            fields {
                request delete
                resp_headers delete
                user_id delete
            }
        }
    }
    reverse_proxy 127.0.0.1:8222
}
CADDY
XDG_DATA_HOME="$base/caddy-data" XDG_CONFIG_HOME="$base/caddy-config" caddy run --config "$base/Caddyfile" >"$base/caddy.log" 2>&1 &
php "$base/tls-front.php" 127.0.0.2:18443 127.0.0.2:18431 "$base/root.pem" "$base/tls.key" >"$base/tls-front.log" 2>&1 &

cd "$base/source/apps/gateway"
mkdir -p "$base/orbit/ca"
cp "$base/root.pem" "$base/orbit/ca/root.pem"
export ORBIT_HOME="$base/orbit" APP_ENV=local APP_DEBUG=false DB_CONNECTION=sqlite DB_DATABASE="$base/gateway.sqlite"
export QUEUE_CONNECTION=gateway ORBIT_GATEWAY_QUEUE_DRIVER=database BROADCAST_CONNECTION=null CACHE_STORE=file SESSION_DRIVER=array LOG_CHANNEL=single
export APP_KEY="base64:$(openssl rand -base64 32)"
touch "$DB_DATABASE"
php artisan migrate --force --no-interaction >"$base/migrate.log" 2>&1
php "$base/observe.php" "$base" seed >"$base/reverb.env" 2>"$base/seed.log"
(
    cd "$base/reverb"
    set -a
    source "$base/reverb.env"
    set +a
    export APP_CONFIG_CACHE="$base/reverb-config.php" APP_PACKAGES_CACHE="$base/reverb-packages.php"
    export APP_SERVICES_CACHE="$base/reverb-services.php" LARAVEL_STORAGE_PATH="$base/reverb-storage" CACHE_STORE=array
    mkdir -p "$LARAVEL_STORAGE_PATH/logs"
    exec php artisan reverb:start --host=127.0.0.1 --port=18080
) >"$base/reverb.log" 2>&1 &
(
    while sleep 15; do php "$base/observe.php" "$base" heartbeat; done
) >"$base/reverb-heartbeat.log" 2>&1 &
printf '%s' "$APP_KEY" >"$base/projector.key"
cat >"$base/projector.php" <<'PHP'
<?php
putenv('APP_KEY='.file_get_contents(__DIR__.'/projector.key'));
require __DIR__.'/broadcast-projector.php';
PHP
export ORBIT_RUST_BROADCAST_PROJECTOR="$base/projector.php" ORBIT_RUST_BROADCAST_PHP=php
if [[ $owner == rust ]]; then
    export ORBIT_NATS_PORT=14222
    php -r '
        require "vendor/autoload.php";
        $app = require "bootstrap/app.php";
        $app->make(Illuminate\Contracts\Console\Kernel::class)->bootstrap();
        $seed = App\Infrastructure\Engine\NatsCredentials::newSeed();
        file_put_contents($argv[1]."/account.seed", $seed);
        file_put_contents($argv[1]."/gateway.seed", App\Infrastructure\Engine\NatsCredentials::userSeed($seed, "gateway"));
    ' "$base" >"$base/bus-keys.log" 2>&1
    export ORBIT_NATS_SEED="$(<"$base/account.seed")"
    php -r '
        require "vendor/autoload.php";
        $app = require "bootstrap/app.php";
        $app->make(Illuminate\Contracts\Console\Kernel::class)->bootstrap();
        echo str_replace("/var/lib/nats", $argv[1]."/jetstream", App\Infrastructure\Engine\GatewayBus::config());
    ' "$base" >"$base/nats.conf" 2>"$base/bus-config.log"
    "$base/nats" -c "$base/nats.conf" >"$base/nats.log" 2>&1 &
    timeout 15 bash -c 'until (exec 3<>/dev/tcp/127.0.0.1/14222) 2>/dev/null; do sleep .1; done'
    export ORBIT_RUST_ENGINE_SOCKET="$base/engine.sock" SPIKE_NATS_URL=nats://127.0.0.1:14222 SPIKE_NATS_SEED_FILE="$base/gateway.seed"
    export ORBIT_RUST_SWAMP_ENVIRONMENT="$base/run.env"
    printf 'ORBIT_SWAMP_RUN_TOKEN=%s\n' "$ORBIT_SWAMP_RUN_TOKEN" >"$ORBIT_RUST_SWAMP_ENVIRONMENT"
    "$base/worker" engine:worker >"$base/rust.log" 2>&1 &
    timeout 15 bash -c 'until [[ -S $ORBIT_RUST_ENGINE_SOCKET ]]; do sleep .1; done'
    export ORBIT_RUST_FAMILIES=vault ORBIT_RUST_SOCKET="$base/gateway.sock"
    env -u APP_KEY -u APP_PREVIOUS_KEYS -u ORBIT_SWAMP_RUN_TOKEN -u ORBIT_SWAMP_READ_TOKEN \
        -u ORBIT_RUST_SWAMP_ENVIRONMENT ORBIT_RUST_LISTEN_SOCKET="$ORBIT_RUST_SOCKET" \
        "$base/worker" serve >"$base/listener.log" 2>&1 &
    timeout 15 bash -c 'until [[ -S $ORBIT_RUST_SOCKET ]]; do sleep .1; done'
    php artisan orbit:engine-consume >"$base/consumer.log" 2>&1 &
    timeout 20 bash -c 'until grep -q "consuming receipts" "$1"; do sleep .1; done' _ "$base/consumer.log"
fi
php -S 127.0.0.2:18431 -t public public/index.php >"$base/http.log" 2>&1 &
php artisan queue:work gateway --queue=operation-starts,operations --sleep=1 >"$base/queue.log" 2>&1 &
timeout 15 bash -c 'until curl --noproxy "*" --cacert "$1/root.pem" -fs -o /dev/null https://127.0.0.2:18443/up; do sleep .3; done' _ "$base"
mkdir "$base/reverb-capture"
php "$base/subscriber.php" "$base/reverb-capture" http://127.0.0.2:18431 127.0.0.1 127.0.0.1 "$base/root.pem" 127.0.0.5 \
    >"$base/subscriber.log" 2>&1 &
timeout 20 bash -c 'until [[ -f "$1/subscribed-private-orbit" ]]; do sleep .2; done; test -f "$1/unauthorized-denied"' _ "$base/reverb-capture"
php "$base/observe.php" "$base" "$owner"
