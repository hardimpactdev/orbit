#!/usr/bin/env bash
set -euo pipefail
umask 077

bundle=$(cd -- "$(dirname -- "$0")" && pwd -P)
action=$1
case_name=$2
case "$case_name" in
    role_add|role_converge|role_remove|executor_proof) ;;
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
        if [[ "$case_name" == executor_proof ]]; then
            sudo -n rm -rf --one-file-system -- "$fixture_root"
        else
            rm -rf -- "$fixture_root"
        fi
        [[ ! -e "$fixture_root" ]]
        printf '{"leftovers":0}\n'
        ;;
    pair)
        "$0" run "$case_name" php >"$repo/php.json" 2>"$repo/php.err"
        "$0" run "$case_name" rust >"$repo/rust.json" 2>"$repo/rust.err"
        if [[ "$case_name" == executor_proof ]]; then
            python3 "$bundle/public-probe.py" compare "$repo/php.json" "$repo/rust.json"
        else
            python3 "$bundle/compare.py" "$repo/php.json" "$repo/rust.json" 2>"$repo/compare.err"
        fi
        ;;
    run)
        mkdir -p -- "$fixture"
        source_tree="$repo/source"
        if [[ "$owner" == rust ]]; then
            source_tree="$repo/candidate-source"
        fi
        cp -a --reflink=auto "$source_tree" "$fixture/source"
        if [[ "$case_name" == executor_proof ]]; then
            namespace=(sudo -n unshare -mnpf --kill-child --mount-proc)
        else
            namespace=(unshare -Urnpf --kill-child --mount-proc)
        fi
        timeout --kill-after=5 90 "${namespace[@]}" \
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
        if [[ "$case_name" == executor_proof ]]; then
            mkdir -p "$fixture/run" "$fixture/etc/executor" "$fixture/var/executor"
            chmod 755 "$fixture/run"
            mount --bind "$fixture/run" /run
            mount --bind "$fixture/etc" /etc/orbit
            mount --bind "$fixture/var" /var/lib/orbit
            cp /etc/passwd "$fixture/passwd"
            printf '%s\n' 'orbit-executor-relay:x:65532:65532:Executor relay:/:/usr/sbin/nologin' >>"$fixture/passwd"
            mount --bind "$fixture/passwd" /etc/passwd
            chmod 755 /run
            install -m 755 "$bundle/executor" /run/orbit-executor
            ORBIT_EXECUTOR_SIGNING_KEY="$(php "$bundle/fixture.php" executor-seed "$case_name")"
            export ORBIT_EXECUTOR_SIGNING_KEY ORBIT_EXECUTOR_WAIT_MS=5000 ORBIT_GATEWAY_QUEUE_CONNECTION=executor-fixture-queue
            /run/orbit-executor serve >"$fixture/executor.log" 2>&1 &
            valkey-server --port 16379 --bind 127.0.0.1 --save '' --appendonly no >"$fixture/valkey.log" 2>&1 &
            for ((attempt=0; attempt<50; attempt++)); do
                if [[ -S /run/orbit-executor.sock ]] && (exec 3<>/dev/tcp/127.0.0.1/16379) 2>/dev/null; then break; fi
                sleep 0.1
            done
            [[ -S /run/orbit-executor.sock ]] || { echo 'RuntimeError: Executor socket failed to bind' >&2; exit 1; }
        fi
        export PROOF_OWNER="$owner" PROOF_CASE="$case_name"
        bus_address=127.0.0.4
        if [[ "$case_name" == executor_proof ]]; then
            bus_address=127.0.0.1
        fi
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
                if (exec 3<>/dev/tcp/"$bus_address"/4222) 2>/dev/null; then break; fi
                sleep 0.1
            done
            php "$bundle/fixture.php" bus-setup "$case_name" >"$fixture/bus.log" 2>&1
            source "$bundle/start-reverb.sh"
        elif [[ "$case_name" != role_converge ]]; then
            sed -i "s/'default' => 'null'/'default' => 'log'/" config/broadcasting.php
        fi
        if [[ "$owner" == rust ]]; then
            export ORBIT_RUST_FAMILIES=node_roles ORBIT_RUST_SOCKET="$fixture/roles.sock"
            listen=(SPIKE_NODE_ROLES_SOCKET="$ORBIT_RUST_SOCKET")
            if [[ -x "$bundle/nats-server" ]]; then
                export ORBIT_RUST_DIRECT_BROADCAST=true
                export ORBIT_RUST_BROADCAST_PROJECTOR="$fixture/source/swamp/ansible/files/gateway-web/orbit-gateway-rust-start.php"
            fi
            if [[ "$case_name" == executor_proof ]]; then
                export ORBIT_RUST_FAMILIES=executor
                export ORBIT_RUST_EXECUTOR_PROOF_PROVIDER="$ORBIT_RUST_BROADCAST_PROJECTOR"
                export ORBIT_RUST_EXECUTOR_PROOF_PHP
                ORBIT_RUST_EXECUTOR_PROOF_PHP=$(command -v php)
                export ORBIT_RUST_ENGINE_SOCKET="$fixture/worker.sock"
                listen=(-u ORBIT_EXECUTOR_SIGNING_KEY -u SPIKE_NATS_SEED_FILE -u ORBIT_NATS_SEED -u ORBIT_RUST_BROADCAST_PROJECTOR -u ORBIT_RUST_BROADCAST_PHP -u ORBIT_RUST_EXECUTOR_PROOF_PHP -u ORBIT_RUST_EXECUTOR_PROOF_PROVIDER -u APP_KEY -u APP_PREVIOUS_KEYS ORBIT_RUST_DIRECT_BROADCAST=1 ORBIT_RUST_BUS_ENABLED=1 ORBIT_RUST_LISTEN_SOCKET="$ORBIT_RUST_SOCKET")
            fi
            env "${listen[@]}" SPIKE_HTTP_PORT=18431 \
                SPIKE_NATIVE_DB="$fixture/native.sqlite" SPIKE_TRACE_FAMILY_INGRESS=1 \
                "$bundle/candidate" serve >"$fixture/rust.log" 2>&1 &
            candidate=$!
            for ((attempt=0; attempt<50; attempt++)); do
                [[ ! -S "$ORBIT_RUST_SOCKET" ]] || break
                kill -0 "$candidate" 2>/dev/null || break
                sleep 0.1
            done
            [[ -S "$ORBIT_RUST_SOCKET" ]] || { echo 'RuntimeError: Node roles socket failed to bind' >&2; exit 1; }
            if [[ -x "$bundle/nats-server" ]]; then
                printf 'APP_KEY=%s\n' "$APP_KEY" > .env
                export ORBIT_RUST_BROADCAST_PHP
                ORBIT_RUST_BROADCAST_PHP=$(command -v php)
                export ORBIT_RUST_ENGINE_SOCKET="$fixture/worker.sock" SPIKE_NATS_URL="nats://$bus_address:4222"
                export SPIKE_NATS_SEED_FILE="$fixture/worker.seed"
                php "$bundle/fixture.php" worker-seed "$case_name" >"$SPIKE_NATS_SEED_FILE"
                SPIKE_NATIVE_DB="$fixture/worker.sqlite" ORBIT_TRACE_RECORD_BROADCAST=1 \
                    "$bundle/candidate" engine:worker >"$fixture/worker.log" 2>&1 &
                worker=$!
                for ((attempt=0; attempt<50; attempt++)); do
                    [[ ! -S "$ORBIT_RUST_ENGINE_SOCKET" ]] || break
                    kill -0 "$worker" 2>/dev/null || break
                    sleep 0.1
                done
                [[ -S "$ORBIT_RUST_ENGINE_SOCKET" ]] || { echo 'RuntimeError: Rust broadcast worker failed to bind' >&2; exit 1; }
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
        if [[ "$case_name" == executor_proof ]]; then
            php artisan orbit:agent-view >"$fixture/agent-view.log" 2>&1 &
            php "$bundle/public-agent.php" "$fixture" >"$fixture/agent.log" 2>&1 &
            for ((attempt=0; attempt<100; attempt++)); do
                if [[ -f "$fixture/agent-ready" ]] && php "$bundle/fixture.php" executor-ready "$case_name"; then
                    touch "$fixture/relay-ready"
                    break
                fi
                sleep 0.1
            done
            [[ -f "$fixture/relay-ready" ]] || { echo 'RuntimeError: Agent and Gateway proof subscriptions did not become ready' >&2; exit 1; }
            python3 "$bundle/public-probe.py" run "$fixture"
        else
            python3 "$bundle/observe.py" "$case_name" "$bundle"
        fi
        ;;
    *) exit 2 ;;
esac
