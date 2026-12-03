#!/usr/bin/env bash
set -euo pipefail
umask 077

bundle=$(cd -- "$(dirname -- "$0")" && pwd -P)
action=$1
suite=$2
repo=$(dirname -- "$bundle")
[[ "$repo" == /home/orbit/phase1-proof.* && -f "$repo/.swamp.yaml" ]]
fixture_root="$repo/fixture-$suite"
owner=${3:-php}

case "$action" in
    cleanup)
        rm -rf -- "$fixture_root"
        [[ ! -e "$fixture_root" ]]
        printf '{"leftovers":0}\n'
        ;;
    pair)
        "$0" run "$suite" php >"$repo/php.json" 2>"$repo/php.err"
        "$0" run "$suite" rust >"$repo/rust.json" 2>"$repo/rust.err"
        python3 "$bundle/public-probe.py" compare "$suite" "$repo/php.json" "$repo/rust.json" 2>"$repo/compare.err"
        ;;
    run)
        fixture="$fixture_root/$owner"
        mkdir -p -- "$fixture"
        cp -a --reflink=auto "$repo/source" "$fixture/source"
        timeout --kill-after=5 120 unshare -Urnpf --kill-child --mount-proc \
            env -i PATH=/usr/local/bin:/usr/bin:/bin HOME="$fixture" TMPDIR="$fixture" \
            bash "$0" isolated "$suite" "$owner"
        ;;
    isolated)
        fixture="$fixture_root/$owner"
        ip link set lo up
        export ORBIT_HOME="$fixture/orbit" APP_ENV=local APP_DEBUG=false
        export DB_CONNECTION=sqlite DB_DATABASE="$fixture/gateway.sqlite"
        export QUEUE_CONNECTION=gateway ORBIT_GATEWAY_QUEUE_DRIVER=database
        export BROADCAST_CONNECTION=null CACHE_STORE=file SESSION_DRIVER=array LOG_CHANNEL=single
        export ORBIT_GATEWAY_CHECKOUT="$fixture/source/apps/gateway"
        export ORBIT_GATEWAY_WEB="$fixture/web"
        export ORBIT_SWAMP_SSH_PUBLIC_KEY
        ORBIT_SWAMP_SSH_PUBLIC_KEY="ssh-ed25519 $(php -r 'echo base64_encode(pack("N", 11)."ssh-ed25519".pack("N", 32).str_repeat("S", 32));') orbit@swamp"
        export APP_VERSION="aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
        export ORBIT_CLI_RELEASE_STATIC_MANIFEST="$fixture/static-cli-release.json"
        cat >"$ORBIT_CLI_RELEASE_STATIC_MANIFEST" <<'MANIFEST'
{"number":9001,"checksums_url":"https://example.test/checksums.txt","assets":[{"platform":"linux-x86_64","url":"https://example.test/orbit-linux-x86_64","sha256":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"}]}
MANIFEST
        mkdir -p -- "$ORBIT_HOME" "$ORBIT_GATEWAY_WEB/current"
        touch -- "$DB_DATABASE"
        export APP_KEY
        APP_KEY="base64:$(php -r 'echo base64_encode(random_bytes(32));')"
        cd -- "$fixture/source/apps/gateway"
        printf 'APP_KEY=%s\nAPP_VERSION=%s\nORBIT_CLI_RELEASE_STATIC_MANIFEST=%s\nDB_CONNECTION=sqlite\nDB_DATABASE=%s\nORBIT_HOME=%s\nORBIT_GATEWAY_CHECKOUT=%s\nORBIT_GATEWAY_WEB=%s\nORBIT_SWAMP_SSH_PUBLIC_KEY="%s"\n' \
            "$APP_KEY" "$APP_VERSION" "$ORBIT_CLI_RELEASE_STATIC_MANIFEST" "$DB_DATABASE" "$ORBIT_HOME" "$ORBIT_GATEWAY_CHECKOUT" "$ORBIT_GATEWAY_WEB" "$ORBIT_SWAMP_SSH_PUBLIC_KEY" > .env
        php artisan migrate --force --no-interaction >"$fixture/migrate.log" 2>&1
        php "$bundle/public-seed.php" seed "$suite" >"$fixture/seed.json" 2>"$fixture/seed.log" || {
            cat "$fixture/seed.log" "$fixture/seed.json" >&2 || true
            exit 1
        }

        export PROOF_OWNER="$owner" PROOF_CASE="$suite" PROOF_CAPTURE_ALL=1
        php "$bundle/public-seed.php" seed-reverb "$suite" >"$fixture/reverb.env"
        set -a
        source "$fixture/reverb.env"
        set +a
        export ORBIT_NATS_SEED
        ORBIT_NATS_SEED=$(php "$bundle/fixture.php" seed-bus "$suite")
        php "$bundle/fixture.php" bus-config "$suite" >"$fixture/nats.conf"
        "$bundle/nats-server" -c "$fixture/nats.conf" >"$fixture/nats.log" 2>&1 &
        for ((attempt=0; attempt<50; attempt++)); do
            if (exec 3<>/dev/tcp/127.0.0.1/4222) 2>/dev/null; then break; fi
            sleep 0.1
        done
        php "$bundle/fixture.php" bus-setup "$suite" >"$fixture/bus.log" 2>&1

        # Generate an RSA-4096 CA so PublicRoot::load accepts it alongside Reverb TLS.
        mkdir -p "$ORBIT_HOME/ca" "$fixture/reverb/cache" "$fixture/reverb/storage/logs"
        openssl req -x509 -newkey rsa:4096 -nodes -days 1 \
            -subj '/CN=Orbit fixture CA' -addext 'basicConstraints=critical,CA:TRUE' \
            -keyout "$fixture/reverb/ca.key" -out "$ORBIT_HOME/ca/root.pem" >"$fixture/tls.log" 2>&1
        openssl req -new -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes \
            -subj /CN=reverb.orbit -keyout "$fixture/reverb/key.pem" \
            -out "$fixture/reverb/server.csr" >>"$fixture/tls.log" 2>&1
        printf '%s\n' 'basicConstraints=critical,CA:FALSE' 'subjectAltName=DNS:reverb.orbit' 'extendedKeyUsage=serverAuth' \
            >"$fixture/reverb/server.ext"
        openssl x509 -req -days 1 -in "$fixture/reverb/server.csr" -CA "$ORBIT_HOME/ca/root.pem" \
            -CAkey "$fixture/reverb/ca.key" -CAcreateserial -extfile "$fixture/reverb/server.ext" \
            -out "$fixture/reverb/server.pem" >>"$fixture/tls.log" 2>&1
        cat >"$fixture/reverb/Caddyfile" <<CADDY
{
    admin off
    auto_https disable_redirects
    persist_config off
}
https://reverb.orbit {
    bind 127.0.0.4
    tls $fixture/reverb/server.pem $fixture/reverb/key.pem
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

        family=$(python3 "$bundle/public-probe.py" family "$suite")
        export ORBIT_RUST_SOCKET="$fixture/rust.sock"
        export ORBIT_RUST_ENGINE_SOCKET="$fixture/worker.sock"
        export ORBIT_RUST_BROADCAST_PROJECTOR="$fixture/source/swamp/ansible/files/gateway-web/orbit-gateway-rust-start.php"
        export ORBIT_RUST_BROADCAST_PHP
        ORBIT_RUST_BROADCAST_PHP=$(command -v php)
        export ORBIT_RUST_CADDY_PROVIDER="$ORBIT_RUST_BROADCAST_PROJECTOR"
        export ORBIT_RUST_CADDY_PHP="$ORBIT_RUST_BROADCAST_PHP"

        if [[ "$owner" == rust ]]; then
            export ORBIT_RUST_FAMILIES="$family"
            export ORBIT_RUST_DIRECT_BROADCAST=true
            export SPIKE_NATS_URL="nats://127.0.0.1:4222"
            export SPIKE_NATS_SEED_FILE="$fixture/worker.seed"
            php "$bundle/fixture.php" worker-seed "$suite" >"$SPIKE_NATS_SEED_FILE"

            # Keyless public listener: no APP_KEY, no APP_PREVIOUS_KEYS, no CADDY_PROVIDER.
            env -u ORBIT_EXECUTOR_SIGNING_KEY -u SPIKE_NATS_SEED_FILE -u ORBIT_NATS_SEED -u ORBIT_RUST_BROADCAST_PROJECTOR -u ORBIT_RUST_BROADCAST_PHP -u APP_KEY -u APP_PREVIOUS_KEYS -u ORBIT_RUST_CADDY_PROVIDER -u ORBIT_RUST_CADDY_PHP \
                ORBIT_RUST_DIRECT_BROADCAST=1 ORBIT_RUST_BUS_ENABLED=1 ORBIT_RUST_LISTEN_SOCKET="$ORBIT_RUST_SOCKET" \
                SPIKE_HTTP_PORT=18432 SPIKE_NATIVE_DB="$fixture/listener.sqlite" \
                SPIKE_TRACE_FAMILY_INGRESS=1 \
                "$bundle/candidate" serve >"$fixture/rust.log" 2>&1 &
            echo "$!" >"$fixture/rust.pid"
            for ((attempt=0; attempt<50; attempt++)); do
                [[ ! -S "$ORBIT_RUST_SOCKET" ]] || break
                sleep 0.1
            done
            [[ -S "$ORBIT_RUST_SOCKET" ]] || { echo 'Rust listener failed to bind' >&2; cat "$fixture/rust.log" >&2 || true; exit 1; }

            # The deployed release caches Laravel configuration before starting the private PHP providers.
            APP_CONFIG_CACHE="$fixture/worker-config.php" php artisan config:cache --no-interaction --quiet
            APP_CONFIG_CACHE="$fixture/worker-config.php" SPIKE_NATIVE_DB="$fixture/worker.sqlite" ORBIT_TRACE_RECORD_BROADCAST=1 \
                "$bundle/candidate" engine:worker >"$fixture/worker.log" 2>&1 &
            echo "$!" >"$fixture/worker.pid"
            for ((attempt=0; attempt<50; attempt++)); do
                [[ ! -S "$ORBIT_RUST_ENGINE_SOCKET" ]] || break
                sleep 0.1
            done
            [[ -S "$ORBIT_RUST_ENGINE_SOCKET" ]] || { echo 'Rust worker failed to bind' >&2; cat "$fixture/worker.log" >&2 || true; exit 1; }
            php artisan orbit:engine-consume >"$fixture/engine.log" 2>&1 &
        else
            export ORBIT_RUST_FAMILIES=""
            export ORBIT_RUST_DIRECT_BROADCAST=false
        fi

        # Start ordinary PHP Gateway HTTP server (supports switchback via config file reload!).
        printf '%s\n' "${ORBIT_RUST_FAMILIES}" >"$fixture/active-families"
        php -S 127.0.0.1:18431 -t public public/index.php >"$fixture/http.log" 2>&1 &
        echo "$!" >"$fixture/php.pid"
        for ((attempt=0; attempt<50; attempt++)); do
            if curl -sS --max-time 1 -o /dev/null http://127.0.0.1:18431/up 2>/dev/null &&
                curl -sS --max-time 1 --cacert "$ORBIT_HOME/ca/root.pem" --resolve reverb.orbit:443:127.0.0.4 \
                    -o /dev/null https://reverb.orbit/up 2>/dev/null &&
                (exec 3<>/dev/tcp/127.0.0.1/18080) 2>/dev/null; then
                break
            fi
            sleep 0.1
        done

        php "$bundle/subscribe.php" "$fixture" 18431 >"$fixture/subscribe.log" 2>&1 &
        for ((attempt=0; attempt<50; attempt++)); do
            [[ ! -e "$fixture/subscribed" ]] || break
            sleep 0.1
        done
        [[ -e "$fixture/subscribed" ]] || {
            echo 'Reverb subscriber failed to subscribe' >&2
            cat "$fixture/subscribe.log" >&2 || true
            cat "$fixture/reverb.log" >&2 || true
            cat "$fixture/caddy.log" >&2 || true
            exit 1
        }

        python3 "$bundle/public-probe.py" run "$suite" "$bundle" "$fixture"
        ;;
    *)
        exit 2
        ;;
esac
