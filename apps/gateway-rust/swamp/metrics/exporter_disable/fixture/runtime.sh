#!/usr/bin/env bash
set -Eeuo pipefail
trap 'printf "metrics runtime line %s\n" "$LINENO" >&2' ERR
trap 'systemctl --no-block exit' EXIT
umask 077
base=$1 owner=$2 bundle=$3
source="$base/source/apps/gateway"
outer=${bundle%/bundle}
export GATEWAY_ADDRESS=10.44.0.1
local_hosts=$(tr -s '[:space:]' '\n' <"$base/hosts" | paste -sd, -)
export NO_PROXY="${NO_PROXY:+$NO_PROXY,}$local_hosts" no_proxy="${no_proxy:+$no_proxy,}$local_hosts"
as_orbit() {
    /usr/bin/setpriv --reuid=orbit --regid=orbit --init-groups -- \
        /usr/bin/env HOME=/home/orbit USER=orbit LOGNAME=orbit "$@"
}
export -f as_orbit
ip address add "$GATEWAY_ADDRESS/32" dev lo
for peer in 10.44.0.3 10.44.0.5 10.44.0.6; do
    ip address add "$peer/32" dev lo
done
systemctl start systemd-user-sessions.service
test ! -e /run/nologin

chmod 0711 "$outer" "$outer/legs" "$outer/$owner" "$outer/$owner/apps" "$source" "$source/public" "$bundle"
install -d -o orbit -g orbit -m 0711 "$base"
install -d -o orbit -g orbit -m 0700 "$base/orbit" "$base/orbit/"{ca,ssh} "$base/web" "$base/keys" "$base/engine"
export ORBIT_HOME="$base/orbit" ORBIT_GATEWAY_CHECKOUT="$source" ORBIT_GATEWAY_WEB="$base/web"
export APP_ENV=local APP_DEBUG=false DB_CONNECTION=sqlite DB_DATABASE="$base/gateway.sqlite"
export QUEUE_CONNECTION=gateway ORBIT_GATEWAY_QUEUE_DRIVER=database BROADCAST_CONNECTION=null CACHE_STORE=file SESSION_DRIVER=array LOG_CHANNEL=single
export ORBIT_SWAMP_SSH_PUBLIC_KEY="$(<"$base/id.pub")" APP_KEY
APP_KEY="base64:$(openssl rand -base64 32)"
cd "$source"
install -o orbit -g orbit -m 0600 /dev/null "$DB_DATABASE"
as_orbit /bin/sh -ec 'test -w "$1"' _ "$base"
as_orbit openssl req -x509 -newkey rsa:4096 -nodes -days 1 -subj /CN=Metrics-exporter-proof-root \
    -addext 'basicConstraints=critical,CA:TRUE' -addext 'keyUsage=critical,keyCertSign,cRLSign' \
    -keyout "$ORBIT_HOME/ca/root.key" -out "$ORBIT_HOME/ca/root.pem" >"$base/root-certificate.log" 2>&1
install -m 0644 "$ORBIT_HOME/ca/root.pem" /etc/orbit/agent/ca.pem
install -m 0644 "$ORBIT_HOME/ca/root.pem" /usr/local/share/ca-certificates/orbit-managed-root-ca.crt
update-ca-certificates >"$base/trust.log" 2>&1
install -d -o root -g caddy -m 0750 /etc/caddy/orbit-cert-current
install -m 0644 "$ORBIT_HOME/ca/root.pem" /etc/caddy/orbit-cert-current/root-ca.pem
openssl req -new -newkey rsa:2048 -nodes -subj "/CN=gateway.orbit" \
    -keyout /etc/caddy/orbit-cert-current/gateway.key -out "$base/leaf-1.csr" >"$base/gateway-certificate.log" 2>&1
printf 'subjectAltName=DNS:gateway.orbit,IP:%s\nbasicConstraints=critical,CA:FALSE\n' "$GATEWAY_ADDRESS" >"$base/leaf-1.ext"
openssl x509 -req -in "$base/leaf-1.csr" -CA "$ORBIT_HOME/ca/root.pem" -CAkey "$ORBIT_HOME/ca/root.key" \
    -set_serial 1 -days 1 -extfile "$base/leaf-1.ext" -out /etc/caddy/orbit-cert-current/gateway.pem >>"$base/gateway-certificate.log" 2>&1
chown root:caddy /etc/caddy/orbit-cert-current/gateway.key /etc/caddy/orbit-cert-current/gateway.pem
chmod 0640 /etc/caddy/orbit-cert-current/gateway.key /etc/caddy/orbit-cert-current/gateway.pem
install -o orbit -g orbit -m 0600 "$base/ssh/known_hosts" "$ORBIT_HOME/ssh/known_hosts"
as_orbit php artisan migrate --force --no-interaction >"$base/migrate.log" 2>&1
as_orbit php "$bundle/observe.php" seed "$base" >"$base/base-caddyfile" 2>"$base/seed.log"
install -o root -g caddy -m 0640 "$base/base-caddyfile" /etc/caddy/Caddyfile
systemctl start caddy.service

