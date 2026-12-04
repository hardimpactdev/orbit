set -Eeuo pipefail
trap 'printf "runtime error at line %s\n" "$LINENO" >&2' ERR
umask 077
base=$1
owner=$2
cd "$base/repo"
swamp serve --repo-dir "$base/repo" --port 9418 --host 127.0.0.1 --auth-mode token --admins user:nckrtl --club-api-key-file "$SWAMP_API_KEY_FILE" --trusted-hosts swamp.orbit --remote-only >"$base/serve.log" 2>&1 &
serve=$!
for i in {1..30}; do
    if curl --noproxy '*' -sf -o /dev/null http://127.0.0.1:9418/ready; then break; fi
    kill -0 "$serve" 2>/dev/null || { echo private-serve-exited; exit 1; }
    sleep 1
done
curl --noproxy '*' -sf -o /dev/null http://127.0.0.1:9418/ready
swamp worker connect ws://127.0.0.1:9418 --token-file="$base/enrollment.token" --server-token-file="$base/worker-access.token" --cache-dir="$base/worker-cache" --concurrency 1 --label role=swamp --label node=1 >"$base/worker.log" 2>&1 &
for i in {1..8}; do
    if swamp worker list --server ws://127.0.0.1:9418 --token-file "$base/serve-driver.token" --json >"$base/workers.json" 2>"$base/list.log" &&
        python3 -c 'import json,sys; s=json.load(open(sys.argv[1])); assert "swamp" in str(s)' "$base/workers.json" 2>/dev/null; then
        touch "$base/enrolled"; break
    fi
    sleep 1
done
test -e "$base/enrolled"
openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -days 1 -subj /CN=swamp.orbit \
    -addext 'subjectAltName=DNS:swamp.orbit,IP:127.0.0.2' -out "$base/cert.pem" -keyout "$base/tls.key" >"$base/tls.log" 2>&1
cat >"$base/Caddyfile" <<CADDY
{
    admin off
    auto_https disable_redirects
    persist_config off
}
https://swamp.orbit {
    bind 127.0.0.1
    tls $base/cert.pem $base/tls.key
    log
    handle /agent {
        root * $base
        file_server
    }
    handle {
        reverse_proxy 127.0.0.1:9418
    }
}
CADDY
if [[ -f $base/target.sh ]]; then
    openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -days 1 -subj /CN=NodeProofCA \
        -addext 'basicConstraints=critical,CA:TRUE' -out "$base/agent-ca.pem" -keyout "$base/agent-ca.key" >"$base/agent-tls.log" 2>&1
    openssl req -new -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -subj /CN=gateway.orbit \
        -addext 'subjectAltName=DNS:gateway.orbit' -out "$base/agent-gateway.csr" -keyout "$base/agent-gateway.key" >>"$base/agent-tls.log" 2>&1
    openssl x509 -req -in "$base/agent-gateway.csr" -CA "$base/agent-ca.pem" -CAkey "$base/agent-ca.key" \
        -days 1 -copy_extensions copy -out "$base/agent-gateway.pem" >>"$base/agent-tls.log" 2>&1
    cat >>"$base/Caddyfile" <<CADDY
https://gateway.orbit {
    bind 127.0.0.1
    tls $base/agent-gateway.pem $base/agent-gateway.key
    reverse_proxy 127.0.0.2:18431
}
CADDY
    sudo -n install -m 0644 "$base/agent-ca.pem" /etc/orbit/agent/ca.pem
