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
        "$0" run "$case_name" php > "$repo/php.json"
        "$0" run "$case_name" rust > "$repo/rust.json"
        python3 "$bundle/compare.py" "$repo/php.json" "$repo/rust.json"
        ;;
    run)
        mkdir -p -- "$fixture"
        cp -a --reflink=auto "$repo/source" "$fixture/source"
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
            export ORBIT_NATS_SEED
            ORBIT_NATS_SEED=$(php "$bundle/fixture.php" seed-bus "$case_name")
            php "$bundle/fixture.php" bus-config "$case_name" >"$fixture/nats.conf"
            "$bundle/nats-server" -c "$fixture/nats.conf" >"$fixture/nats.log" 2>&1 &
            for ((attempt=0; attempt<50; attempt++)); do
                if (exec 3<>/dev/tcp/127.0.0.1/4222) 2>/dev/null; then break; fi
                sleep 0.1
            done
            php "$bundle/fixture.php" bus-setup "$case_name" >"$fixture/bus.log" 2>&1
        fi
        if [[ "$case_name" != role_converge ]]; then
            sed -i "s/'default' => 'null'/'default' => 'log'/" config/broadcasting.php
        fi
        if [[ "$owner" == php ]]; then
            php -S 127.0.0.1:18431 -t public public/index.php >"$fixture/http.log" 2>&1 &
        else
            SPIKE_NODE_ROLES=1 SPIKE_HTTP_PORT=18431 SPIKE_NATIVE_DB="$fixture/native.sqlite" \
                "$bundle/candidate" serve >"$fixture/http.log" 2>&1 &
        fi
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
        python3 "$bundle/observe.py" "$case_name" "$bundle"
        ;;
    *) exit 2 ;;
esac
