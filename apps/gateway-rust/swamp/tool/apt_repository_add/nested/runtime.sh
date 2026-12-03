set -Eeuo pipefail
trap 'printf "runtime error at line %s\n" "$LINENO" >&2' ERR
umask 077
base=$1
owner=$2
test -x /opt/orbit/ansible/venv/bin/ansible-playbook
test -r /etc/ssl/certs/ca-certificates.crt
ssh -F /dev/null -o BatchMode=yes -o StrictHostKeyChecking=yes -o IdentitiesOnly=yes \
    -i /etc/orbit/swamp-role-worker/ssh-identity orbit@127.0.0.1 sudo -n true >"$base/ssh-ready.log" 2>&1
cd "$base/repo"
swamp serve --repo-dir "$base/repo" --port 9418 --host 127.0.0.1 --auth-mode token --admins user:nckrtl --club-api-key-file "$SWAMP_API_KEY_FILE" --trusted-hosts swamp.orbit --remote-only >"$base/serve.log" 2>&1 &
serve=$!
ready_attempts=90
case $(cat "$base/case") in
    tool.install|tool.remove|tool.update|tool.converge) ready_attempts=210 ;;
esac
for ((i=1; i<=ready_attempts; i++)); do
    if curl --max-time 2 --noproxy '*' -sf -o /dev/null http://127.0.0.1:9418/ready; then break; fi
    kill -0 "$serve" 2>/dev/null || { echo private-serve-exited; exit 1; }
    sleep 1
done
curl --max-time 2 --noproxy '*' -sf -o /dev/null http://127.0.0.1:9418/ready
worker_node=1
if [[ $(cat "$base/case") == cluster.router_set ]]; then worker_node=209; fi
swamp worker connect ws://127.0.0.1:9418 --token-file="$base/enrollment.token" --server-token-file="$base/worker-access.token" --cache-dir="$base/worker-cache" --concurrency 1 --label role=swamp --label "node=$worker_node" >"$base/worker.log" 2>&1 &
for i in {1..8}; do
    if swamp worker list --server ws://127.0.0.1:9418 --token-file "$base/serve-driver.token" --json >"$base/workers.json" 2>"$base/list.log" &&
        python3 -c 'import json,sys; s=json.load(open(sys.argv[1])); assert "swamp" in str(s)' "$base/workers.json" 2>/dev/null; then
        touch "$base/enrolled"; break
    fi
    sleep 1
done
test -e "$base/enrolled"
openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -days 1 -subj /CN=swamp.orbit \
    -addext 'subjectAltName=DNS:swamp.orbit,DNS:fixture.test,DNS:gateway.orbit,IP:127.0.0.2' -out "$base/cert.pem" -keyout "$base/tls.key" >"$base/tls.log" 2>&1
sudo -n install -m 0644 "$base/cert.pem" /etc/ssl/certs/router-tool-proof.pem
sudo -n install -m 0644 "$base/cert.pem" /usr/local/share/ca-certificates/orbit-managed-root-ca.crt
sudo -n sh -c 'cat "$1" >>/etc/ssl/certs/ca-certificates.crt' _ "$base/cert.pem"
export SSL_CERT_FILE=/etc/ssl/certs/ca-certificates.crt CURL_CA_BUNDLE=/etc/ssl/certs/ca-certificates.crt
mkdir "$base/php-conf"
printf 'openssl.cafile=%s\ncurl.cainfo=%s\n' "$SSL_CERT_FILE" "$SSL_CERT_FILE" >"$base/php-conf/artifact-ca.ini"
export PHP_INI_SCAN_DIR=":$base/php-conf"
cat >"$base/Caddyfile" <<CADDY
{
    admin off
    auto_https disable_redirects
    persist_config off
}
https://fixture.test {
    log
    bind 127.0.0.1
    tls $base/cert.pem $base/tls.key
    root * $base/public
    file_server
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
XDG_DATA_HOME="$base/caddy-data" XDG_CONFIG_HOME="$base/caddy-config" caddy run --config "$base/Caddyfile" >"$base/caddy.log" 2>&1 &
export FIXTURE_CA="$base/cert.pem"
timeout 10 bash -c 'until curl --noproxy "*" --cacert "$FIXTURE_CA" -fsS -o /dev/null https://fixture.test/repository.gpg; do sleep .2; done' >"$base/artifact-ready.log" 2>&1
ssh -F /dev/null -o BatchMode=yes -o StrictHostKeyChecking=yes -o IdentitiesOnly=yes \
    -i /etc/orbit/swamp-role-worker/ssh-identity orbit@127.0.0.1 \
    sudo -n curl -fsS --max-time 8 -o /dev/null https://fixture.test/repository.gpg >"$base/ssh-artifact.log" 2>&1
