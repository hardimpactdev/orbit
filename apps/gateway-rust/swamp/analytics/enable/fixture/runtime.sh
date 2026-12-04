#!/usr/bin/env bash
set -Eeuo pipefail
trap 'printf "analytics runtime line %s\n" "$LINENO" >&2' ERR
trap 'systemctl --no-block exit' EXIT
umask 077
base=$1 owner=$2 bundle=$3
source="$base/source/apps/gateway"
outer=${bundle%/bundle}
export GATEWAY_ADDRESS=10.44.0.1
export PATH="$bundle/docker:$PATH" DOCKER_CONFIG="$base/docker-config" DOCKER_HOST=unix:///run/docker.sock
as_orbit() {
    /usr/bin/setpriv --reuid=orbit --regid=orbit --init-groups -- \
        /usr/bin/env HOME=/home/orbit USER=orbit LOGNAME=orbit "$@"
}
export -f as_orbit
ip address add "$GATEWAY_ADDRESS/32" dev lo
for peer in 10.44.0.3 10.44.0.5 10.44.0.6; do
    ip address add "$peer/32" dev lo
done
install -o orbit -g orbit -m 0600 /dev/null "$base/sshd.log"
(umask 022; /usr/sbin/sshd -f "$base/sshd.conf" -E "$base/sshd.log")
chmod 0711 "$outer" "$outer/legs" "$base" "$outer/$owner" "$outer/$owner/apps" "$source" "$source/public"
chmod 0711 "$bundle"
cd "$base"
ln -s "$bundle/registry.py" "$bundle/analytics-images" "$bundle/analytics-clickhouse" .
as_orbit python3 -c \
    'import secrets; print("FIXTURE_EMAIL=proof@example.invalid"); print("FIXTURE_PASSWORD=" + secrets.token_urlsafe(34)); print("FIXTURE_STATS_KEY=" + secrets.token_urlsafe(48))' \
    | as_orbit /bin/sh -c 'umask 077; cat >"$1/provider.env"' _ "$base"

install -d -o orbit -g orbit -m 0711 "$base"
install -d -o orbit -g orbit -m 0700 "$base/orbit" "$base/orbit/"{ca,ssh} "$base/web" "$base/keys" "$base/executor"
export ORBIT_HOME="$base/orbit" ORBIT_GATEWAY_CHECKOUT="$source" ORBIT_GATEWAY_WEB="$base/web"
export ORBIT_AGENT_DELIVERY="$bundle/agent-manifest.json"
export APP_ENV=local APP_DEBUG=false DB_CONNECTION=sqlite DB_DATABASE="$base/gateway.sqlite"
export QUEUE_CONNECTION=gateway ORBIT_GATEWAY_QUEUE_DRIVER=database BROADCAST_CONNECTION=null CACHE_STORE=file SESSION_DRIVER=array LOG_CHANNEL=single
export ORBIT_SWAMP_SSH_PUBLIC_KEY="$(<"$base/id.pub")" APP_KEY
APP_KEY="base64:$(openssl rand -base64 32)"
cd "$source"
install -o orbit -g orbit -m 0600 /dev/null "$DB_DATABASE"
as_orbit /bin/sh -ec 'test -w "$1"' _ "$base"
as_orbit openssl req -x509 -newkey rsa:4096 -nodes -days 1 -subj /CN=Analytics-proof-root \
    -addext 'basicConstraints=critical,CA:TRUE' -addext 'keyUsage=critical,keyCertSign,cRLSign' \
    -keyout "$ORBIT_HOME/ca/root.key" -out "$ORBIT_HOME/ca/root.pem" >"$base/root-certificate.log" 2>&1
