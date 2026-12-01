#!/usr/bin/env bash
# The firewall.allow engine round trip, end to end and reproducible: the Rust Gateway admits allow requests over HTTP and MCP,
# signs `ufw.ensure_rule` orders with a test key, and publishes them on a private JetStream bus; the real Orbit executor
# (apps/agent, `orbit-agent execute serve`) verifies and applies each to ufw in a disposable target, and publishes its receipt;
# the Gateway's engine consumer records it and projects the terminal Operation and rule, which operation:show returns.
#
# Isolation: everything runs in private network, mount and PID namespaces (bin/firewall-netns.sh); the target has its own
# network and mount namespaces and an overlay root on a tmpfs (bin/firewall-target.sh). The host's firewall, network and
# files are never changed. Data, keys and subjects are this run's own (an evidence directory under /tmp/spike).
#
# Needs: passwordless sudo, the unpacked ufw/iptables packages (SPIKE_PKG_ROOT), the Gateway-pinned nats-server
# (SPIKE_NATS_BIN), release builds of orbit-agent (apps/agent) and of this app.
#   bin/firewall-e2e.sh
#   SPIKE_MODE=timing SPIKE_TIMING_RUNS=30 [SPIKE_NATIVE_BIN=<another build>] bin/firewall-e2e.sh   like-for-like timing only
set -uo pipefail
HERE=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
REPO=$(cd "$HERE/../.." && pwd)
SPIKE_PKG_ROOT=${SPIKE_PKG_ROOT:-/tmp/spike/tools/root}
SPIKE_NATS_BIN=${SPIKE_NATS_BIN:-/tmp/spike/tools/nats215/nats-server-v2.15.2-linux-amd64/nats-server}
SPIKE_AGENT_BIN=${SPIKE_AGENT_BIN:-$REPO/apps/agent/target/release/orbit-agent}
B=${SPIKE_NATIVE_BIN:-$HERE/target/release/orbit-gateway-laravel-rust-queue}
for f in "$SPIKE_PKG_ROOT/usr/sbin/ufw" "$SPIKE_NATS_BIN" "$SPIKE_AGENT_BIN" "$B"; do [[ -x $f ]] || { echo "ABORT: missing $f"; exit 2; }; done
[[ $("$SPIKE_NATS_BIN" --version) == "nats-server: v2.15.2" ]] || { echo "ABORT: not the pinned nats-server"; exit 2; }
mkdir -p /tmp/spike; E=$(mktemp -d /tmp/spike/firewall.XXXXXX); chmod 0711 "$E"
echo "== evidence in $E"

# This run's Gateway file: the Gateway's migrations, then the private fixtures.
export DB_DATABASE=$E/gateway.sqlite
: >"$DB_DATABASE"
(cd "$REPO/apps/gateway" && DB_DATABASE=$DB_DATABASE php artisan migrate --force -q) || { echo "ABORT: migrate"; exit 2; }
sqlite3 "$DB_DATABASE" <"$HERE/http/firewall-fixtures.sql" || { echo "ABORT: fixtures"; exit 2; }
sqlite3 "$DB_DATABASE" "create table if not exists cache (key varchar not null primary key, value text not null, expiration datetime not null)"

# A test signing key: the Gateway's libsodium secret key (seed and public key) and the public key the executor pins.
mkdir -m 0700 "$E/keys"
openssl genpkey -algorithm ED25519 -outform DER -out "$E/keys/gateway.der" 2>/dev/null
SEED=$(tail -c 32 "$E/keys/gateway.der" | base64 -w0)
PUBLIC=$(openssl pkey -inform DER -in "$E/keys/gateway.der" -pubout -outform DER | tail -c 32 | base64 -w0)
echo "$PUBLIC" >"$E/keys/gateway.pub"
SIGNING=$( (echo "$SEED" | base64 -d; echo "$PUBLIC" | base64 -d) | base64 -w0)
mkdir -m 0700 "$E/nats"
cat >"$E/env.sh" <<ENV
export DB_DATABASE=$DB_DATABASE SPIKE_NATIVE_DB=$E/native.sqlite B=$B
export SPIKE_PKG_ROOT=$SPIKE_PKG_ROOT SPIKE_NATS_BIN=$SPIKE_NATS_BIN SPIKE_AGENT_BIN=$SPIKE_AGENT_BIN
export SPIKE_HTTP_HOST=127.0.0.1 SPIKE_HTTP_PORT=18431 ORBIT_ENGINE_KINDS=firewall.allow ORBIT_EXECUTOR_SIGNING_KEY=$SIGNING
export AGENT_UID=$(id -u) AGENT_GID=$(id -g) HOST_NETNS=$(readlink /proc/self/ns/net)
export SPIKE_MCP_MANIFEST=$REPO/apps/gateway/resources/mcp/tools.json PATH=$PATH:/usr/sbin:/sbin
export SPIKE_MODE=${SPIKE_MODE:-} SPIKE_TIMING_RUNS=${SPIKE_TIMING_RUNS:-20}
ENV
chmod 0600 "$E/env.sh"
chown -R "$(id -u):$(id -g)" "$E"

HOST_UFW_BEFORE=$(ls -d /etc/ufw /usr/sbin/ufw /usr/sbin/iptables 2>&1 | sort)
sudo -n unshare --net --mount --pid --fork --mount-proc bash "$HERE/bin/firewall-netns.sh" "$E"
RESULT=$?
echo "== the host after the run"
HOST_UFW_AFTER=$(ls -d /etc/ufw /usr/sbin/ufw /usr/sbin/iptables 2>&1 | sort)
if [[ "$HOST_UFW_BEFORE" == "$HOST_UFW_AFTER" ]]; then echo "  ok   host files unchanged: $(tr '\n' ';' <<<"$HOST_UFW_AFTER")"; else echo "  FAIL host files changed"; RESULT=1; fi
LEFT=$(pgrep -u "$(id -u)" -f "$E" | wc -l)
if [[ $LEFT == 0 ]]; then echo "  ok   no process of this run is left"; else echo "  FAIL $LEFT processes of this run are left"; RESULT=1; fi
exit $RESULT