sudo -n "$base/apt-setup" "$base" >"$base/apt-setup.log" 2>&1
php "$base/tls-front.php" 127.0.0.2:443 127.0.0.2:18431 "$base/cert.pem" "$base/tls.key" >"$base/tls-front.log" 2>&1 &
cd "$base/source/apps/gateway"
mkdir "$base/orbit" "$base/orbit/ssh"
cp "$base/id" "$base/orbit/ssh/id_ed25519"
cp "$base/id.pub" "$base/orbit/ssh/id_ed25519.pub"
cp /home/orbit/.ssh/known_hosts "$base/orbit/ssh/known_hosts"
export ORBIT_HOME="$base/orbit" APP_ENV=local APP_DEBUG=false DB_CONNECTION=sqlite DB_DATABASE="$base/gateway.sqlite"
export QUEUE_CONNECTION=gateway ORBIT_GATEWAY_QUEUE_DRIVER=database BROADCAST_CONNECTION=null CACHE_STORE=file SESSION_DRIVER=array LOG_CHANNEL=single
export ORBIT_GATEWAY_CHECKOUT="$PWD" ORBIT_RUST_TOOL_KEY_HOSTS=fixture.test
export ORBIT_SWAMP_ADDRESS=127.0.0.1 ORBIT_SWAMP_CA_PATH="$base/cert.pem"
export ORBIT_SWAMP_SSH_PUBLIC_KEY="$(cat "$base/id.pub")"
export ORBIT_SWAMP_RUN_TOKEN ORBIT_SWAMP_READ_TOKEN APP_KEY
ORBIT_SWAMP_RUN_TOKEN=$(cat "$base/user-run.token")
ORBIT_SWAMP_READ_TOKEN=$(cat "$base/user-read.token")
APP_KEY="base64:$(php -r 'echo base64_encode(random_bytes(32));')"
touch "$DB_DATABASE"
php artisan migrate --force --no-interaction >"$base/migrate.log" 2>&1
php "$base/seed.php" seed "$base" >"$base/seed.log" 2>&1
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
if [[ -f $base/reverb-pair ]]; then
    export PROOF_CASE=tool.apt_repository_remove
    php "$base/fixture.php" seed-reverb "$PROOF_CASE" >"$base/reverb.env"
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
if [[ $owner == rust || -f $base/reverb-pair ]]; then
    export ORBIT_RUST_ENGINE_SOCKET="$base/private/engine.sock"
    export ORBIT_RUST_RECEIPT_PLANS="$(cat "$base/case")"
    if [[ $ORBIT_RUST_RECEIPT_PLANS == cluster.router_set ]]; then
        export ORBIT_RUST_CADDY_PROVIDER="$base/projector.php" ORBIT_RUST_CADDY_PHP="$(command -v php)"
    fi
    "$base/worker" engine:worker >"$base/rust.log" 2>&1 &
    timeout 10 bash -c 'until [[ -S $ORBIT_RUST_ENGINE_SOCKET ]]; do sleep .1; done'
    curl --noproxy '*' -fsS -H 'Accept: application/json' --unix-socket "$ORBIT_RUST_ENGINE_SOCKET" http://127.0.0.1/engine/local-plans >"$base/plans.json"
    case $ORBIT_RUST_RECEIPT_PLANS in
        cluster.router_set)
            python3 -c 'import json,sys; assert "cluster.router_set.r2" in json.load(open(sys.argv[1]))["plans"]' "$base/plans.json"
            ;;
        tool.install|tool.remove|tool.update|tool.converge)
            python3 -c 'import json,sys; assert sys.argv[2] + ".r1" in json.load(open(sys.argv[1]))["plans"]' \
                "$base/plans.json" "$ORBIT_RUST_RECEIPT_PLANS"
            ;;
    esac
