#!/usr/bin/env bash
set -Eeuo pipefail
trap 'printf "metrics runtime failed at line %s\n" "$LINENO" >&2' ERR
umask 077
base=$1
owner=$2
openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -days 1 -subj /CN=swamp.orbit \
    -addext 'subjectAltName=DNS:swamp.orbit,IP:127.0.0.2' -out "$base/cert.pem" -keyout "$base/tls.key" >"$base/tls.log" 2>&1
php "$base/tls-front.php" 127.0.0.2:18443 127.0.0.2:18431 "$base/cert.pem" "$base/tls.key" >"$base/tls-front.log" 2>&1 &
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
    swamp_cert="$base/cert.pem"
    swamp_key="$base/tls.key"
    swamp_ca="$base/cert.pem"
    if [[ -x $base/vault-probe ]]; then
        swamp_cert="$base/swamp-leaf.pem"
        swamp_key="$base/swamp-leaf.key"
        swamp_ca="$base/swamp-ca.pem"
        openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -days 1 -subj /CN=swamp-proof-ca \
            -addext 'basicConstraints=critical,CA:TRUE' -keyout "$base/swamp-ca.key" -out "$swamp_ca" >>"$base/tls.log" 2>&1
        openssl req -new -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -subj /CN=swamp.orbit \
            -keyout "$swamp_key" -out "$base/swamp-leaf.csr" >>"$base/tls.log" 2>&1
        printf 'subjectAltName=DNS:swamp.orbit\nextendedKeyUsage=serverAuth\n' >"$base/swamp-leaf.ext"
        openssl x509 -req -in "$base/swamp-leaf.csr" -CA "$swamp_ca" -CAkey "$base/swamp-ca.key" -CAcreateserial \
            -days 1 -extfile "$base/swamp-leaf.ext" -out "$swamp_cert" >>"$base/tls.log" 2>&1
    fi
    cat >"$base/Caddyfile" <<CADDY
{
    admin off
    auto_https disable_redirects
    persist_config off
}
https://swamp.orbit {
    bind 127.0.0.1
    tls $swamp_cert $swamp_key
    reverse_proxy 127.0.0.1:9418
}
CADDY
    XDG_DATA_HOME="$base/caddy-data" XDG_CONFIG_HOME="$base/caddy-config" caddy run --config "$base/Caddyfile" >"$base/caddy.log" 2>&1 &
    export ORBIT_SWAMP_ADDRESS=127.0.0.1 ORBIT_SWAMP_CA_PATH="$swamp_ca"
    if [[ -x $base/vault-probe ]]; then
        timeout 15 bash -c 'until curl --noproxy "*" --cacert "$ORBIT_SWAMP_CA_PATH" --resolve swamp.orbit:443:127.0.0.1 -fs -o /dev/null https://swamp.orbit/ready; do sleep .3; done' _ "$base"
        SWAMP_VAULT_FIRST_TOKEN_FILE="$base/user-run.token" SWAMP_VAULT_SECOND_TOKEN_FILE="$base/rotated-run.token" \
            "$base/vault-probe" --ignored >"$base/vault-probe.log" 2>&1
        if grep -Fq -e 'fixture-first' -e 'fixture-second' -e 'fixture-refused' \
            "$base/vault-probe.log" "$base/serve.log" "$base/caddy.log"; then
            printf 'Swamp vault copy leaked fixture value\n' >&2
            exit 1
        fi
        touch "$base/vault-probe-passed"
    fi
    export ORBIT_SWAMP_RUN_TOKEN ORBIT_SWAMP_READ_TOKEN
    read -r ORBIT_SWAMP_RUN_TOKEN <"$base/user-run.token"
    read -r ORBIT_SWAMP_READ_TOKEN <"$base/user-read.token"
fi

cd "$base/source/apps/gateway"
mkdir "$base/orbit" "$base/orbit/ssh"
export ORBIT_HOME="$base/orbit" APP_ENV=local APP_DEBUG=false DB_CONNECTION=sqlite DB_DATABASE="$base/gateway.sqlite"
export QUEUE_CONNECTION=gateway ORBIT_GATEWAY_QUEUE_DRIVER=database BROADCAST_CONNECTION=null CACHE_STORE=file SESSION_DRIVER=array LOG_CHANNEL=single
export ORBIT_SWAMP_SSH_PUBLIC_KEY="$(<"$base/id.pub")" APP_KEY
APP_KEY="base64:$(openssl rand -base64 32)"
printf '127.0.0.3 %s %s\n' "$(cut -d' ' -f1 "$base/host.pub")" "$(cut -d' ' -f2 "$base/host.pub")" >"$ORBIT_HOME/ssh/known_hosts"
touch "$DB_DATABASE"
php artisan migrate --force --no-interaction >"$base/migrate.log" 2>&1
php -r '
    require "vendor/autoload.php";
    $app = require "bootstrap/app.php";
    $app->make(Illuminate\Contracts\Console\Kernel::class)->bootstrap();
    foreach (["gateway" => "127.0.0.1", "target" => "127.0.0.3", "inactive" => "127.0.0.4"] as $name => $address) {
        $node = App\Models\Node::withoutEvents(fn () => App\Models\Node::query()->create([
            "name"=>$name, "wireguard_ip"=>$address, "public_ssh_host"=>$address, "status"=>$name === "inactive" ? "failed" : "active",
            "platform"=>"linux", "architecture"=>"x86_64", "user"=>"orbit",
        ]));
        if ($name === "gateway") {
            foreach (["gateway", "swamp", "vpn"] as $role) {
                $node->roles()->create(["role"=>$role, "status"=>"active"]);
            }
        }
    }
