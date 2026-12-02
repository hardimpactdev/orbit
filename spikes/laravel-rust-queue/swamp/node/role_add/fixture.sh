#!/usr/bin/env bash
set -euo pipefail
umask 077

bundle=$(cd -- "$(dirname -- "$0")" && pwd -P)
action=$1
case_name=$2
case "$case_name" in
    role_add|role_converge|role_remove) ;;
    *) exit 2 ;;
esac
repo=$(dirname -- "$bundle")
[[ "$repo" == /home/orbit/node-php-proof.* && -f "$repo/.swamp.yaml" ]]
fixture_root="$repo/fixture-$case_name"
owner=${3:-php}
case "$owner" in php|rust) ;; *) exit 2 ;; esac
fixture="$fixture_root/$owner"

case "$action" in
    cleanup)
        rm -rf -- "$fixture_root"
        [[ ! -e "$fixture_root" ]]
        printf '{"leftovers":0}\n'
        ;;
    pair)
        "$0" run "$case_name" php >"$repo/php.json" 2>"$repo/php.err"
        "$0" run "$case_name" rust >"$repo/rust.json" 2>"$repo/rust.err"
        python3 "$bundle/compare.py" "$repo/php.json" "$repo/rust.json" 2>"$repo/compare.err"
        ;;
    run)
        mkdir -p -- "$fixture"
        source_tree="$repo/source"
        if [[ "$owner" == rust ]]; then
            source_tree="$repo/candidate-source"
        fi
        cp -a --reflink=auto "$source_tree" "$fixture/source"
        timeout --kill-after=5 90 unshare -Urnpf --kill-child --mount-proc \
            env -i PATH=/usr/local/bin:/usr/bin:/bin HOME="$fixture" TMPDIR="$fixture" \
            bash "$0" isolated "$case_name" "$owner"
        ;;
    isolated)
        # The host network and all product credentials are absent from this process.
        ip link set lo up
        export ORBIT_HOME="$fixture/orbit" APP_ENV=local APP_DEBUG=false
        export DB_CONNECTION=sqlite DB_DATABASE="$fixture/gateway.sqlite"
        export QUEUE_CONNECTION=gateway ORBIT_GATEWAY_QUEUE_DRIVER=database
        export BROADCAST_CONNECTION=null CACHE_STORE=file SESSION_DRIVER=array LOG_CHANNEL=single
        mkdir -- "$ORBIT_HOME"
        touch -- "$DB_DATABASE"
        export APP_KEY
        APP_KEY="base64:$(php -r 'echo base64_encode(random_bytes(32));')"
        cd -- "$fixture/source/apps/gateway"
        php artisan migrate --force --no-interaction >"$fixture/migrate.log" 2>&1 || {
            printf 'Stock Gateway migration failed\n' >&2
            exit 1
        }
        php "$bundle/fixture.php" seed "$case_name" >"$fixture/seed.log" 2>&1 || {
            printf 'Fixture seed failed\n' >&2
            exit 1
        }
        export PROOF_OWNER="$owner"
        if [[ -x "$bundle/nats-server" ]]; then
            php "$bundle/fixture.php" seed-reverb "$case_name" >"$fixture/reverb.env"
            set -a
            source "$fixture/reverb.env"
            set +a
            export ORBIT_NATS_SEED
            ORBIT_NATS_SEED=$(php "$bundle/fixture.php" seed-bus "$case_name")
            php "$bundle/fixture.php" bus-config "$case_name" >"$fixture/nats.conf"
            "$bundle/nats-server" -c "$fixture/nats.conf" >"$fixture/nats.log" 2>&1 &
            for ((attempt=0; attempt<50; attempt++)); do
                if (exec 3<>/dev/tcp/127.0.0.4/4222) 2>/dev/null; then break; fi
                sleep 0.1
            done
            php "$bundle/fixture.php" bus-setup "$case_name" >"$fixture/bus.log" 2>&1
            mkdir -p "$ORBIT_HOME/ca" "$fixture/reverb/cache" "$fixture/reverb/storage/logs"
            openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -days 1 \
                -subj /CN=reverb.orbit -addext 'subjectAltName=DNS:reverb.orbit' \
                -keyout "$fixture/reverb/key.pem" -out "$ORBIT_HOME/ca/root.pem" >"$fixture/tls.log" 2>&1
            cat >"$fixture/reverb/Caddyfile" <<CADDY
{
    admin off
    auto_https disable_redirects
    persist_config off
}
https://reverb.orbit {
    bind 127.0.0.4
    tls $ORBIT_HOME/ca/root.pem $fixture/reverb/key.pem
    reverse_proxy 127.0.0.1:18080
}
CADDY
            caddy run --config "$fixture/reverb/Caddyfile" >"$fixture/caddy.log" 2>&1 &
            (
                cd "$bundle/reverb"
                export APP_CONFIG_CACHE="$fixture/reverb/cache/config.php"
                export APP_PACKAGES_CACHE="$fixture/reverb/cache/packages.php"
                export APP_SERVICES_CACHE="$fixture/reverb/cache/services.php"
                export LARAVEL_STORAGE_PATH="$fixture/reverb/storage"
                export CACHE_STORE=array
                exec php artisan reverb:start --host=127.0.0.1 --port=18080
            ) >"$fixture/reverb.log" 2>&1 &
        elif [[ "$case_name" != role_converge ]]; then
            sed -i "s/'default' => 'null'/'default' => 'log'/" config/broadcasting.php
        fi
        if [[ "$owner" == rust ]]; then
            export ORBIT_RUST_NODE_ROLES_SOCKET="$fixture/roles.sock"
            SPIKE_NODE_ROLES_SOCKET="$ORBIT_RUST_NODE_ROLES_SOCKET" SPIKE_HTTP_PORT=18431 \
                SPIKE_NATIVE_DB="$fixture/native.sqlite" SPIKE_TRACE_FAMILY_INGRESS=1 \
                "$bundle/candidate" serve >"$fixture/rust.log" 2>&1 &
            candidate=$!
            for ((attempt=0; attempt<50; attempt++)); do
                [[ ! -S "$ORBIT_RUST_NODE_ROLES_SOCKET" ]] || break
                kill -0 "$candidate" 2>/dev/null || break
                sleep 0.1
            done
            [[ -S "$ORBIT_RUST_NODE_ROLES_SOCKET" ]] || { echo 'RuntimeError: Node roles socket failed to bind' >&2; exit 1; }
            if [[ -x "$bundle/nats-server" ]]; then
                php artisan orbit:engine-consume >"$fixture/engine.log" 2>&1 &
            fi
        fi
        php -S 127.0.0.1:18431 -t public public/index.php >"$fixture/http.log" 2>&1 &
        server=$!
        stop_server() {
            kill "$server" 2>/dev/null || true
            wait "$server" 2>/dev/null || true
            ! kill -0 "$server" 2>/dev/null
        }
        trap stop_server EXIT
        for ((attempt=0; attempt<50; attempt++)); do
            if curl -sS --max-time 1 -o /dev/null http://127.0.0.1:18431/up 2>/dev/null; then
                break
            fi
            sleep 0.1
        done
        if [[ -x "$bundle/nats-server" ]]; then
            auth_port=18431
            for ((attempt=0; attempt<50; attempt++)); do
                if curl -sS --max-time 1 -o /dev/null http://127.0.0.1:"$auth_port"/up 2>/dev/null &&
                    curl -sS --max-time 1 --cacert "$ORBIT_HOME/ca/root.pem" --resolve reverb.orbit:443:127.0.0.4 \
                        -o /dev/null https://reverb.orbit/up 2>/dev/null &&
                    (exec 3<>/dev/tcp/127.0.0.1/18080) 2>/dev/null; then
                    break
                fi
                sleep 0.1
            done
            php "$bundle/subscribe.php" "$fixture" "$auth_port" >"$fixture/subscriber.log" 2>&1 &
            subscriber=$!
            for ((attempt=0; attempt<70; attempt++)); do
                [[ ! -f "$fixture/subscribed" ]] || break
                kill -0 "$subscriber" 2>/dev/null || break
                sleep 0.1
            done
            [[ -f "$fixture/subscribed" ]] || { echo 'RuntimeError: private Reverb subscription failed' >&2; exit 1; }
        fi
        python3 "$bundle/observe.py" "$case_name" "$bundle"
        ;;
    *) exit 2 ;;
esac