fi
XDG_DATA_HOME="$base/caddy-data" XDG_CONFIG_HOME="$base/caddy-config" caddy run --config "$base/Caddyfile" >"$base/caddy.log" 2>&1 &
source_address=()
if [[ $(<"$base/proof") == remove ]]; then source_address=(127.0.0.1); fi
php "$base/tls-front.php" 127.0.0.2:18443 127.0.0.2:18431 "$base/cert.pem" "$base/tls.key" "${source_address[@]}" >"$base/tls-front.log" 2>&1 &
cd "$base/source/apps/gateway"
mkdir "$base/orbit" "$base/orbit/ssh"
printf 'independent store\n' >"$base/orbit/ssh/known_hosts"
export ORBIT_HOME="$base/orbit" APP_ENV=local APP_DEBUG=false DB_CONNECTION=sqlite DB_DATABASE="$base/gateway.sqlite"
export QUEUE_CONNECTION=gateway ORBIT_GATEWAY_QUEUE_DRIVER=database BROADCAST_CONNECTION=null CACHE_STORE=file SESSION_DRIVER=array LOG_CHANNEL=single
export ORBIT_SWAMP_ADDRESS=127.0.0.1 ORBIT_SWAMP_CA_PATH="$base/cert.pem"
export ORBIT_SWAMP_SSH_PUBLIC_KEY="$(cat "$base/id.pub")"
export ORBIT_SWAMP_RUN_TOKEN ORBIT_SWAMP_READ_TOKEN APP_KEY
ORBIT_SWAMP_RUN_TOKEN=$(cat "$base/user-run.token")
ORBIT_SWAMP_READ_TOKEN=$(cat "$base/user-read.token")
APP_KEY="base64:$(php -r 'echo base64_encode(random_bytes(32));')"
proof=$(<"$base/proof")
if [[ $proof == remove ]]; then
    cp "$base/recovery.pub" "$ORBIT_HOME/ssh/id_ed25519.pub"
fi
if [[ $proof == add ]]; then
    cp "$base/gateway-id.pub" "$ORBIT_HOME/ssh/id_ed25519.pub"
fi
if [[ $proof == base_inventory ]]; then
    mkdir "$ORBIT_HOME/ca"
    openssl req -x509 -newkey rsa:4096 -nodes -days 1 -subj /CN=InventoryFixture \
        -addext basicConstraints=critical,CA:TRUE -keyout "$base/root.key" -out "$ORBIT_HOME/ca/root.pem" >"$base/root.log" 2>&1
fi
touch "$DB_DATABASE"
php artisan migrate --force --no-interaction >"$base/migrate.log" 2>&1
php "$base/seed.php" seed "$base" >"$base/seed.log" 2>&1
if [[ $proof == remove ]]; then
    sudo -n install -m 0600 "$base/hub.conf" /etc/wireguard/orbit.conf
    sudo -n install -m 0600 "$base/departing.conf" /etc/wireguard/orbit-peers.d/2.conf
    sudo -n install -m 0600 "$base/neighbor.conf" /etc/wireguard/orbit-peers.d/3.conf
    sudo -n install -m 0644 "$base/records" /etc/dnsmasq.d/orbit-records.conf
    sudo -n install -m 0644 "$base/catalog" /var/lib/orbit/private-dns/catalog.json
    sudo -n systemctl enable --now wg-quick@orbit.service
    sudo -n systemctl start dnsmasq.service orbit-private-dns.socket
fi
mkdir -m 700 "$base/keys" "$base/private"
php "$base/bus.php" keys "$base" >"$base/bus-keys.log" 2>&1 || { echo bus-keys-failed; exit 1; }
export ORBIT_NATS_PORT=14222 ORBIT_NATS_SEED="$(cat "$base/keys/account")"
export SPIKE_NATS_URL=nats://127.0.0.1:14222 SPIKE_NATS_SEED_FILE="$base/keys/user"
export ORBIT_EXECUTOR_SIGNING_KEY="$(cat "$base/signing.key")"
export ORBIT_EXECUTOR_PUBLIC_KEYS="$(cat "$base/keys/gateway.pub")"
export ORBIT_AGENT_DELIVERY="$base/agent-manifest.json"
php "$base/bus.php" configuration "$base" >"$base/bus-configuration.log" 2>&1
"$base/nats" -c "$base/nats.conf" >"$base/nats.log" 2>&1 &
timeout 10 bash -c 'until (exec 3<>/dev/tcp/127.0.0.1/14222) 2>/dev/null; do sleep .1; done'
proof=$(<"$base/proof")
if [[ -f $base/converge-setup.sh ]]; then
    source "$base/converge-setup.sh"