install -m 0644 "$ORBIT_HOME/ca/root.pem" /etc/orbit/agent/ca.pem
install -m 0644 "$ORBIT_HOME/ca/root.pem" /usr/local/share/ca-certificates/orbit-managed-root-ca.crt
update-ca-certificates >"$base/trust.log" 2>&1
root_hash=$(openssl x509 -in "$ORBIT_HOME/ca/root.pem" -noout -subject_hash)
openssl verify -no-CApath -no-CAstore -CAfile /etc/ssl/certs/ca-certificates.crt "$ORBIT_HOME/ca/root.pem" >>"$base/trust.log" 2>&1
if ! cmp -s "$ORBIT_HOME/ca/root.pem" "/etc/ssl/certs/$root_hash.0"; then
    printf 'analytics fixture: managed-root-hash-missing\n'
    exit 1
fi
install -d -o root -g caddy -m 0750 /etc/caddy/orbit-cert-current
install -m 0644 "$ORBIT_HOME/ca/root.pem" /etc/caddy/orbit-cert-current/root-ca.pem
issue_fixture_leaf() {
    local host=$1 key=$2 cert=$3 serial=$4
    openssl req -new -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -subj "/CN=$host" \
        -keyout "$key" -out "$base/prior.csr" >>"$base/prior-certificate.log" 2>&1
    openssl x509 -req -in "$base/prior.csr" -CA "$ORBIT_HOME/ca/root.pem" -CAkey "$ORBIT_HOME/ca/root.key" \
        -set_serial "$serial" -days 1 -extfile <(printf 'subjectAltName=DNS:%s\nbasicConstraints=critical,CA:FALSE\n' "$host") \
        -out "$cert" >>"$base/prior-certificate.log" 2>&1
    chown root:caddy "$key" "$cert"
    chmod 0640 "$key" "$cert"
}
issue_fixture_leaf gateway.orbit /etc/caddy/orbit-cert-current/gateway.key /etc/caddy/orbit-cert-current/gateway.pem 1
install -d -o root -g caddy -m 0750 /etc/caddy/orbit-analytics-cert-current
issue_fixture_leaf analytics.orbit /etc/caddy/orbit-analytics-cert-current/analytics.key /etc/caddy/orbit-analytics-cert-current/analytics.pem 2
install -d -o root -g caddy -m 0750 /etc/caddy/orbit-ai-router-cert-current
issue_fixture_leaf collector.ai-router.orbit /etc/caddy/orbit-ai-router-cert-current/ai_router.key /etc/caddy/orbit-ai-router-cert-current/ai_router.pem 4
install -o orbit -g orbit -m 0600 "$base/ssh/known_hosts" "$ORBIT_HOME/ssh/known_hosts"
as_orbit php artisan migrate --force --no-interaction >"$base/migrate.log" 2>&1
as_orbit php "$bundle/observe.php" seed "$base" >"$base/base-caddyfile" 2>"$base/seed.log"
scope=$(<"$base/shop-scope")
[[ $scope =~ ^(route|app-instance)-[0-9]+(-router)?$ ]]
install -o orbit -g orbit -m 0644 /dev/null /dev/shm/orbit/hibernation/app-instance-1.awake
leaf="/etc/caddy/orbit-certificates/$scope"
install -d -o root -g caddy -m 0750 /etc/caddy/orbit-certificates "$leaf" "$leaf/versions" "$leaf/versions/fixture"
issue_fixture_leaf shop.fixture.test "$leaf/versions/fixture/key.pem" "$leaf/versions/fixture/cert.pem" 3
ln -s versions/fixture "$leaf/current"
setpriv --reuid=caddy --regid=caddy --init-groups -- test -w /data/caddy/orbit/hibernation
setpriv --reuid=caddy --regid=caddy --init-groups -- test -r "$leaf/current/key.pem"
install -o root -g caddy -m 0640 "$base/base-caddyfile" /etc/caddy/Caddyfile
install -d -m 0755 /etc/systemd/system/caddy.service.d
cat >/etc/systemd/system/caddy.service.d/analytics-fixture.conf <<CADDY
[Service]
StandardOutput=append:$base/caddy-runtime.log
StandardError=inherit
CADDY
systemctl daemon-reload
systemctl start caddy.service