if [[ $owner == stock-php ]]; then
    export ORBIT_RUST_METRICS_EXPORTER_PREFERENCE=false
    export SWAMP_HOME="$base/swamp" SWAMP_CONFIG_DIR="$base/config" DENO_DIR="$base/swamp/deno-cache"
    export SWAMP_API_KEY_FILE=/home/orbit/.config/swamp/api-key
    export SWAMP_NO_TELEMETRY=1 SWAMP_NO_UPDATE_CHECK=1
    openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -days 1 -subj /CN=swamp.orbit \
        -addext 'subjectAltName=DNS:swamp.orbit,IP:127.0.0.4' -out "$base/swamp.pem" -keyout "$base/swamp.key" >"$base/swamp-tls.log" 2>&1
    chown orbit:orbit "$base/swamp.pem" "$base/swamp.key"
    (
        cd "$base/repo"
        as_orbit swamp serve --repo-dir "$base/repo" --port 9418 --host 127.0.0.1 --auth-mode token --admins user:nckrtl \
            --club-api-key-file "$SWAMP_API_KEY_FILE" --trusted-hosts swamp.orbit --remote-only
    ) >"$base/serve.log" 2>&1 &
    timeout 20 bash -c 'until curl --noproxy "*" -fs -o /dev/null http://127.0.0.1:9418/ready; do sleep .3; done'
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
    export ORBIT_SWAMP_ADDRESS=127.0.0.4 ORBIT_SWAMP_CA_PATH="$base/swamp.pem"
    export ORBIT_SWAMP_RUN_TOKEN ORBIT_SWAMP_READ_TOKEN
    read -r ORBIT_SWAMP_RUN_TOKEN <"$base/user-run.token"
    read -r ORBIT_SWAMP_READ_TOKEN <"$base/user-read.token"
    timeout 15 bash -c '
        until as_orbit curl --noproxy "*" --cacert "$ORBIT_SWAMP_CA_PATH" --resolve "swamp.orbit:443:$ORBIT_SWAMP_ADDRESS" -fsS -o /dev/null https://swamp.orbit/ready; do sleep .3; done
    ' >"$base/swamp-ready.log" 2>&1
    as_orbit php "$bundle/observe.php" swamp-ready "$base" >"$base/swamp-websocket.log" 2>&1
else
    export ORBIT_NATS_PORT=14222
    as_orbit php "$bundle/observe.php" executor-keys "$base" >"$base/executor-keys.log" 2>&1
    export ORBIT_NATS_SEED="$(<"$base/keys/account")" ORBIT_EXECUTOR_SIGNING_KEY="$(<"$base/keys/signing")"
    export ORBIT_EXECUTOR_PUBLIC_KEYS="$(<"$base/keys/public")"
    as_orbit php "$bundle/observe.php" nats-config "$base" >"$base/nats.conf" 2>"$base/nats-config.log"
    chown orbit:orbit "$base/nats.conf"
    as_orbit "$bundle/nats" -c "$base/nats.conf" >"$base/nats.log" 2>&1 &
    timeout 15 bash -c 'until (exec 3<>"/dev/tcp/$GATEWAY_ADDRESS/14222") 2>/dev/null; do sleep .2; done'
    export ORBIT_RUST_ENGINE_SOCKET="$base/engine/worker.sock" ORBIT_RUST_METRICS_EXPORTER_PREFERENCE=true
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
        | python3 -c 'import json,sys; assert "metrics.exporter_preference" in json.load(sys.stdin)["plans"]' >"$base/plans.log"
    as_orbit php artisan orbit:engine-consume >"$base/consumer.log" 2>&1 &
    timeout 20 bash -c 'until grep -q "consuming receipts" "$1"; do sleep .2; done' _ "$base/consumer.log"
    export ORBIT_RUST_FAMILIES=metrics ORBIT_RUST_SOCKET="$base/engine/http.sock"
    install -o orbit -g orbit -m 0600 /dev/null "$base/rust-listener.log"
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
access.log = $base/gateway-access.log
access.format = "%m %r %s"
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
        timeout 180 bash -c 'until [[ -f $1/switchback.request ]]; do sleep .15; done' _ "$base"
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
timeout 20 bash -c '
    until curl --noproxy "*" --cacert "$ORBIT_HOME/ca/root.pem" -fs -o /dev/null https://gateway.orbit/up; do sleep .3; done
'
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
    as_orbit php "$bundle/reverb-subscriber.php" "$base" metrics:exporter:disable metrics.exporter_disable \
        "http://$GATEWAY_ADDRESS:18431/api/v1/" >"$base/reverb-subscriber.log" 2>&1 &
    timeout 30 bash -c 'until [[ -e $1/subscribed-private-orbit ]]; do sleep .1; done' _ "$base"
fi

LOG_CHANNEL=stderr php "$bundle/observe.php" disable "$base" "$owner" >"$base/result.pending.json"
mv "$base/result.pending.json" "$base/result.json"
