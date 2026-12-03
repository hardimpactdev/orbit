#!/usr/bin/env bash
set -Eeuo pipefail
trap 'printf "analytics runtime failed at line %s\n" "$LINENO" >&2' ERR
umask 077
base=$1
owner=$2
openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -days 1 -subj /CN=swamp.orbit \
    -addext 'subjectAltName=DNS:swamp.orbit,IP:127.0.0.2' -out "$base/cert.pem" -keyout "$base/tls.key" >"$base/tls.log" 2>&1
php "$base/tls-front.php" 127.0.0.2:18443 127.0.0.2:18431 "$base/cert.pem" "$base/tls.key" >"$base/tls-front.log" 2>&1 &
if [[ $owner == stock-php || -f $base/native-candidate ]]; then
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
    if [[ -f $base/native-candidate ]]; then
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
printf '127.0.0.1 %s %s\n' "$(cut -d' ' -f1 "$base/host.pub")" "$(cut -d' ' -f2 "$base/host.pub")" >"$ORBIT_HOME/ssh/known_hosts"
touch "$DB_DATABASE"
php artisan migrate --force --no-interaction >"$base/migrate.log" 2>&1
php -r '
    require "vendor/autoload.php";
    $app = require "bootstrap/app.php";
    $app->make(Illuminate\Contracts\Console\Kernel::class)->bootstrap();
    $pin = explode(" ", trim(file_get_contents($argv[1]."/host.pub")));
    $node = App\Models\Node::withoutEvents(fn () => App\Models\Node::query()->create([
        "name"=>"gateway", "wireguard_ip"=>"127.0.0.1", "public_ssh_host"=>"127.0.0.1", "status"=>"active",
        "platform"=>"linux", "architecture"=>"x86_64", "user"=>"orbit", "ssh_host_key_type"=>$pin[0],
        "ssh_host_key"=>$pin[1], "ssh_host_fingerprint"=>"SHA256:".rtrim(base64_encode(hash("sha256", base64_decode($pin[1], true), true)), "="),
    ]));
    foreach (["gateway", "swamp", "vpn", "app-dev"] as $role) {
        $node->roles()->create(["role"=>$role, "status"=>"active"]);
    }
' "$base" >"$base/seed.log" 2>&1
php "$base/observe.php" "$base" seed >"$base/container.json" 2>>"$base/seed.log"
python3 - "$base/container.json" >"$base/container-spec" <<'PYTHON'
import json
import re
import sys

with open(sys.argv[1]) as file:
    spec = json.load(file)
assert re.fullmatch(r"orbit-process-[1-9][0-9]*-plausible", spec["name"])
assert re.fullmatch(r"[a-f0-9]{64}", spec["spec"])
assert type(spec["id"]) is int and spec["id"] > 0
print(spec["name"], spec["spec"], spec["id"])
PYTHON
read -r name spec process <"$base/container-spec"
printf '%s\n' "$name" >"$base/container-name"
sudo -n "$base/docker/docker" run -d --name "$name" --network host --log-driver none --env-file "$base/plausible.env" \
    --restart unless-stopped --label orbit.managed=true --label orbit.container.kind=process \
    --label "orbit.process.id=$process" --label "orbit.process.spec=$spec" \
    --entrypoint /entrypoint.sh ghcr.io/plausible/community-edition:v3.2.1 run >/dev/null