systemctl start systemd-user-sessions.service
if ! as_orbit ssh -F /dev/null -o BatchMode=yes -o ConnectTimeout=5 -o IdentitiesOnly=yes \
    -o StrictHostKeyChecking=yes -o "UserKnownHostsFile=$base/ssh/known_hosts" \
    -i /etc/orbit/swamp-role-worker/ssh-identity "orbit@$GATEWAY_ADDRESS" sudo -n true >"$base/ssh-ready.log" 2>&1; then
    printf 'analytics fixture: stock-ssh-readiness\n'
    exit 1
fi
export SWAMP_HOME="$base/swamp" SWAMP_CONFIG_DIR="$base/config" DENO_DIR="$base/swamp/deno-cache"
export DENO_TLS_CA_STORE=system,mozilla
export SWAMP_API_KEY_FILE=/home/orbit/.config/swamp/api-key
export SWAMP_NO_TELEMETRY=1 SWAMP_NO_UPDATE_CHECK=1
openssl req -new -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -subj /CN=swamp.orbit \
    -keyout "$base/swamp.key" -out "$base/swamp.csr" >"$base/swamp-tls.log" 2>&1
printf 'subjectAltName=DNS:swamp.orbit,IP:127.0.0.4\nextendedKeyUsage=serverAuth\nbasicConstraints=critical,CA:FALSE\n' >"$base/swamp.ext"
openssl x509 -req -in "$base/swamp.csr" -CA "$ORBIT_HOME/ca/root.pem" -CAkey "$ORBIT_HOME/ca/root.key" \
    -set_serial 8 -days 1 -extfile "$base/swamp.ext" -out "$base/swamp.pem" >>"$base/swamp-tls.log" 2>&1
openssl verify -purpose sslserver -CAfile "$ORBIT_HOME/ca/root.pem" "$base/swamp.pem" >>"$base/swamp-tls.log" 2>&1
chown orbit:orbit "$base/swamp.pem" "$base/swamp.key"
(
    cd "$base/repo"
    as_orbit swamp serve --repo-dir "$base/repo" --port 9418 --host 127.0.0.1 --auth-mode token --admins user:nckrtl \
        --club-api-key-file "$SWAMP_API_KEY_FILE" --trusted-hosts swamp.orbit --remote-only
) >"$base/serve.log" 2>&1 &
timeout 20 bash -c 'until curl --noproxy "*" -fs -o /dev/null http://127.0.0.1:9418/ready; do sleep .3; done'
# Publication dispatches a Metrics workflow, a Caddy workflow, and a leaf behavior.
as_orbit swamp worker connect ws://127.0.0.1:9418 --token-file="$base/enrollment.token" --server-token-file="$base/worker-access.token" \
    --cache-dir="$base/worker-cache" --concurrency 3 --label role=swamp --label node=1 >"$base/worker.log" 2>&1 &
timeout 20 bash -c '
    until as_orbit swamp worker list --server ws://127.0.0.1:9418 --token-file "$1/serve-driver.token" --json >"$1/workers.json" 2>"$1/list.log" &&
        python3 -c "import json,sys; assert \"swamp\" in str(json.load(sys.stdin))" <"$1/workers.json" 2>/dev/null; do sleep .5; done
' _ "$base"
cat >"$base/SwampCaddyfile" <<CADDY
{
admin off
auto_https disable_redirects
persist_config off
servers {
    protocols h1 h2
}
}
https://swamp.orbit {
bind 127.0.0.4
tls $base/swamp.pem $base/swamp.key
reverse_proxy 127.0.0.1:9418
}
CADDY
XDG_DATA_HOME="$base/swamp-caddy-data" XDG_CONFIG_HOME="$base/swamp-caddy-config" \
    caddy run --config "$base/SwampCaddyfile" --adapter caddyfile >"$base/swamp-caddy.log" 2>&1 &
