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
exec "$ORBIT_RUST_VAULT_CLI" "$@"
DISPATCH
chmod 700 "$base/bin/npx"
export PATH="$base/bin:$base:$PATH" LD_LIBRARY_PATH="$base"
export ORBIT_RUST_VAULT_CLI="$base/bitwarden/node_modules/.bin/bw"
[[ $("$ORBIT_RUST_VAULT_CLI" --version 2>"$base/bw-version.log") == 2026.6.0 ]]
export DATA_FOLDER="$base/vault-data" ROCKET_ADDRESS=127.0.0.1 ROCKET_PORT=8222 WEB_VAULT_ENABLED=false SIGNUPS_ALLOWED=true LOG_LEVEL=off
# The paired suite creates more disposable CLI sessions than the production one-per-minute budget.
export LOGIN_RATELIMIT_SECONDS=1
"$base/vaultwarden" >"$base/vaultwarden.log" 2>&1 &
timeout 20 bash -c 'until curl --noproxy "*" -fs -o /dev/null http://127.0.0.1:8222/alive; do sleep .3; done'
node "$base/seed.mjs" "$base/credentials.json" >"$base/account.log" 2>&1

if [[ $owner == stock-php ]]; then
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
fi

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
php "$base/observe.php" "$base" seed >"$base/seed.log" 2>&1
if [[ $owner == rust ]]; then
    cat >"$base/bin/bw-fault-fixture" <<'DISPATCH'
#!/usr/bin/env bash
set -eu
base=$(cd -- "$(dirname -- "$0")/.." && pwd -P)
case "${1:-}" in
    --version|config|login|unlock|status|list|sync|create|edit|delete|logout)
        printf '%s\n' "$1" >>"$base/bw-fixture-phases.log"
        ;;
esac
if [[ ${1:-} == create && ${2:-} == item && -f $base/refuse-cipher-create ]]; then
    rm -- "$base/refuse-cipher-create"
    touch "$base/cipher-create-refused"
    exit 1
fi
exec "$base/bitwarden/node_modules/.bin/bw" "$@"
DISPATCH
    chmod 700 "$base/bin/bw-fault-fixture"
    export ORBIT_RUST_VAULT_CLI="$base/bin/bw-fault-fixture"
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
    "$base/worker" engine:worker >"$base/rust.log" 2>&1 &
    timeout 15 bash -c 'until [[ -S $ORBIT_RUST_ENGINE_SOCKET ]]; do sleep .1; done'
    if ! curl --noproxy '*' -fsS -H 'Accept: application/json' --unix-socket "$ORBIT_RUST_ENGINE_SOCKET" http://127.0.0.1/engine/local-plans \
        | python3 -c 'import json,sys; assert {"vault.setup.r1", "vault.sync.r1"} <= set(json.load(sys.stdin)["plans"])'; then
        printf 'vault fixture: candidate-plan-unavailable\n' >&2
        exit 1
    fi
    php artisan orbit:engine-consume >"$base/consumer.log" 2>&1 &
    timeout 20 bash -c 'until grep -q "consuming receipts" "$1"; do sleep .1; done' _ "$base/consumer.log"
fi
php -S 127.0.0.2:18431 -t public public/index.php >"$base/http.log" 2>&1 &
php artisan queue:work gateway --queue=operation-starts,operations --sleep=1 >"$base/queue.log" 2>&1 &
timeout 15 bash -c 'until curl --noproxy "*" --cacert "$1/root.pem" -fs -o /dev/null https://127.0.0.2:18443/up; do sleep .3; done' _ "$base"
php "$base/observe.php" "$base" "$owner"