before=$(sudo -n "$base/docker/docker" inspect --format '{{.Id}} {{.State.StartedAt}}' "$name")
timeout 36 bash -c 'until curl --noproxy "*" -fs -o /dev/null http://127.0.0.1:8000/api/health; do sleep .3; done'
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
    mkdir "$base/keys"
    php "$base/bus.php" keys "$base" >"$base/bus-keys.log" 2>&1
    export ORBIT_NATS_SEED="$(<"$base/keys/account")"
    export ORBIT_EXECUTOR_SIGNING_KEY="$(<"$base/signing.key")"
    export ORBIT_EXECUTOR_PUBLIC_KEYS="$(<"$base/keys/gateway.pub")"
    export ORBIT_AGENT_DELIVERY="$base/agent-manifest.json"
    php "$base/bus.php" configuration "$base" >"$base/bus-config.log" 2>&1
    "$base/nats" -c "$base/nats.conf" >"$base/nats.log" 2>&1 &
    timeout 15 bash -c 'until (exec 3<>/dev/tcp/127.0.0.1/14222) 2>/dev/null; do sleep .1; done'
    export ORBIT_RUST_ENGINE_SOCKET="$base/engine.sock"
    export SPIKE_NATS_URL=nats://127.0.0.1:14222 SPIKE_NATS_SEED_FILE="$base/keys/user"
    export ORBIT_RUST_RECEIPT_PLANS=analytics.update
    if [[ -f $base/native-candidate ]]; then
        export ORBIT_RUST_RECEIPT_PLANS=''
        export ORBIT_RUST_SWAMP_ENVIRONMENT="$base/gateway.env"
        printf 'ORBIT_SWAMP_RUN_TOKEN=%s\n' "$ORBIT_SWAMP_RUN_TOKEN" >"$ORBIT_RUST_SWAMP_ENVIRONMENT"
    fi
    "$base/worker" engine:worker >"$base/rust.log" 2>&1 &
    timeout 15 bash -c 'until [[ -S $ORBIT_RUST_ENGINE_SOCKET ]]; do sleep .1; done'
    export ORBIT_RUST_FAMILIES=analytics ORBIT_RUST_SOCKET="$base/http.sock"
    env -u APP_KEY -u APP_PREVIOUS_KEYS -u ORBIT_SWAMP_RUN_TOKEN -u ORBIT_SWAMP_READ_TOKEN -u ORBIT_RUST_SWAMP_ENVIRONMENT ORBIT_RUST_LISTEN_SOCKET="$ORBIT_RUST_SOCKET" SPIKE_TRACE_FAMILY_INGRESS=1 \
        "$base/worker" serve >"$base/rust-http.log" 2>&1 &
    timeout 15 bash -c 'until [[ -S $ORBIT_RUST_SOCKET ]]; do sleep .1; done'
    php artisan orbit:engine-consume >"$base/consumer.log" 2>&1 &
    progress_pid=$!
    timeout 20 bash -c 'until grep -q "consuming receipts" "$1"; do sleep .1; done' _ "$base/consumer.log"
    sudo -n nft -f "$base/executor/bus-guard.nft" >"$base/nft.log" 2>&1
    sudo -n "$base/agent" execute serve >"$base/executor.log" 2>&1 &
    php "$base/bus.php" ready "$base" >"$base/executor-ready.log" 2>&1
fi
php -S 127.0.0.2:18431 -t public public/index.php >"$base/http.log" 2>&1 &
php artisan queue:work gateway --queue=operation-starts,operations-prompt,operations --sleep=1 -v >"$base/queue.log" 2>&1 &
if [[ $owner == stock-php || -f $base/native-candidate ]]; then
    progress_pid=$!
fi
timeout 15 bash -c 'until curl --noproxy "*" --cacert "$1/cert.pem" -fs -o /dev/null https://127.0.0.2:18443/up; do sleep .3; done' _ "$base"
if [[ -f $base/reverb-subscriber.php ]]; then
    php "$base/reverb-subscriber.php" "$base" analytics:update analytics.update >"$base/reverb-subscriber.log" 2>&1 &
    subscriber=$!
    for _ in {1..100}; do
        [[ ! -e $base/subscribed-private-orbit ]] || break
        kill -0 "$subscriber"
        sleep .1
    done
    test -e "$base/subscribed-private-orbit"
    kill -STOP "$progress_pid"
    printf '%s\n' "$progress_pid" >"$base/progress.pid"
fi
php "$base/observe.php" "$base" "$owner" >"$base/operation.json"
after=$(sudo -n "$base/docker/docker" inspect --format '{{.Id}} {{.State.StartedAt}}' "$name")
[[ "$before" == "$after" ]]
curl --noproxy '*' -fs http://127.0.0.1:8000/api/health >/dev/null
python3 - "$base/operation.json" <<'PYTHON'
import json
import sys

with open(sys.argv[1]) as file:
    observation = json.load(file)
print(json.dumps({**observation, "container_unchanged": True, "health_verified": True}))
PYTHON