export ORBIT_SWAMP_ADDRESS=127.0.0.4 ORBIT_SWAMP_CA_PATH="$ORBIT_HOME/ca/root.pem"
export ORBIT_SWAMP_RUN_TOKEN ORBIT_SWAMP_READ_TOKEN
read -r ORBIT_SWAMP_RUN_TOKEN <"$base/user-run.token"
read -r ORBIT_SWAMP_READ_TOKEN <"$base/user-read.token"
timeout 15 bash -c '
    until as_orbit curl --noproxy "*" --cacert "$ORBIT_SWAMP_CA_PATH" --resolve "swamp.orbit:443:$ORBIT_SWAMP_ADDRESS" -fsS -o /dev/null https://swamp.orbit/ready; do sleep .3; done
' >"$base/swamp-ready.log" 2>&1
as_orbit php "$bundle/observe.php" swamp-ready "$base" >"$base/swamp-websocket.log" 2>&1

if [[ $owner == rust ]]; then
    export ORBIT_NATS_PORT=14222
    as_orbit php "$bundle/observe.php" executor-keys "$base" >"$base/executor-keys.log" 2>&1
    export ORBIT_NATS_SEED="$(<"$base/keys/account")" ORBIT_EXECUTOR_SIGNING_KEY="$(<"$base/keys/signing")"
    export ORBIT_EXECUTOR_PUBLIC_KEYS="$(<"$base/keys/public")"
    as_orbit php "$bundle/observe.php" nats-config "$base" >"$base/nats.conf" 2>"$base/nats-config.log"
    chown orbit:orbit "$base/nats.conf"
    as_orbit "$bundle/nats" -c "$base/nats.conf" >"$base/nats.log" 2>&1 &
    timeout 15 bash -c 'until (exec 3<>"/dev/tcp/$GATEWAY_ADDRESS/14222") 2>/dev/null; do sleep .2; done'
    printf '1\n' >/etc/orbit/executor/node
    printf 'host\nroute\n' >/etc/orbit/executor/enabled
    printf '16\n' >/etc/orbit/executor/restore-threads
    install -m 0644 "$base/keys/public" /etc/orbit/executor/gateway.pub
    printf '{"url":"nats://%s:14222"}\n' "$GATEWAY_ADDRESS" >/etc/orbit/executor/nats.json
    install -d -o orbit -g orbit -m 0700 "$base/engine"
    export ORBIT_RUST_ENGINE_SOCKET="$base/engine/worker.sock" ORBIT_RUST_RECEIPT_PLANS=''
    export ORBIT_RUST_SWAMP_ENVIRONMENT="$base/native-swamp.env"
    printf 'ORBIT_SWAMP_RUN_TOKEN=%s\n' "$ORBIT_SWAMP_RUN_TOKEN" \
        | as_orbit sh -c 'umask 077; cat >"$1"' _ "$ORBIT_RUST_SWAMP_ENVIRONMENT"
    export SPIKE_NATS_URL="nats://$GATEWAY_ADDRESS:14222" SPIKE_NATS_SEED_FILE="$base/keys/gateway"
    export ORBIT_RUST_CADDY_PROVIDER="$bundle/extension-provider.php" ORBIT_RUST_CADDY_PHP="$(command -v php)"
    if [[ -f $bundle/reverb.sh ]]; then
        printf 'APP_KEY=%s\n' "$APP_KEY" | as_orbit sh -c 'umask 077; cat > .env'
        export ORBIT_RUST_DIRECT_BROADCAST=true
        export ORBIT_RUST_BROADCAST_PROJECTOR="$bundle/extension-provider.php" ORBIT_RUST_BROADCAST_PHP="$ORBIT_RUST_CADDY_PHP"
    fi
    as_orbit env SPIKE_TRACE_FAMILY_INGRESS=1 "$bundle/worker" engine:worker >"$base/rust.log" 2>&1 &
    timeout 15 bash -c 'until [[ -S $ORBIT_RUST_ENGINE_SOCKET ]]; do sleep .2; done'
    as_orbit curl --noproxy '*' -fsS --unix-socket "$ORBIT_RUST_ENGINE_SOCKET" http://127.0.0.1/engine/local-plans \
        | python3 -c 'import json,sys; sys.exit("analytics.enable.r1" not in json.load(sys.stdin)["plans"])'
    as_orbit php artisan orbit:engine-consume >"$base/consumer.log" 2>&1 &
    timeout 20 bash -c 'until grep -q "consuming receipts" "$1"; do sleep .2; done' _ "$base/consumer.log"
    export ORBIT_RUST_FAMILIES=analytics ORBIT_RUST_SOCKET="$base/engine/http.sock"
    install -o orbit -g orbit -m 0600 /dev/null "$base/rust-listener.log"
    # The listener stages outbox rows. Only the worker can invoke the PHP projector.
    as_orbit env -i PATH=/nonexistent DB_DATABASE="$DB_DATABASE" ORBIT_RUST_FAMILIES="$ORBIT_RUST_FAMILIES" \
        ORBIT_RUST_ENGINE_SOCKET="$ORBIT_RUST_ENGINE_SOCKET" ORBIT_RUST_LISTEN_SOCKET="$ORBIT_RUST_SOCKET" \
        ORBIT_RUST_BROADCAST_PROJECTOR=/nonexistent SPIKE_TRACE_FAMILY_INGRESS=1 \
        "$bundle/worker" serve >"$base/rust-listener.log" 2>&1 &
    timeout 15 bash -c 'until [[ -S $ORBIT_RUST_SOCKET ]]; do sleep .2; done'