fi
if [[ $proof == ssh_access_converge ]]; then
    export PROOF_CASE="$proof"
    php "$base/fixture.php" seed-reverb "$proof" >"$base/reverb.env"
    set -a
    source "$base/reverb.env"
    set +a
    fixture=$base bundle=$base
    source "$base/start-reverb.sh"
    printf 'APP_KEY=%s\n' "$APP_KEY" > .env
    export ORBIT_RUST_DIRECT_BROADCAST=true ORBIT_RUST_BROADCAST_PROJECTOR="$base/projector.php"
    export ORBIT_RUST_BROADCAST_PHP
    ORBIT_RUST_BROADCAST_PHP=$(command -v php)
fi
if [[ $owner == rust || $proof == ssh_access_converge ]]; then
    if [[ $proof == base_inventory || $proof == ssh_access_converge ]]; then
        export ORBIT_RUST_NODE_SSH_CONTROL_NODE=1
        [[ $proof != ssh_access_converge ]] || export ORBIT_RUST_NODE_SSH_ACCESS_NODE=1
    fi
    if [[ $proof == add ]]; then
        export ORBIT_RUST_NODE_SSH_CONTROL_NODE=1 ORBIT_RUST_NODE_ADD_NAME=mac-fixture
    fi
    export ORBIT_RUST_ENGINE_SOCKET="$base/private/engine.sock"
    "$base/worker" engine:worker >"$base/rust.log" 2>&1 &
    timeout 10 bash -c 'until [[ -S $ORBIT_RUST_ENGINE_SOCKET ]]; do sleep .1; done'
    curl --noproxy '*' -fsS -H 'Accept: application/json' --unix-socket "$ORBIT_RUST_ENGINE_SOCKET" http://127.0.0.1/engine/local-plans >"$base/plans.json"
    if [[ $proof == remove ]]; then
        python3 - "$base/plans.json" "$DB_DATABASE" <<'PYTHON'
import json
import sys
from pathlib import Path

manifest = json.loads(Path(sys.argv[1]).read_text())
store = Path(sys.argv[2]).stat()
assert "node.remove.r1" in manifest["plans"]
assert manifest["store"] == {"device": store.st_dev, "inode": store.st_ino}
PYTHON
    fi
    if [[ $proof == remove || $proof == agent_rekey || $proof == converge ]]; then
        export ORBIT_RUST_RECEIPT_PLANS="node.$proof"
        if [[ $proof == agent_rekey ]]; then
            export ORBIT_NODE_AGENT_REKEY_RECIPIENTS
            ORBIT_NODE_AGENT_REKEY_RECIPIENTS=$(cat "$base/recipient.json")
        fi
    elif [[ $proof == update ]]; then
        export ORBIT_RUST_RECEIPT_PLANS=node.update
    elif [[ $proof == worker_known_hosts ]]; then
        export ORBIT_RUST_WORKER_KNOWN_HOSTS_PIN_NODE=2 ORBIT_RUST_WORKER_KNOWN_HOSTS_CALLER_NODE=1
        export ORBIT_RUST_WORKER_KNOWN_HOSTS_SCOPE_FILE="$base/scope.json"
    fi
fi
php artisan orbit:engine-consume >"$base/consumer.log" 2>&1 &
export CONSUMER_LOG="$base/consumer.log"
timeout 20 bash -c 'until grep -q "consuming receipts" "$CONSUMER_LOG"; do sleep .1; done'
if [[ -f $base/target.sh ]]; then
    for name in node enabled restore-threads gateway.pub nats.json; do
        sudo -n install -m 0600 "$base/executor/$name" "/etc/orbit/executor/$name"
    done