' >"$base/seed.log" 2>&1
php "$base/metrics-fixture.php" seed "$base" >>"$base/seed.log" 2>&1
if [[ -f $base/reverb.sh ]]; then
    bash "$base/reverb.sh" "$base"
    if [[ $owner == rust ]]; then
        printf 'APP_KEY=%s\n' "$APP_KEY" > .env
        export ORBIT_RUST_DIRECT_BROADCAST=true
        export ORBIT_RUST_BROADCAST_PROJECTOR="$base/broadcast-projector.php" ORBIT_RUST_BROADCAST_PHP="$(command -v php)"
    fi
fi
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
    export ORBIT_RUST_ENGINE_SOCKET="$base/engine.sock"
    export SPIKE_NATS_URL=nats://127.0.0.1:14222 SPIKE_NATS_SEED_FILE="$base/gateway.seed"
    "$base/worker" engine:worker >"$base/rust.log" 2>&1 &
    timeout 15 bash -c 'until [[ -S $ORBIT_RUST_ENGINE_SOCKET ]]; do sleep .1; done'
    export ORBIT_RUST_FAMILIES=metrics ORBIT_RUST_SOCKET="$base/http.sock"
    env -u APP_KEY -u APP_PREVIOUS_KEYS ORBIT_RUST_LISTEN_SOCKET="$ORBIT_RUST_SOCKET" SPIKE_TRACE_FAMILY_INGRESS=1 \
        "$base/worker" serve >"$base/rust-http.log" 2>&1 &
    timeout 15 bash -c 'until [[ -S $ORBIT_RUST_SOCKET ]]; do sleep .1; done'
    php artisan orbit:engine-consume >"$base/consumer.log" 2>&1 &
    progress_pid=$!
    timeout 20 bash -c 'until grep -q "consuming receipts" "$1"; do sleep .1; done' _ "$base/consumer.log"
fi
php -S 127.0.0.2:18431 -t public public/index.php >"$base/http.log" 2>&1 &
if [[ $owner == rust ]]; then
    ORBIT_RUST_FAMILIES='' php -S 127.0.0.2:18432 -t public public/index.php >"$base/switchback.log" 2>&1 &
    timeout 15 bash -c 'until curl --noproxy "*" -fs -o /dev/null http://127.0.0.2:18432/up; do sleep .3; done'
fi
php artisan queue:work gateway --queue=operation-starts,operations-prompt,operations --sleep=1 -v >"$base/queue.log" 2>&1 &
if [[ $owner == stock-php ]]; then
    progress_pid=$!
fi
timeout 15 bash -c 'until curl --noproxy "*" --cacert "$1/cert.pem" -fs -o /dev/null https://127.0.0.2:18443/up; do sleep .3; done' _ "$base"
if [[ -f $base/reverb-subscriber.php ]]; then
    php "$base/reverb-subscriber.php" "$base" >"$base/reverb-subscriber.log" 2>&1 &
    subscriber=$!
    for _ in {1..100}; do
        [[ ! -e $base/subscribed-private-orbit ]] || break
        kill -0 "$subscriber"
        sleep .1
    done
    test -e "$base/subscribed-private-orbit"
    # Subscribe to the Operation after admission and before releasing its worker.
    kill -STOP "$progress_pid"
    printf '%s\n' "$progress_pid" >"$base/progress.pid"
fi
if ! php "$base/metrics-fixture.php" observe "$base" "$owner"; then
    python3 - "$DB_DATABASE" >"$base/state-diagnostic.log" <<'PYTHON'
import sqlite3
import sys
import time
from pathlib import Path

connection = sqlite3.connect(Path(sys.argv[1]).as_uri() + "?mode=ro", uri=True)
for status, error in connection.execute("select status, error_code from operations where kind = 'metrics.credentials_reset'"):
    print("terminal status", status)
    if error in ("swamp.start_uncertain", "swamp.start_job_failed", "swamp.start_rejected", "operation.native_failed"):
        print(error)
for reserved, available in connection.execute("select reserved_at, available_at from jobs"):
    print("job reserved" if reserved else "job unreserved")
    print("job due" if available <= time.time() else "job delayed")
PYTHON
    exit 1
fi