fi

cat >"$base/php-fpm.conf" <<FPM
[global]
daemonize = no
error_log = $base/php-fpm.log
[gateway]
user = orbit
group = orbit
listen = /run/php/orbit-gateway.sock
listen.owner = caddy
listen.group = caddy
listen.mode = 0660
pm = static
pm.max_children = 2
clear_env = no
FPM
/usr/sbin/php-fpm8.5 -y "$base/php-fpm.conf" -F >"$base/fpm-start.log" 2>&1 &
fpm_pid=$!
if [[ $owner == rust ]]; then
    (
        timeout 370 bash -c 'until [[ -f $1/switchback.request ]]; do sleep .15; done' _ "$base"
        kill -TERM "$fpm_pid"
        timeout 15 bash -c 'while kill -0 "$1" 2>/dev/null; do sleep .15; done' _ "$fpm_pid"
        ORBIT_RUST_FAMILIES='' /usr/sbin/php-fpm8.5 -y "$base/php-fpm.conf" -F >"$base/switchback.log" 2>&1 &
        timeout 15 bash -c '
            until curl --noproxy "*" --cacert "$ORBIT_HOME/ca/root.pem" -fs -o /dev/null https://gateway.orbit/up; do sleep .15; done
        '
        touch "$base/switched-back"
    ) >"$base/switchback-control.log" 2>&1 &
fi
as_orbit php artisan queue:work gateway --queue=operation-starts,operations-prompt,operations --sleep=1 >"$base/queue.log" 2>&1 &
if ! timeout 20 bash -c '
    until curl --noproxy "*" --cacert "$ORBIT_HOME/ca/root.pem" --max-time 3 -fs -o /dev/null https://gateway.orbit/up; do sleep .3; done