fi
php artisan orbit:engine-consume >"$base/consumer.log" 2>&1 &
export CONSUMER_LOG="$base/consumer.log"
timeout 20 bash -c 'until grep -q "consuming receipts" "$CONSUMER_LOG"; do sleep .1; done'
sudo -n nft -f "$base/executor/bus-guard.nft" >"$base/nft.log" 2>&1 || { echo guard-failed; exit 1; }
executor=("$base/agent" execute serve)
if [[ -f $base/standalone-executor ]]; then
    executor=("$base/agent" serve)
fi
if [[ $owner == rust && $(cat "$base/case") == tool.release ]]; then
    executor=("$base/release-executor" "$base")
fi
sudo -n env -u HTTP_PROXY -u HTTPS_PROXY -u ALL_PROXY -u http_proxy -u https_proxy -u all_proxy \
    "${executor[@]}" >"$base/executor.log" 2>&1 &
php "$base/bus.php" ready "$base" >"$base/bus-ready.log" 2>&1 || { echo no-engine-capability-report; exit 1; }
if [[ $owner == rust && -f $base/oversized-plan ]]; then
    php "$base/bus.php" oversized-plan "$base" >"$base/plan-limit.json" 2>"$base/plan-limit.log"
fi
php "$base/delivery.php" "$base" >"$base/wire.log" 2>&1 &
export WIRE="$base/wire.log"
timeout 10 bash -c 'until grep -q "^ready" "$WIRE"; do sleep .1; done'
if [[ $owner == rust && ( $(cat "$base/case") == tool.apt_repository_remove || $(cat "$base/case") == cluster.router_set ) ]]; then
    export ORBIT_RUST_FAMILIES="${ORBIT_RUST_RECEIPT_PLANS%%.*}" ORBIT_RUST_SOCKET="$base/private/gateway.sock"
    env -i PATH="$PATH" HOME="$HOME" ORBIT_HOME="$ORBIT_HOME" DB_DATABASE="$DB_DATABASE" \
        ORBIT_RUST_ENGINE_SOCKET="$ORBIT_RUST_ENGINE_SOCKET" ORBIT_RUST_DIRECT_BROADCAST="${ORBIT_RUST_DIRECT_BROADCAST:-}" \
        ORBIT_RUST_LISTEN_SOCKET="$ORBIT_RUST_SOCKET" SPIKE_TRACE_FAMILY_INGRESS=1 \
        "$base/worker" serve >"$base/rust-ingress.log" 2>&1 &
    timeout 10 bash -c 'until [[ -S $ORBIT_RUST_SOCKET ]]; do sleep .1; done'
fi
php -S 127.0.0.2:18431 -t public public/index.php >"$base/http.log" 2>&1 &
php artisan queue:work gateway --queue=operation-starts,operations --sleep=1 >"$base/queue.log" 2>&1 &
for i in {1..15}; do
    if curl --noproxy '*' --cacert "$base/cert.pem" -sf -o /dev/null https://127.0.0.2:443/up; then break; fi
    sleep 1
done
if [[ -f $base/reverb-pair ]]; then
    timeout 15 bash -c 'until (exec 3<>/dev/tcp/127.0.0.1/18080) 2>/dev/null; do sleep .1; done'
    php "$base/subscribe.php" "$base" 18431 127.0.0.2 >"$base/subscriber.log" 2>&1 &
    export TOOL_PROOF_DIR="$base"
    timeout 15 bash -c 'until [[ -f $TOOL_PROOF_DIR/subscribed ]]; do sleep .1; done'
fi
if ! python3 "$base/baseline.py" leg "$(cat "$base/case")" "$base" "$owner"; then
    python3 "$base/history.py" "$base" >"$base/history.json" 2>"$base/history.log" || true
    exit 1
fi
