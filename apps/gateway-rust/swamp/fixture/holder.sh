#!/usr/bin/env bash
# The fixture's PID 1, run as root by `fx up` inside private network, mount and PID namespaces
# (`unshare --net --mount --pid --fork --mount-proc`). It brings up the target (fixture/target.sh), the veth, nats-server, the bus tap, engine:consume and serve, then holds the namespaces until `fx down`
# kills it. Killing PID 1 of a PID namespace ends every process in it.
#   holder.sh <fixture folder>
E=$1
HERE=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
. "$HERE/lib.sh"
fail() { echo "holder: $*" >"$E/failed"; exit 1; }

ip link set lo up
mkdir -p "$E/target"
unshare --net --mount --fork bash "$SPIKE_TARGET_SCRIPT" "$E" "$SPIKE_PKG_ROOT" "$SPIKE_AGENT_BIN" "$E/keys/gateway.pub" \
    >"$E/target/out.log" 2>&1 &
for _ in $(seq 1 100); do [[ -s $E/target/pid ]] && break; sleep 0.05; done
[[ -s $E/target/pid ]] || fail "target did not start"
ip link add vh type veth peer name vt netns "$(cat "$E/target/pid")" || fail "veth"
ip addr add 10.231.0.1/30 dev vh
ip link set vh up
touch "$E/target/go"
for _ in $(seq 1 300); do [[ -e $E/target/ready ]] && break; sleep 0.1; done
[[ -e $E/target/ready ]] || fail "target not ready"
# A second source on the harness side (the cases' app-prod), routed by the target over its one link.
ip addr add 10.231.1.1/32 dev vh
in_target ip route add 10.231.1.1/32 dev vt || fail "second source route"

if [[ -n ${FX_FIREWALL_PARITY_BACKEND:-} ]]; then
    if [[ $FX_FIREWALL_PARITY_BACKEND == rust ]]; then
        # The release's Rust units: the listener waits for the manifest the worker stages (managed-rust.sh).
        bash "$HERE/managed-rust.sh" prepare "$E" >>"$E/holder.log" 2>&1 || fail "managed Rust Gateway install"
        setsid bash "$HERE/managed-rust.sh" listener "$E" </dev/null >"$E/rust-api.log" 2>&1 &
        echo $! >"$E/pid/rust-api"
    fi
    as_agent bash "$HERE/../firewall/parity-gateway" "$E" "$FX_FIREWALL_PARITY_BACKEND" || fail "parity Gateway not ready"
else
    launch nats "$E/nats.log" "$SPIKE_NATS_BIN" -a 10.231.0.1 -p 14222 -js -sd "$E/nats"
    for _ in $(seq 1 100); do (exec 3<>/dev/tcp/10.231.0.1/14222) 2>/dev/null && break; sleep 0.1; done
    # bus:tap writes its lines on stdout: they go to their own file.
    setsid setpriv --reuid="$AGENT_UID" --regid="$AGENT_GID" --init-groups env RUST_LOG=warn "$B" bus:tap </dev/null >"$E/tap.jsonl" 2>>"$E/tap.err" &
    echo $! >"$E/pid/tap"
    start_engine engine "$E/engine.log" || fail "engine:consume not ready"
    start_serve || fail "serve not listening"
    for _ in $(seq 1 150); do grep -q "nats bus waits for consumer node-2" "$E/target/executor.log" 2>/dev/null && break; sleep 0.1; done
    grep -q "nats bus waits for consumer node-2" "$E/target/executor.log" || fail "executor did not join the bus"
fi
readlink /proc/$$/ns/net >"$E/netns"
touch "$E/ready"
sleep infinity &
wait