fi
sudo -n nft -f "$base/executor/bus-guard.nft" >"$base/nft.log" 2>&1 || { echo guard-failed; exit 1; }
if [[ $proof != add ]]; then
    executor_args=(execute serve)
    if [[ -f $base/standalone-executor ]]; then
        executor_args=(serve)
    fi
    sudo -n "$base/agent" "${executor_args[@]}" >"$base/executor.log" 2>&1 &
    php "$base/bus.php" ready "$base" >"$base/bus-ready.log" 2>&1 || { echo no-engine-capability-report; exit 1; }
fi
php "$base/delivery.php" "$base" >"$base/wire.log" 2>&1 &
export WIRE="$base/wire.log"
timeout 10 bash -c 'until grep -q "^ready" "$WIRE"; do sleep .1; done'
if [[ $owner == rust && $proof == worker_known_hosts ]]; then python3 "$base/scope.py" "$base"; fi
if [[ $owner == rust && $proof == ssh_access_converge ]]; then
    export ORBIT_RUST_FAMILIES=node ORBIT_RUST_SOCKET="$base/private/gateway.sock"
    env -u ORBIT_EXECUTOR_SIGNING_KEY -u SPIKE_NATS_SEED_FILE -u ORBIT_NATS_SEED -u ORBIT_RUST_BROADCAST_PROJECTOR -u ORBIT_RUST_BROADCAST_PHP -u APP_KEY -u APP_PREVIOUS_KEYS ORBIT_RUST_DIRECT_BROADCAST=1 ORBIT_RUST_BUS_ENABLED=1 ORBIT_RUST_LISTEN_SOCKET="$ORBIT_RUST_SOCKET" SPIKE_TRACE_FAMILY_INGRESS=1 \
        "$base/worker" serve >"$base/rust-ingress.log" 2>&1 &
    ingress_pid=$!
    timeout 10 bash -c 'until [[ -S $ORBIT_RUST_SOCKET ]]; do sleep .1; done'
fi
php -S 127.0.0.2:18431 -t public public/index.php >"$base/http.log" 2>&1 &
http_pid=$!
php artisan queue:work gateway --queue=operation-starts,operations --sleep=1 >"$base/queue.log" 2>&1 &
for i in {1..15}; do
    if curl --noproxy '*' --cacert "$base/cert.pem" -sf -o /dev/null https://127.0.0.2:18443/up; then break; fi
    sleep 1
done
if [[ $proof == remove ]]; then
    curl --noproxy '*' --cacert "$base/cert.pem" --max-time 5 -fsS -o /dev/null https://127.0.0.2:18443/up
fi
if [[ -f $base/target.sh && $proof != remove ]]; then
    sudo -n systemctl start orbit-agent.service
fi
if [[ $proof == ssh_access_converge ]]; then
    timeout 15 bash -c 'until (exec 3<>/dev/tcp/127.0.0.1/18080) 2>/dev/null; do sleep .1; done'
    php "$base/subscribe.php" "$base" 18431 127.0.0.2 >"$base/subscriber.log" 2>&1 &
    export SSH_PROOF_DIR="$base"
    timeout 15 bash -c 'until [[ -f $SSH_PROOF_DIR/subscribed ]]; do sleep .1; done'
fi
python3 "$base/observe.py" "$base" "$owner" >"$base/observation.json"
if [[ $proof == ssh_access_converge && $owner == rust ]]; then
    kill "$ingress_pid"
    wait "$ingress_pid" || true
    python3 "$base/observe.py" "$base" "$owner" outage
    kill "$http_pid"
    wait "$http_pid" || true
    ORBIT_RUST_FAMILIES='' php -S 127.0.0.2:18431 -t public public/index.php >"$base/http-switchback.log" 2>&1 &
    timeout 10 bash -c 'until curl --noproxy "*" -sf -o /dev/null http://127.0.0.2:18431/up; do sleep .1; done'
    python3 "$base/observe.py" "$base" "$owner" switchback
fi
cat "$base/observation.json"