'; then
    result=$(curl --noproxy '*' --cacert "$ORBIT_HOME/ca/root.pem" --max-time 3 -sS -o /dev/null \
        -w '%{http_code}-%{exitcode}' https://gateway.orbit/up 2>"$base/gateway-ready.log") || true
    direct=$(curl --noproxy '*' --cacert "$ORBIT_HOME/ca/root.pem" --max-time 3 -sS -o /dev/null \
        --resolve "gateway.orbit:443:$GATEWAY_ADDRESS" -w '%{http_code}-%{exitcode}' https://gateway.orbit/up \
        2>"$base/gateway-direct.log") || true
    [[ $result =~ ^[0-9]{3}-[0-9]+$ ]] || result=000-99
    [[ $direct =~ ^[0-9]{3}-[0-9]+$ ]] || direct=000-99
    printf 'analytics fixture: gateway-readiness-http-%s\n' "$result"
    printf 'analytics fixture: gateway-direct-http-%s\n' "$direct"
    if systemctl is-active --quiet caddy.service; then
        printf 'analytics fixture: caddy-active\n'
    fi
    if ss -H -ltn 'sport = :443' | grep -Fq "$GATEWAY_ADDRESS:443"; then
        printf 'analytics fixture: gateway-port-listening\n'
    fi
    exit 1
fi

cd "$base"
source "$bundle/stack.sh"
docker run -d --name plausible --network host --log-driver none --env-file "$base/plausible.env" \
    --env-file "$base/provider.env" --entrypoint /entrypoint.sh ghcr.io/plausible/community-edition:v3.2.1 run >/dev/null
timeout 45 bash -c 'until curl --noproxy "*" -fs -o /dev/null http://127.0.0.1:8000/api/health; do sleep .3; done'
timeout 30 docker exec plausible /app/bin/plausible rpc "$(cat "$bundle/provider.exs")" >"$base/provider-seed.log" 2>&1
grep -qx 'provider seeded' "$base/provider-seed.log"
cd "$source"
if [[ -f $bundle/reverb.sh ]]; then
    ln -s "$bundle/reverb" "$bundle/tls-front.php" "$base/"
    as_orbit env ORBIT_PROOF_CA_KEY="$ORBIT_HOME/ca/root.key" bash "$bundle/reverb.sh" "$base"
fi
(
    while as_orbit php "$bundle/observe.php" reverb-heartbeat "$base"; do
        sleep 15
    done
) >"$base/reverb-heartbeat.log" 2>&1 &
if [[ -f $bundle/reverb-subscriber.php ]]; then
    as_orbit php -S "$GATEWAY_ADDRESS:18431" -t public public/index.php >"$base/subscriber-gateway.log" 2>&1 &
    timeout 15 bash -c 'until curl --noproxy "*" -fs -o /dev/null "http://$GATEWAY_ADDRESS:18431/up"; do sleep .1; done'
    as_orbit php "$bundle/reverb-subscriber.php" "$base" instance:analytics:enable analytics.enable \
        "http://$GATEWAY_ADDRESS:18431/api/v1/" >"$base/reverb-subscriber.log" 2>&1 &
    timeout 15 bash -c 'until [[ -e $1/subscribed-private-orbit ]]; do sleep .1; done' _ "$base"
fi
as_orbit php "$bundle/observe.php" enable "$base" "$owner" >"$base/result.pending.json"
python3 - "$base" <<'PYTHON'
import hashlib
import json
import sys
from pathlib import Path

base = Path(sys.argv[1])
marker = b"# orbit: ai-router collector.ai-router.orbit\n"

def collector(caddyfile):
    data = caddyfile.read_bytes()
    assert data.count(marker) == 1, "The AI Router collector site must exist exactly once"
    return data.split(marker, 1)[1].split(b"\n# orbit: ", 1)[0].rstrip(b"\n")

expected = collector(base / "base-caddyfile")
actual = collector(Path("/etc/caddy/Caddyfile"))
assert expected == actual, "Analytics publication changed the unrelated AI Router collector site"
result = base / "result.pending.json"
data = json.loads(result.read_text())
data["extension_site_sha256"] = hashlib.sha256(actual).hexdigest()
result.write_text(json.dumps(data))
PYTHON
docker rm -fv pg clickhouse plausible >/dev/null
test -z "$(docker ps -aq)"
test -z "$(docker volume ls -q)"
kill -TERM "$daemon"
mv "$base/result.pending.json" "$base/result.json"
