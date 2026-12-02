# Shared setup for the laravel-rust harnesses: a spike-owned Valkey (own port, directory, PID), a dedicated SQLite file
# with the Gateway schema, a webhook receiver, and check(). Source after setting PORT and HOOK_PORT.
set -uo pipefail
HERE=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
BASE=$HERE/../gateway-rust-queue
mkdir -p /tmp/spike; ROOT=$(mktemp -d "/tmp/spike/${RUN_NAME:-native}.XXXXXX"); chmod 700 "$ROOT"
export DB_DATABASE=$ROOT/gateway.sqlite
. "$BASE/bin/env.sh"
export REDIS_URL=redis://127.0.0.1:$PORT REDIS_DB=2
export ORBIT_RELEASE_ALERT_WEBHOOK_URL=http://127.0.0.1:$HOOK_PORT/hook ORBIT_RELEASE_ALERT_WEBHOOK_SECRET=spike-secret
export SPIKE_NATIVE_BIN=${SPIKE_NATIVE_BIN:-$HERE/target/release/orbit-gateway-laravel-rust-queue}
export SPIKE_PRODUCER_LOG=$ROOT/producer.log
B=$SPIKE_NATIVE_BIN
Q='queues:{orbit-alerts}'
FAILS=0; VK=""; H=""; CHILDREN=()
r() { valkey-cli -p "$PORT" -n 2 "$@"; }
q() { sqlite3 "$DB_DATABASE" "$1"; }
check() { if [[ "$2" == "$3" ]]; then echo "  ok   $1 = $2"; else echo "  FAIL $1 = $2 (expected $3)"; FAILS=$((FAILS + 1)); fi; }
lines() { [[ -f $1 ]] && wc -l <"$1" || echo 0; }
start_valkey() {
    valkey-server --port "$PORT" --bind 127.0.0.1 --dir "$ROOT" --appendonly yes --appendfsync everysec --save '' \
        --maxmemory-policy noeviction >>"$ROOT/valkey.log" 2>&1 &
    VK=$!
    for _ in $(seq 1 40); do
        kill -0 "$VK" 2>/dev/null || { echo "ABORT: valkey $VK exited"; exit 2; }
        local pid; pid=$(valkey-cli -p "$PORT" info server 2>/dev/null | tr -d '\r' | sed -n 's/^process_id://p')
        if [[ -n $pid ]]; then [[ $pid == "$VK" ]] || { echo "ABORT: port $PORT is pid $pid, not $VK"; exit 2; }; return; fi
        sleep 0.25
    done
    echo "ABORT: valkey did not start"; exit 2
}
hook() { python3 "$BASE/bin/webhook.py" "$HOOK_PORT" spike-secret "$ROOT/hook.log" "$@" >>"$ROOT/hook.out" 2>&1 & H=$!; CHILDREN+=("$H"); sleep 0.4; }
cleanup() { for p in "${CHILDREN[@]}"; do kill "$p" 2>/dev/null; done; [[ -n $VK ]] && kill "$VK" 2>/dev/null; wait 2>/dev/null; }
trap cleanup EXIT
[[ -x $B ]] || { echo "ABORT: build $B first"; exit 2; }
start_valkey
(cd "$GATEWAY" && php artisan migrate --force -q) || { echo "ABORT: migrate"; exit 2; }
echo "== evidence in $ROOT; valkey $VK on 127.0.0.1:$PORT db 2 ($(valkey-cli -p "$PORT" config get appendonly | tr '\n' ' ')$(valkey-cli -p "$PORT" config get appendfsync | tr '\n' ' '))"
