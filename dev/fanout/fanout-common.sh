# shellcheck shell=bash
# shellcheck disable=SC2034 # the variables are the sourcing scripts' settings and results
# Shared by orbit-base.sh and orbit-clone.sh: the stopped Orbit fan-out base, its clones, and the steps both run inside a
# container that holds Orbit's inner fleet (gateway, app-dev, app-prod).
#
# Run on Beast, Shark or Sabre as a user in incus-admin. Host records live in $FANOUT_STATE (default
# /var/lib/orbit-migration/orbit): base.json (the base snapshots, newest last, with the orbit commit each holds) and
# clones.json (the clones: name, address, base snapshot, created). fanout-state.py reads and writes them.

set -euo pipefail

FANOUT_HERE=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
PROG=${PROG:-$(basename "$0")}

# ---- the hosts: one table of LAN addresses, for every script --------------------------------------------------------
# Hosts are reached by their LAN address only, from Beast, Shark, Sabre or the Mac: host names do not resolve everywhere, and
# a WireGuard address is never used. FANOUT_LAN_<HOST> overrides one address (tests). Scripts that need only these functions
# source this file with FANOUT_HOSTS_ONLY=1.
FANOUT_LAN_TABLE="beast=192.168.6.20 shark=192.168.6.40 sabre=192.168.6.30"

fanout_lan() { # fanout_lan <host>: the host's LAN address, or exit 2
  local pair v
  v="FANOUT_LAN_$(printf '%s' "$1" | tr '[:lower:]' '[:upper:]')"
  if [ -n "${!v:-}" ]; then printf '%s\n' "${!v}"; return 0; fi
  for pair in $FANOUT_LAN_TABLE; do
    [ "${pair%%=*}" != "$1" ] || { printf '%s\n' "${pair#*=}"; return 0; }
  done
  echo "${PROG}: unknown host '$1': use beast, shark or sabre" >&2
  exit 2
}

# The table's host this machine is (one of its addresses is that host's LAN address), else its short name if that is in the
# table, else nothing (the Mac).
fanout_self() {
  local pair addrs
  if command -v ip >/dev/null 2>&1; then addrs=$(ip -4 -o addr show 2>/dev/null | awk '{ print $4 }' | sed 's,/.*,,' || true)
  else addrs=$(ifconfig 2>/dev/null | awk '$1 == "inet" { print $2 }' || true); fi
  for pair in $FANOUT_LAN_TABLE; do
    grep -qxF "$(fanout_lan "${pair%%=*}")" <<<"$addrs" && { printf '%s\n' "${pair%%=*}"; return 0; }
  done
  pair=$(hostname -s 2>/dev/null || hostname)
  case " $FANOUT_LAN_TABLE " in *" $pair="*) printf '%s\n' "$pair" ;; esac
  return 0
}

fanout_is_here() { [ "$1" = "$(fanout_self)" ]; }

# fanout_lan_route <host>: the host's LAN address, after checking that this machine's route to it leaves on the LAN. A route
# over the orbit/wg interface (utun on the Mac) is refused with exit 2.
fanout_lan_route() {
  local lan route dev
  lan=$(fanout_lan "$1")
  if command -v ip >/dev/null 2>&1; then
    route=$(ip -o route get "$lan" 2>&1) || { echo "${PROG}: no route to $1 ($lan): $route" >&2; exit 2; }
    dev=$(grep -o 'dev [^ ]*' <<<"$route" | head -1); dev=${dev#dev }
  else
    route=$(route -n get "$lan" 2>&1) || { echo "${PROG}: no route to $1 ($lan): $route" >&2; exit 2; }
    dev=$(awk '$1 == "interface:" { print $2 }' <<<"$route")
  fi
  case "$dev" in
    orbit* | wg* | utun*) echo "${PROG}: the route to $1 ($lan) goes over $dev (WireGuard); hosts are reached over the LAN only" >&2; exit 2 ;;
  esac
  printf '%s\n' "$lan"
}

# fanout_ssh <host> <ssh args...>: ssh to the host's LAN address after the route check.
fanout_ssh() {
  local lan
  lan=$(fanout_lan_route "$1") || exit 2
  shift
  ssh -o BatchMode=yes -o ServerAliveInterval=30 -o ConnectTimeout=10 "$lan" "$@"
}

[ "${FANOUT_HOSTS_ONLY:-0}" != 1 ] || return 0
# The host profile: FANOUT_HOST is beast, shark or sabre (default: this host's short name, else beast). Each host keeps its
# own base, registry and clone addresses (the top of its own orbitinst0 /24). Sabre never builds (prebuilt runtime only).
if [ -z "${FANOUT_HOST:-}" ]; then
  FANOUT_HOST=$(fanout_self)
  FANOUT_HOST=${FANOUT_HOST:-beast}
fi
case "$FANOUT_HOST" in
  beast) HOST_NO_BUILD=0 ;;
  shark) HOST_NO_BUILD=0 ;;
  sabre) HOST_NO_BUILD=1 ;;
  *) echo "${PROG}: FANOUT_HOST=$FANOUT_HOST: use beast, shark or sabre" >&2; exit 1 ;;
esac
# The guard and the slots read the host's short name.
MIGRATION_HOST=$FANOUT_HOST
NO_BUILD="${FANOUT_NO_BUILD:-$HOST_NO_BUILD}"
PROJECT="${FANOUT_PROJECT:-orbit-instances-nested}"
POOL="${FANOUT_POOL:-orbit-instances}"
NETWORK="${FANOUT_NETWORK:-orbitinst0}"
PROXY_ACL="${FANOUT_PROXY_ACL:-orbit-instances}"
STATE="${FANOUT_STATE:-/var/lib/orbit-migration/orbit}"
# Earlier registries ($MIG_STATE and every */clones.json under it): their clone addresses stay reserved so new clones never
# collide.
MIG_STATE="${MIGRATION_STATE:-/var/lib/orbit-migration}"
BASE="${FANOUT_BASE:-orbit-base}"
# The base's memory, swap, root disk and inner volume limits, which every clone copies. The inner guests' sizes are in
# inner-setup.sh; the inner app-prod takes 28 GiB so a production deploy passes Orbit's capacity check beside a running
# release. Limits are ceilings shared with the host, not reservations: the guard's memory floor keeps the host safe.
BASE_MEMORY=32GiB
BASE_SWAP=12GiB
BASE_ROOT_SIZE="${FANOUT_BASE_ROOT_SIZE:-50GiB}"
INNER_VOLUME_SIZE="${FANOUT_INNER_VOLUME_SIZE:-60GiB}"
# The install prefix, domain suffix, inner proxy address and no-proxy list of the inner fleet (inner-setup.sh).
# Inner guests always use the container's oe-nested gateway ($INNER_PROXY:3128), DNATed to the host bridge proxy, so
# inner guests never collide with any host's orbitinst0 subnet (including Beast and Sabre sharing 10.253.2.1/24).
INNER_NAME_PREFIX="${FANOUT_INNER_PREFIX:-orbit}"
INNER_DOMAIN_SUFFIX=test
INNER_PROXY=10.232.2.1
INNER_NO_PROXY=localhost,127.0.0.1,::1,10.232.2.0/24
# The standalone Ubuntu 26.04 container whose rootfs seeds orbit-base on Beast (read only; never a live Orbit Instance).
SOURCE_INSTANCE="${FANOUT_SOURCE:-}"
ORBIT_REPO="${FANOUT_ORBIT_REPO:-https://github.com/hardimpactdev/orbit.git}"
ORBIT_BRANCH="${FANOUT_ORBIT_BRANCH:-main}"
WORKSPACE=/srv/workspace
RUNTIME_DIR=/srv/orbit-runtime
AGENT_DIR=/srv/orbit-agent
RUNTIME_REFRESH=/usr/local/sbin/orbit-runtime-refresh
FLEET_TOOL=/usr/local/sbin/fanout-fleet
INNER_GUESTS=(gateway app-dev app-prod)
INNER_HUB=gateway
INNER_HUB_ADDRESS=10.232.2.11
INNER_WIREGUARD_CIDR=10.232.2.0/24
# The HTTP origin the inner Hub tells its nodes: where ORBIT_LISTEN of inner-setup.sh serves it.
INNER_HUB_URL="http://$INNER_HUB_ADDRESS:8080"
INNER_REALTIME_URL="wss://$INNER_HUB_ADDRESS:8443"
INNER_NATS_WS_PEM=/etc/nats/ws.pem
HUB_URL="${FANOUT_HUB_URL:-http://$INNER_HUB_ADDRESS:8080}"
# The base's own record and fence marker on disk: a clone can say which base it came from.
BASE_RECORD=/etc/orbit/orbit-fanout-base.json
FENCE_MARKER=/etc/orbit/orbit-fanout
# Files inside an outer container that may hold an earlier host bridge IP.
REBIND_FILES="/etc/systemd/system/orbit-mail-2525.service /etc/systemd/system/orbit-mail-1025.service /etc/systemd/system.conf.d/90-orbit-runtime.conf /etc/systemd/system.conf.d/99-orbit-node-services.conf /etc/apt/apt.conf.d/90orbit-egress /etc/nftables.conf /etc/profile.d/99-orbit-node-services.sh /etc/profile.d/90-orbit-runtime.sh"
TAG=user.fanout-clone
# The Rust inputs of the runtime: a runtime built from another commit is stale when these differ. The Hub and the message bus
# share the crates in contracts/.
RUNTIME_SOURCES=(crates contracts Cargo.toml Cargo.lock rust-toolchain.toml)
# The message bus's unit in the checkout, there since the Hub has `bus-config`.
BUS_UNIT_SOURCE=crates/agent/assets/systemd/orbit-bus.service
DRY_RUN=${DRY_RUN:-0}

die() { echo "$PROG: $*" >&2; exit 1; }
say() { echo "[$PROG] $*"; }
warn() { echo "[$PROG] WARNING: $*" >&2; }
now_utc() { date -u +%Y-%m-%dT%H:%M:%SZ; }
# Every change goes through run (or run_in for stdin), so --dry-run prints it instead.
show() { printf '+'; [ "$1" = inc ] && { printf ' incus --project %q' "$PROJECT"; shift; }; printf ' %q' "$@"; }
run() {
  if [ "$DRY_RUN" = 1 ]; then show "$@"; printf '\n'; else "$@"; fi
}
run_in() { # run_in <stdin-text> cmd...
  local input=$1; shift
  if [ "$DRY_RUN" = 1 ]; then show "$@"; printf ' <<<(%s lines)\n' "$(printf '%s\n' "$input" | wc -l)"; else printf '%s\n' "$input" | "$@"; fi
}
inc() { incus --project "$PROJECT" "$@"; }
# A command in a container as root. Standard input is closed: `incus exec` reads it, and it would eat a caller's here-doc.
cx() { local ct=$1; shift; inc exec --force-noninteractive "$ct" -- "$@" </dev/null; }
# A command in a container as agent with its groups (runuser), a login shell (the runtime mount's PATH: cargo, rustc), in a
# working directory. The command comes in as arguments, never spliced into text.
# shellcheck disable=SC2016 # expanded by the container's bash
AGENT_SCRIPT='cd "$1" || exit 1; shift; exec "$@"'
as_agent() {
  local ct=$1 cwd=$2; shift 2
  inc exec --force-noninteractive "$ct" -- runuser -u agent -- bash -lc "$AGENT_SCRIPT" fanout "$cwd" "$@" </dev/null
}
# A command in an inner guest, as root.
ig() { local ct=$1 guest=$2; shift 2; cx "$ct" incus exec "$guest" -- "$@"; }

exists_container() { inc info "$1" >/dev/null 2>&1; }
exists_volume() { inc storage volume show "$POOL" "$1" >/dev/null 2>&1; }
exists_acl() { incus network acl show "$1" >/dev/null 2>&1; }
status_of() { inc list "^$1\$" -c s -f csv 2>/dev/null | head -1; }
inner_volume_of() { inc config device get "$1" inner-pool source; }

gitx() {
  if command -v gh >/dev/null 2>&1; then
    GIT_TERMINAL_PROMPT=0 git -c "credential.helper=!gh auth git-credential" "$@"
  else
    GIT_TERMINAL_PROMPT=0 git "$@"
  fi
}
remote_head() { gitx ls-remote "$1" "refs/heads/$2" 2>/dev/null | awk 'NR == 1 { print $1 }'; }

# ---- host records --------------------------------------------------------------------------------------------------

mstate() { python3 "$FANOUT_HERE/fanout-state.py" "$1" "$STATE" "${@:2}"; }

# The state folder lives under the weekend's /var/lib/orbit-migration, which the host user owns: no sudo.
state_ready() {
  [ -d "$STATE" ] && [ -w "$STATE" ] && return 0
  if [ "$DRY_RUN" = 1 ]; then say "dry run: would create $STATE"; return 0; fi
  mkdir -p "$STATE" 2>/dev/null || die "cannot create $STATE: run 'sudo install -d -m 0775 -o $(id -un) $(dirname "$STATE")' once (the weekend's state folder)"
  [ -w "$STATE" ] || die "$STATE is not writable by $(id -un)"
}

# One writer at a time for the records, snapshot publication and clone allocation. The weekend's lock file is the same one,
# so a fan-out clone and a migration clone never take the same slot or address at once.
with_lock() {
  [ "$DRY_RUN" = 1 ] && return 0
  state_ready
  if [ -d "$MIG_STATE" ] && [ -w "$MIG_STATE" ]; then exec 9>"$MIG_STATE/lock"; else exec 9>"$STATE/lock"; fi
  command -v flock >/dev/null 2>&1 || return 0
  flock -w "${1:-900}" 9 || die "another migration or fan-out script holds the host lock"
}

release_lock() { [ "$DRY_RUN" = 1 ] || exec 9>&-; }

# The capacity rule: Beast 6, Shark 4, Sabre 2 running containers, counting every
# running base (mig-base, orbit-base) and every clone of any family, in every Incus project.
clone_usage() {
  local cap rows running count
  case "$FANOUT_HOST" in
    beast) cap=6 ;;
    shark) cap=4 ;;
    sabre) cap=2 ;;
  esac
  cap=${FANOUT_CLONE_CAP:-$cap}
  rows=$(incus list --format csv --all-projects -c ns,user.migration-clone.base,user.fanout-clone.base) || return
  running=$(awk -F, \
    '$2 ~ /^(RUNNING|STARTING|FREEZING|FROZEN)$/ && ($1 ~ /^mig-/ || $1 == "orbit-base" || $3 != "" || $4 != "") {print $1}' <<<"$rows")
  count=$(printf '%s' "$running" | grep -c . || true)
  printf '%s %s\n' "$count" "$cap"
  printf '%s\n' "$running"
}

base_snapshots_at() {
  incus query "/1.0/instances/$BASE/snapshots?recursion=1&project=$PROJECT" 2>/dev/null \
    | python3 -c 'import json,sys; [print(s["name"] + "@" + s.get("created_at","")[:19] + "Z") for s in json.load(sys.stdin)]' \
    || inc snapshot list "$BASE" -f csv -c n
}
base_snapshots() { base_snapshots_at | sed 's/@.*//' | grep '^base-' || true; }

# The snapshots clones were made from: every clone container's key (stopped ones too) and the registry.
snapshots_in_use() {
  {
    incus query "/1.0/instances?recursion=1&project=$PROJECT" | python3 -c '
import json, sys
for i in json.load(sys.stdin):
    c = i.get("config", {})
    if c.get("user.fanout-clone.base") == sys.argv[1] and c.get("user.fanout-clone.snapshot"):
        print(c["user.fanout-clone.snapshot"])' "$BASE"
    mstate registry-snapshots 2>/dev/null || true
  } | sort -u
}

newest_snapshot() {
  local snap
  snap=$(mstate manifest-newest 2>/dev/null || true)
  if [ -n "$snap" ] && inc snapshot show "$BASE" "$snap" >/dev/null 2>&1; then echo "$snap"; return; fi
  base_snapshots | sort | tail -1
}

# ---- outer container networking & local Rust toolchain ------------------------------------------------------------

# Installs and activates the inner-fleet proxy DNAT unit in <ct>: forwards $INNER_PROXY:3128 from oe-nested to <bridge_ip>:3128.
inner_proxy_dnat() { # inner_proxy_dnat <ct> <bridge_ip>
  local ct=$1 bridge_ip=$2 nft unit
  nft="table ip fanout_inner_proxy
delete table ip fanout_inner_proxy
table ip fanout_inner_proxy {
  chain prerouting {
    type nat hook prerouting priority dstnat; policy accept;
    iifname \"oe-nested\" ip daddr $INNER_PROXY tcp dport 3128 dnat to $bridge_ip:3128
  }
}"
  unit="[Unit]
Description=Orbit fan-out: forward inner fleet proxy $INNER_PROXY:3128 to host $bridge_ip:3128
After=nftables.service network-online.target
Wants=network-online.target

[Service]
Type=oneshot
RemainAfterExit=yes
ExecStart=/usr/sbin/nft -f /etc/orbit/fanout-inner-proxy.nft

[Install]
WantedBy=multi-user.target"
  # shellcheck disable=SC2016 # expanded in the container
  cx "$ct" sh -c 'set -e; mkdir -p /etc/orbit
    printf "%s\n" "$1" > /etc/orbit/fanout-inner-proxy.nft
    printf "%s\n" "$2" > /etc/systemd/system/fanout-inner-proxy.service
    systemctl daemon-reload; systemctl enable --quiet fanout-inner-proxy.service; nft -f /etc/orbit/fanout-inner-proxy.nft
    nft list table ip fanout_inner_proxy | grep -q "dnat to $3:3128"' dnat "$nft" "$unit" "$bridge_ip" \
    || die "cannot set the inner proxy DNAT in $ct"
  say "$ct: inner proxy $INNER_PROXY:3128 -> $bridge_ip:3128"
}

# Rebinds <old_ip> (or the current proxy IP in 90orbit-egress) to <new_ip> in outer container files, refreshes systemd's
# live environment proxy variables, and ensures fanout-inner-proxy.service DNATs to <new_ip>:3128.
outer_proxy_rebind() { # outer_proxy_rebind <ct> <new_ip> [old_ip]
  local ct=$1 new_ip=$2 old_ip=${3:-} np
  if [ -z "$old_ip" ]; then
    old_ip=$(cx "$ct" sed -nE 's|.*http://([0-9]+\.[0-9]+\.[0-9]+\.[0-9]+):3128.*|\1|p' /etc/apt/apt.conf.d/90orbit-egress 2>/dev/null | head -1 || true)
  fi
  if [ -n "$old_ip" ] && [ "$old_ip" != "$new_ip" ]; then
    # shellcheck disable=SC2016,SC2086 # expanded in the container; one word per file
    cx "$ct" sh -c 'set -e; old=$1; new=$2; shift 2
      for f in "$@"; do [ ! -f "$f" ] || sed -i -E "s/$old([^0-9]|\$)/$new\1/g" "$f"; done
      if grep -lsE "$old([^0-9]|\$)" "$@"; then echo "still bound to old bridge $old (above)" >&2; exit 1; fi' \
      rebind "${old_ip//./\\.}" "$new_ip" $REBIND_FILES \
      || die "cannot rebind $old_ip to $new_ip in $ct"
    say "$ct: outer proxy files rebound $old_ip -> $new_ip"
  fi
  np="localhost,127.0.0.1,::1,$new_ip,10.45.0.1,10.45.0.0/24,10.232.2.0/24"
  cx "$ct" systemctl set-environment \
    "HTTP_PROXY=http://$new_ip:3128" "HTTPS_PROXY=http://$new_ip:3128" \
    "http_proxy=http://$new_ip:3128" "https_proxy=http://$new_ip:3128" \
    "NO_PROXY=$np" "no_proxy=$np" || true
  inner_proxy_dnat "$ct" "$new_ip"
}

# Ensures the pinned Rust toolchain from /srv/workspace/rust-toolchain.toml is installed locally for `agent`
# (independent of the host's /opt/orbit-runtime mount, which ships web runtimes only).
# shellcheck disable=SC2016 # expanded in the container
RUST_ENSURE_SH='set -euo pipefail
channel=$(sed -nE '\''s/^[[:space:]]*channel[[:space:]]*=[[:space:]]*"([^"]+)".*/\1/p'\'' /srv/workspace/rust-toolchain.toml | head -1)
[ -n "$channel" ] || { echo "cannot read channel from /srv/workspace/rust-toolchain.toml" >&2; exit 1; }
cat > /etc/profile.d/95-orbit-rust.sh <<'\''PROF'\''
# Managed by Orbit fan-out: container-local Rust toolchain for agent.
export PATH="/home/agent/.cargo/bin:$PATH"
PROF
chmod 0644 /etc/profile.d/95-orbit-rust.sh
runuser -u agent -- bash -lc '\''
  set -euo pipefail
  channel=$1
  if [ ! -x "$HOME/.cargo/bin/rustup" ]; then
    curl --proto "=https" --tlsv1.2 -fsSL https://sh.rustup.rs \
      | sh -s -- -y --profile minimal --default-toolchain "$channel" --component rustfmt,clippy
  fi
  export PATH="$HOME/.cargo/bin:$PATH"
  if ! rustup toolchain list | grep -q "^${channel}-"; then
    rustup toolchain install "$channel" --profile minimal --component rustfmt,clippy
  fi
  rustup default "$channel" >/dev/null
  rustc --version
  cargo --version
'\'' rust-ensure "$channel"'
rust_toolchain_ensure() { # rust_toolchain_ensure <ct>
  local ct=$1
  if [ "$DRY_RUN" = 1 ]; then say "dry run: would ensure Rust toolchain in $ct"; return 0; fi
  cx "$ct" bash -c "$RUST_ENSURE_SH" | sed "s/^/[$PROG] $ct rust: /" \
    || die "cannot ensure the Rust toolchain in $ct"
}

# ---- inside a container with Orbit's inner fleet ------------------------------------------------------------------

# Probe from the serving guest. A base refresh first checks that the current runtime boots, then checks API readiness
# after it installs the updated runtime. A runtime with orbit-bus is ready once the Hub can use that bus, whatever its status
# says of NATS. Only one from before the bus needs NATS there.
# Arguments: $1 the Hub's URL, $2 boot or ready, $3 the runtime's orbit-bus.
# shellcheck disable=SC2016 # expanded in the container
HUB_HEALTH_SH='set -e; url=$1; bus=${3:-/opt/orbit-runtime/current/bin/orbit-bus}
h=$(curl -sS --noproxy "*" -m 5 -o /dev/null -w "%{http_code}" "$url/health") || h=none
[ "$h" = 200 ] || { echo "health $h"; exit 1; }
[ "$2" != boot ] || { echo "health 200"; exit 0; }
# A base runtime from before /hub/status serves the same status at /gateway/status.
c=$(curl -sS --noproxy "*" -m 5 -o /dev/null -w "%{http_code}" "$url/api/v1/hub/status") || c=none
p=hub; [ "$c" != 404 ] || p=gateway
s=$(curl -fsS --noproxy "*" -m 5 "$url/api/v1/$p/status") || { echo "status unreachable"; exit 1; }
r=
[ ! -x "$bus" ] || r=$(curl -fsS --noproxy "*" -m 5 "$url/api/v1/realtime") || { echo "realtime unreachable"; exit 1; }
printf "%s\n%s\n" "$s" "$r" | python3 -c "
import json, sys
status, realtime = sys.stdin.read().split(\"\\n\")[:2]
d = json.loads(status)[\"data\"]
if realtime:
    bus = json.loads(realtime)[\"data\"].get(\"bus\") or {}
    up = bool(bus.get(\"endpoints\") and bus.get(\"root\"))
    said = \"message bus \" + (\"usable\" if up else \"not usable\")
else:
    up = d.get(\"nats_connected\") is True
    said = \"nats_connected %s\" % d.get(\"nats_connected\")
print(\"health 200, database_ok %s, %s, version %s\" % (d.get(\"database_ok\"), said, d.get(\"version\")))
sys.exit(0 if d.get(\"database_ok\") is True and up else 1)"'
hub_health() { ig "$1" "$INNER_HUB" bash -c "$HUB_HEALTH_SH" health "$HUB_URL" "${2:-ready}"; }

# The inner orbit-hub unit restarts every 2 s, but systemd's default start limit (5 starts in 10 s) gives up when NATS
# needs longer on a cold boot. It also runs under ProtectSystem=strict and writes temporary known_hosts files under /tmp
# during SSH bootstrap (node:add). Keep both settings in one idempotent drop-in.
# shellcheck disable=SC2016 # expanded in the inner guest
HUB_UNIT_FIX='set -e; d=/etc/systemd/system/orbit-hub.service.d; f=$d/zz-fanout-start-limit.conf
want=$(printf "[Unit]\nStartLimitIntervalSec=0\n\n[Service]\nReadWritePaths=/tmp\n")
mkdir -p "$d"
if [ ! -f "$f" ] || [ "$(cat "$f")" != "$want" ]; then
  printf "%s\n" "$want" > "$f"
  systemctl daemon-reload
  systemctl try-restart orbit-hub
  echo "drop-in updated"
fi
if systemctl is-failed --quiet orbit-hub; then systemctl reset-failed orbit-hub; systemctl start orbit-hub; echo "restarted"; fi'
hub_unit_fix() { ig "$1" "$INNER_HUB" sh -c "$HUB_UNIT_FIX" | sed "s/^/[$PROG] $1 inner gateway: /"; }

# Waits for the container's systemd, the inner guests and a healthy inner Hub.
wait_outer_systemd() {
  local ct=$1 i
  for ((i = 0; i < 60; i++)); do
    cx "$ct" systemctl is-system-running 2>/dev/null | grep -qE 'running|degraded' && return 0
    sleep 2
  done
  die "systemd in $ct did not reach running/degraded within 120s"
}

# When the Hub stays down, repairs once what can keep it down: the journals first, because NATS JetStream does not start on
# a full inner volume, whatever else is repaired.
wait_fleet() {
  local ct=$1 bound=${2:-240} phase=${3:-ready} out="" started=$SECONDS fixed=0
  say "waiting for systemd and the inner fleet in $ct"
  wait_outer_systemd "$ct"
  while ((SECONDS - started < bound)); do
    out=$(hub_health "$ct" "$phase" 2>&1) && break
    if [ "$fixed" = 0 ] && ((SECONDS - started > 30)); then
      fleet_journals "$ct" || warn "the inner guests' journals in $ct are not all capped"
      hub_env_ensure "$ct" || true
      hub_db_ready "$ct" || true
      nats_auth_ensure "$ct" || true
      hub_unit_fix "$ct" || true
      bus_restart "$ct" || true
      fixed=1
    fi
    sleep 3
  done
  hub_health "$ct" "$phase" >/dev/null 2>&1 || die "the inner Hub in $ct is not healthy within ${bound}s (last: ${out:-none})"
  say "inner fleet ready in $((SECONDS - started))s: $out"
}

# Brings the container's orbit checkout to <ref> from origin (default: main at origin/main). Refuses local changes to
# tracked files unless DISCARD_LOCAL=1 (the seed: a copy of another checkout). Sets WS_OLD and WS_NEW.
sync_workspace() { # sync_workspace <ct> [ref]
  local ct=$1 ref=${2:-$ORBIT_BRANCH} dirty
  as_agent "$ct" "$WORKSPACE" git remote get-url origin >/dev/null 2>&1 \
    || run as_agent "$ct" "$WORKSPACE" git remote add origin "$ORBIT_REPO"
  [ "$(as_agent "$ct" "$WORKSPACE" git remote get-url origin)" = "$ORBIT_REPO" ] \
    || run as_agent "$ct" "$WORKSPACE" git remote set-url origin "$ORBIT_REPO"
  WS_OLD=$(as_agent "$ct" "$WORKSPACE" git rev-parse HEAD) || die "cannot read $WORKSPACE HEAD in $ct"
  dirty=$(as_agent "$ct" "$WORKSPACE" git status --porcelain --untracked-files=no)
  if [ -n "$dirty" ]; then
    [ "${DISCARD_LOCAL:-0}" = 1 ] || die "REFUSED: $ct:$WORKSPACE has local changes to tracked files:
$dirty"
    warn "$ct:$WORKSPACE: discarding local changes to tracked files (a copy; the source keeps them)"
  fi
  run as_agent "$ct" "$WORKSPACE" git fetch -q origin || die "cannot fetch origin in $ct (egress through the host proxy?)"
  if [[ "$ref" =~ ^[0-9a-f]{40}$ ]]; then
    run as_agent "$ct" "$WORKSPACE" git checkout -q -f --detach "$ref" || die "cannot check out $ref in $ct"
  else
    run as_agent "$ct" "$WORKSPACE" git fetch -q origin "+refs/heads/$ref:refs/remotes/origin/$ref" || die "cannot fetch $ref in $ct"
    run as_agent "$ct" "$WORKSPACE" git checkout -q -f -B "$ref" "origin/$ref" || die "cannot check out $ref in $ct"
    run as_agent "$ct" "$WORKSPACE" git branch -q --set-upstream-to "origin/$ref" "$ref"
  fi
  WS_NEW=$(as_agent "$ct" "$WORKSPACE" git rev-parse HEAD)
  say "$ct: $WORKSPACE at $ref ${WS_NEW:0:12} (was ${WS_OLD:0:12})"
}

# The commit the inner fleet's runtime was built from (VERSION in $RUNTIME_DIR/current).
runtime_commit() { cx "$1" sed -n 's/^commit=//p' "$RUNTIME_DIR/current/VERSION" 2>/dev/null || true; }
runtime_id() { cx "$1" readlink "$RUNTIME_DIR/current" 2>/dev/null || true; }
# Whether the runtime's Hub can run beside the message bus and has none: it is from before the fleet had one.
# shellcheck disable=SC2016 # expanded in the container
runtime_lacks_bus() { cx "$1" sh -c 'cd "$1/current/bin" && [ ! -e orbit-bus ] && LC_ALL=C grep -aqF bus-config orbit-hub' bus "$RUNTIME_DIR" 2>/dev/null; }

# Whether the runtime fits HEAD: built from HEAD, or from a commit with the same Rust inputs. Prints the reason when not.
runtime_stale_reason() { # runtime_stale_reason <ct>
  local ct=$1 built head
  built=$(runtime_commit "$ct")
  head=$(as_agent "$ct" "$WORKSPACE" git rev-parse HEAD)
  [ -n "$built" ] || { echo "no runtime VERSION in $ct"; return; }
  ! runtime_lacks_bus "$ct" || { echo "the runtime has no orbit-bus beside its Hub"; return; }
  [ "$built" = "$head" ] && return 0
  as_agent "$ct" "$WORKSPACE" git cat-file -e "$built^{commit}" 2>/dev/null || { echo "runtime commit ${built:0:12} unknown to the checkout"; return; }
  as_agent "$ct" "$WORKSPACE" git diff --quiet "$built" "$head" -- "${RUNTIME_SOURCES[@]}" \
    || echo "runtime built from ${built:0:12}, HEAD ${head:0:12} changes ${RUNTIME_SOURCES[*]}"
}

# The release build of HEAD (Hub, agent and, where HEAD has it, the message bus) as agent in the container, under the host's cargo slots and guard, then the
# runtime folder switched and the inner services restarted (orbit-runtime-refresh). Skipped when the runtime fits HEAD.
# A publish of HEAD that was cut off, or never proved, runs again from the binaries it had: VERSION moves first, so a
# runtime that fits HEAD can still miss its agent or its restarts.
runtime_install() { # runtime_install <ct> [force]
  local ct=$1 force=${2:-0} reason jobs unproved=1
  local bus="" packages=(-p orbit-hub -p orbit-agent)
  tooling_push "$ct"
  if [ "$DRY_RUN" != 1 ]; then unproved=0; cx "$ct" "$RUNTIME_REFRESH" resume || unproved=$?; fi
  if [ "$unproved" = 0 ] && [ "$force" != 1 ]; then
    say "$ct: finishing the publish of HEAD that is not proved yet; no build"
    runtime_publish "$ct"
    return 0
  fi
  reason=$(runtime_stale_reason "$ct")
  [ "$unproved" != 3 ] || reason=${reason:-the last publish was not finished, and its binaries are gone or lack the message bus}
  if [ -z "$reason" ] && [ "$force" != 1 ]; then
    say "$ct: runtime $(runtime_id "$ct") fits HEAD; no build"
    return 0
  fi
  [ "$NO_BUILD" = 1 ] && die "$FANOUT_HOST never builds ($reason): relay a runtime: dev/fanout/orbit-host-copy.sh --runtime <host>:<clone> $FANOUT_HOST:$ct (from the Mac)"
  if as_agent "$ct" "$WORKSPACE" test -f "$BUS_UNIT_SOURCE"; then bus=1; packages+=(-p orbit-bus); fi
  say "$ct: building the runtime (${reason:-forced})"
  [ "$DRY_RUN" = 1 ] && { show as_agent "$ct" "$WORKSPACE" dev/cargo.sh build --release "${packages[@]}"; printf '\n'; return 0; }
  rust_toolchain_ensure "$ct"
  # shellcheck disable=SC2016
  # shellcheck source=dev/fanout/fanout-slots.sh
  . "$FANOUT_HERE/fanout-slots.sh"
  jobs=$(( $(nproc) / 2 > 0 ? $(nproc) / 2 : 1 ))
  mig_slot_acquire_guarded "$FANOUT_HOST" "$ct: cargo build --release (runtime)"
  as_agent "$ct" "$WORKSPACE" env CARGO_BUILD_JOBS="$jobs" CARGO_INCREMENTAL=0 MIG_CARGO_MIN_DISK_GB=5 nice -n 10 \
    dev/cargo.sh build --locked --release "${packages[@]}" || { mig_slot_release; die "the runtime build failed in $ct"; }
  mig_slot_release
  # The bus's unit goes beside its binary: orbit-runtime-refresh publishes both.
  [ -z "$bus" ] || as_agent "$ct" "$WORKSPACE" install -m 0644 "$BUS_UNIT_SOURCE" target/release/ || die "cannot stage orbit-bus.service in $ct"
  runtime_publish "$ct"
}

# target/release published and the inner Hub's own settings ensured. The Hub first comes up beside NATS as a candidate. Only
# with the database it can start on, and NATS as it needs it, does the message bus get its config and start. A failure on the
# way brings the runtime from before back.
runtime_publish() { # runtime_publish <ct>
  local ct=$1
  hub_env_ensure "$ct"
  hub_proxy_ensure "$ct"
  cx "$ct" "$RUNTIME_REFRESH" candidate || die "orbit-runtime-refresh failed in $ct"
  if ! hub_db_ready "$ct" || ! nats_auth_ensure "$ct"; then
    cx "$ct" "$RUNTIME_REFRESH" rollback || warn "$ct: the runtime from before is not back"
    die "the new inner Hub's database or NATS is not ready in $ct"
  fi
  cx "$ct" "$RUNTIME_REFRESH" commit || die "orbit-runtime-refresh failed in $ct"
  RUNTIME_CHANGED=1
}

# The inner Hub's environment: APP_KEY, which the laravel-rust Hub needs to start (AES-256-CBC, Laravel's "base64:"
# form; crates/hub/src/app.rs), generated in the inner guest when missing and never printed (clones share their base's
# key, as they share its database); the private Route suffix; the serving node identity for the inner network; the
# NATS WebSocket listener settings when provided; and the HTTP origin the Hub tells its nodes. A running Hub restarts when the file changed.
# shellcheck disable=SC2016 # expanded in the inner guest
HUB_ENV_SH='set -e; f=$1; suffix=$2; node=$3; address=$4; cidr=$5; realtime_url=${6:-}; nats_ws_pem=${7:-}; hub_url=${8:-}; changed=0
if ! grep -q "^APP_KEY=" "$f"; then
  (umask 077; printf "APP_KEY=base64:%s\n" "$(head -c 32 /dev/urandom | base64 -w0)" >> "$f"); echo "APP_KEY added to $f"; changed=1
fi
set_value() {
  if [ "$(sed -n "s/^$1=//p" "$f")" != "$2" ]; then
    sed -i "/^$1=/d" "$f"; printf "%s=%s\n" "$1" "$2" >> "$f"; echo "$1=$2 in $f"; changed=1
  fi
}
set_value ORBIT_DOMAIN_SUFFIX "$suffix"
set_value ORBIT_SERVING_NODE "$node"
set_value ORBIT_SERVING_ADDRESS "$address"
set_value ORBIT_WIREGUARD_CIDR "$cidr"
[ -z "$realtime_url" ] || set_value ORBIT_REALTIME_URL "$realtime_url"
[ -z "$nats_ws_pem" ] || set_value ORBIT_NATS_WS_PEM "$nats_ws_pem"
[ -z "$hub_url" ] || set_value ORBIT_HUB_URL "$hub_url"
# Callers are known by their WireGuard address; the Hub reads no bearer token.
if grep -q "^ORBIT_TOKEN=" "$f"; then sed -i "/^ORBIT_TOKEN=/d" "$f"; echo "ORBIT_TOKEN removed from $f"; changed=1; fi
[ "$changed" = 0 ] || systemctl try-restart orbit-hub'
hub_env_ensure() {
  ig "$1" "$INNER_HUB" sh -c "$HUB_ENV_SH" env /etc/orbit/hub.env "$INNER_DOMAIN_SUFFIX" "$INNER_HUB" "$INNER_HUB_ADDRESS" "$INNER_WIREGUARD_CIDR" "$INNER_REALTIME_URL" "$INNER_NATS_WS_PEM" "$INNER_HUB_URL" | sed "s/^/[$PROG] $1 inner gateway: /"
}

# Reads the inner fleet's egress proxy from the inner guests' container environment (the same place inner-setup.sh sets it,
# orbit-host-copy.sh rebinds it, and fanout-fleet.py reads it for node:add's instance_proxy).
# shellcheck disable=SC2016 # expanded in the container
INNER_PROXY_LOOKUP_SH='set -e
for g in "$@"; do
  for k in HTTPS_PROXY HTTP_PROXY https_proxy http_proxy; do
    v=$(incus config get "$g" "environment.$k" 2>/dev/null || true)
    [ -n "$v" ] && { printf "%s\n" "$v"; exit 0; }
  done
done
exit 1'
inner_proxy_of() { cx "$1" sh -c "$INNER_PROXY_LOOKUP_SH" proxy "$INNER_HUB" app-dev app-prod; }

# The install prefix of the inner Hub (ORBIT_NAME_PREFIX in hub.env, defaulting to INNER_NAME_PREFIX).
inner_hub_prefix() { # inner_hub_prefix <ct>
  local p
  p=$(ig "$1" "$INNER_HUB" sed -n 's/^ORBIT_NAME_PREFIX=//p' /etc/orbit/hub.env 2>/dev/null | tail -n 1 || true)
  p=${p//$'\r'/}
  printf '%s\n' "${p:-$INNER_NAME_PREFIX}"
}

# The inner Hub's egress proxy drop-in: the inner fleet has no DNS, and systemd does not pass the container's
# environment.* keys on to services, so orbit-hub needs the fleet's proxy in a unit drop-in to reach GitHub
# (api.github.com), with NO_PROXY for the inner fleet addresses. Reloads and restarts only when the file changed.
# Arguments: $1 drop-in folder, $2 prefix, $3 proxy URL, $4 NO_PROXY list, $5 unit (default <prefix>-hub).
# shellcheck disable=SC2016 # expanded in the inner guest
HUB_PROXY_SH='set -e
dir=$1; prefix=$2; proxy=$3; noproxy=$4; unit=${5:-${prefix}-hub}
case "$prefix" in ""|*[!a-z0-9-]*|-*|*-) echo "invalid prefix: $prefix" >&2; exit 1 ;; esac
rest=${proxy#http://}
[ "$rest" != "$proxy" ] || { echo "invalid proxy URL (want http://<host>:<port>): $proxy" >&2; exit 1; }
rest=${rest%/}
host=${rest%:*}
port=${rest##*:}
case "$host" in ""|*[!A-Za-z0-9.-]*) echo "invalid proxy host: $proxy" >&2; exit 1 ;; esac
case "$port" in ""|0|*[!0-9]*) echo "invalid proxy port: $proxy" >&2; exit 1 ;; esac
[ "$rest" = "$host:$port" ] || { echo "invalid proxy URL: $proxy" >&2; exit 1; }
case "$noproxy" in ""|*[!A-Za-z0-9.,:/_-]*) echo "invalid NO_PROXY: $noproxy" >&2; exit 1 ;; esac
proxy="http://$host:$port"
f="$dir/${prefix}-egress-proxy.conf"
mkdir -p "$dir"
tmp=$(mktemp "$dir/.${prefix}-egress-proxy.conf.XXXXXX")
trap '\''rm -f "$tmp"'\'' EXIT
printf '\''# Managed by Orbit fan-out: inner Hub egress through the fleet proxy.\n[Service]\nEnvironment="HTTP_PROXY=%s"\nEnvironment="HTTPS_PROXY=%s"\nEnvironment="NO_PROXY=%s"\nEnvironment="http_proxy=%s"\nEnvironment="https_proxy=%s"\nEnvironment="no_proxy=%s"\n'\'' \
  "$proxy" "$proxy" "$noproxy" "$proxy" "$proxy" "$noproxy" > "$tmp"
chmod 0644 "$tmp"
if [ -f "$f" ] && cmp -s "$f" "$tmp"; then
  exit 0
fi
mv -f "$tmp" "$f"
trap - EXIT
systemctl daemon-reload
systemctl try-restart "$unit"
echo "${prefix}-egress-proxy.conf updated ($proxy)"'
hub_proxy_ensure() {
  local ct=$1 proxy prefix unit
  if [ "$DRY_RUN" = 1 ]; then say "dry run: would ensure the inner Hub egress proxy drop-in in $ct"; return 0; fi
  proxy=$(inner_proxy_of "$ct") || die "cannot read the inner egress proxy in $ct (environment.HTTPS_PROXY on $INNER_HUB or app-dev)"
  prefix=$(inner_hub_prefix "$ct")
  unit="${prefix}-hub"
  ig "$ct" "$INNER_HUB" sh -c "$HUB_PROXY_SH" proxy "/etc/systemd/system/${unit}.service.d" "$prefix" "$proxy" "$INNER_NO_PROXY" "$unit" \
    | sed "s/^/[$PROG] $ct inner gateway: /"
}

# Verifies that the running inner Hub process has HTTPS_PROXY (and NO_PROXY covering the inner fleet) in its live
# environment and can reach https://api.github.com through that proxy. Never reads or prints secrets from environ.
# Arguments: $1 unit (default orbit-hub), $2 expected NO_PROXY entry (default 10.232.2.0/24), $3 proc root (default /proc).
# shellcheck disable=SC2016 # expanded in the inner guest
HUB_GITHUB_CHECK_SH='set -e
unit=${1:-orbit-hub}; fleet_cidr=${2:-10.232.2.0/24}; proc_root=${3:-/proc}
pid=$(systemctl show -p MainPID --value "$unit")
case "$pid" in ""|0|*[!0-9]*) echo "$unit is not running (MainPID=${pid:-none})"; exit 1 ;; esac
env_file="$proc_root/$pid/environ"
[ -r "$env_file" ] || { echo "cannot read $env_file"; exit 1; }
proxy=$(tr "\0" "\n" < "$env_file" | sed -n "s/^HTTPS_PROXY=//p" | tail -n 1)
[ -n "$proxy" ] || proxy=$(tr "\0" "\n" < "$env_file" | sed -n "s/^https_proxy=//p" | tail -n 1)
[ -n "$proxy" ] || { echo "$unit (pid $pid) has no HTTPS_PROXY in its environment"; exit 1; }
noproxy=$(tr "\0" "\n" < "$env_file" | sed -n "s/^NO_PROXY=//p" | tail -n 1)
[ -n "$noproxy" ] || noproxy=$(tr "\0" "\n" < "$env_file" | sed -n "s/^no_proxy=//p" | tail -n 1)
case ",$noproxy," in *",$fleet_cidr,"*) ;; *) echo "$unit (pid $pid) NO_PROXY missing $fleet_cidr (${noproxy:-unset})"; exit 1 ;; esac
code=$(env -u HTTP_PROXY -u HTTPS_PROXY -u http_proxy -u https_proxy -u ALL_PROXY -u all_proxy -u NO_PROXY -u no_proxy \
  HTTPS_PROXY="$proxy" NO_PROXY="$noproxy" \
  curl -sS -o /dev/null -m 20 -H "User-Agent: orbit-hub" -w "%{http_code}" https://api.github.com/rate_limit 2>&1) \
  || { echo "https://api.github.com/rate_limit via $proxy failed: $code"; exit 1; }
[ "$code" = 200 ] || { echo "https://api.github.com/rate_limit via $proxy returned HTTP $code"; exit 1; }
echo "api.github.com $code via $proxy (NO_PROXY=$noproxy)"'
hub_github_check() {
  local ct=$1 prefix unit
  prefix=$(inner_hub_prefix "$ct")
  unit="${prefix}-hub"
  ig "$ct" "$INNER_HUB" sh -c "$HUB_GITHUB_CHECK_SH" github "$unit" "10.232.2.0/24"
}

# Set up NATS authentication (and WebSocket TLS when ORBIT_REALTIME_URL + ORBIT_NATS_WS_PEM are set) in the inner
# gateway guest when the runtime has `orbit-hub nats-config`.
# Store ORBIT_NATS_SEED (base64: and 32 random bytes, never printed) in hub.env and render the authorization
# (public keys only) in /etc/nats/nats-auth.conf, included by nats.conf. Idempotent: the seed is made once, the
# authorization (and WSS leaf cert) re-rendered on every call, the pre-auth JetStream store moved only once.
# shellcheck disable=SC2016 # expanded in the inner guest
NATS_AUTH_SH='set -e; env=/etc/orbit/hub.env; bin=/opt/orbit-runtime/current/bin/orbit-hub; conf=/etc/nats/nats.conf
grep -q nats-config "$bin" || exit 0
if ! grep -q "^ORBIT_NATS_SEED=" "$env"; then
  (umask 077; printf "ORBIT_NATS_SEED=base64:%s\n" "$(head -c 32 /dev/urandom | base64 -w0)" >> "$env"); echo "ORBIT_NATS_SEED added to $env"
fi
install -d -m 0750 -o orbit-hub -g orbit-hub /var/lib/orbit
install -d -m 0750 -o root -g nats /etc/nats
(set -a; . "$env"; set +a; umask 077; "$bin" nats-config > /etc/nats/nats-auth.conf.next)
for f in /var/lib/orbit/hub.db /var/lib/orbit/hub.db-wal /var/lib/orbit/hub.db-shm; do
  [ ! -e "$f" ] || chown orbit-hub:orbit-hub "$f"
done
ws_pem=$(sed -n "s/^ORBIT_NATS_WS_PEM=//p" "$env" | tail -n 1 || true)
if [ -n "$ws_pem" ] && [ -f "$ws_pem" ]; then
  chown root:nats "$ws_pem"
  chmod 0640 "$ws_pem"
fi
chown root:nats /etc/nats/nats-auth.conf.next
chmod 0640 /etc/nats/nats-auth.conf.next
mv -f /etc/nats/nats-auth.conf.next /etc/nats/nats-auth.conf
if ! grep -q "^include nats-auth.conf" "$conf"; then
  printf "include nats-auth.conf\n" >> "$conf"
  systemctl stop orbit-hub nats-server 2>/dev/null || true
  if [ -d /var/lib/nats ]; then
    aside=/var/lib/nats-pre-auth-$(date -u +%Y%m%dT%H%M%SZ); mv /var/lib/nats "$aside"
    echo "NATS authentication on; old store moved to $aside"
  else
    echo "NATS authentication on"
  fi
  install -d -m 0700 -o nats -g nats /var/lib/nats
fi
systemctl restart nats-server; systemctl reset-failed orbit-hub 2>/dev/null || true; systemctl restart orbit-hub'
nats_auth_ensure() { ig "$1" "$INNER_HUB" bash -c "$NATS_AUTH_SH" | sed "s/^/[$PROG] $1 inner gateway: /"; }

# A new config for the inner message bus, which its unit makes at each start: the database, and so the Fleet Root CA, may be new.
# A fleet on NATS alone has no such unit.
bus_restart() { ig "$1" "$INNER_HUB" sh -c 'systemctl is-enabled -q orbit-bus 2>/dev/null || exit 0; systemctl restart orbit-bus'; }

# Trust the inner Fleet Root CA in the gateway guest's system trust store so TLS clients inside gateway (such as
# realtime:auth's WebSocket check against wss://10.232.2.11:8443) verify the Fleet Root CA leaf cleanly.
# shellcheck disable=SC2016 # expanded in the inner guest
HUB_CA_TRUST_SH='set -e; url=$1; dst=/usr/local/share/ca-certificates/orbit-fleet-root.crt
tmp=$(mktemp)
trap '\''rm -f "$tmp"'\'' EXIT
curl -fsS --noproxy "*" -m 10 "$url/api/v1/ca/root" > "$tmp"
grep -q "BEGIN CERTIFICATE" "$tmp"
mkdir -p "$(dirname "$dst")"
if [ -f "$dst" ] && cmp -s "$dst" "$tmp"; then exit 0; fi
install -m 0644 -o root -g root "$tmp" "$dst"
update-ca-certificates >/dev/null
echo "Fleet Root CA trusted in $dst"'
hub_ca_trust() {
  if [ "$DRY_RUN" = 1 ]; then say "dry run: would trust Fleet Root CA in $1 inner gateway"; return 0; fi
  ig "$1" "$INNER_HUB" sh -c "$HUB_CA_TRUST_SH" ca "$HUB_URL" | sed "s/^/[$PROG] $1 inner gateway: /"
}

# A hub.db the current Hub cannot start on, replaced by a fresh one. The schema migration
# (crates/hub-core/database/migrations/2026_12_07_000000_schema.rs) adopts a database only when it records that migration
# or all 40 migrations of the earlier chain. Anything else with a `nodes` table is refused: a rusqlite database (no or an
# empty `migrations` table) and one an older laravel-rust runtime left part-way through the chain (a base built before
# the schema baseline, seen with 28 of 40 on 2026-12-08). Stop orbit-hub, move hub.db, -wal and -shm aside
# (/var/lib/orbit/pre-schema-<time>/), and leave the Hub down: it does not start without a database. nats_auth_ensure,
# which every caller runs next, makes a fresh one with the Fleet Root CA and starts the Hub, and fanout-fleet.py join adds
# the inner nodes again. Run it after the runtime switch: an older runtime may still start on the old database.
# Arguments: $1 the state folder (default /var/lib/orbit).
# shellcheck disable=SC2016 # expanded in the inner guest
HUB_DB_SH='set -e; d=${1:-/var/lib/orbit}; db=$d/hub.db
[ -f "$db" ] || exit 0
python3 - "$db" <<PY && exit 0
import sqlite3, sys
c = sqlite3.connect("file:" + sys.argv[1] + "?mode=ro", uri=True)
tables = {r[0] for r in c.execute("select name from sqlite_master where type = \x27table\x27")}
if "nodes" not in tables:
    sys.exit(0)
ran = {r[0] for r in c.execute("select migration from migrations")} if "migrations" in tables else set()
adoptable = "2026_12_07_000000_schema" in ran or len(ran) >= 40
sys.exit(0 if adoptable else 1)
PY
systemctl stop orbit-hub
aside=$d/pre-schema-$(date -u +%Y%m%dT%H%M%SZ); mkdir -m 0700 "$aside"
for f in "$db" "$db-wal" "$db-shm"; do [ ! -e "$f" ] || mv "$f" "$aside/"; done
chown -R orbit-hub:orbit-hub "$aside"
echo "hub.db the schema migration cannot adopt moved aside to $aside; the Hub is down until it has a fresh one"'
hub_db_ready() { ig "$1" "$INNER_HUB" sh -c "$HUB_DB_SH" | sed "s/^/[$PROG] $1 inner gateway: /"; }

# The container's copies of the fan-out tools it runs itself: the runtime refresh, the fleet tool and the inner setup.
tooling_push() { # tooling_push <ct>
  run inc file push "$FANOUT_HERE/orbit-runtime-refresh" "$1$RUNTIME_REFRESH" --mode 0755 --uid 0 --gid 0
  run inc file push "$FANOUT_HERE/fanout-fleet.py" "$1$FLEET_TOOL" --mode 0755 --uid 0 --gid 0
  run inc file push "$FANOUT_HERE/inner-setup.sh" "$1/root/inner-setup.sh" --mode 0755 --uid 0 --gid 0
}

# The inner fleet joined (fanout-fleet.py join): app-dev and app-prod known to the inner Hub and online with the
# Hub's agent, app-dev with roles app-dev, database and websocket, app-prod with app-prod. A joined fleet changes
# nothing; a node the Hub does not know, or one that stays offline, joins again through node:add.
fleet_join() { # fleet_join <ct>
  local ct=$1
  tooling_push "$ct"
  if [ "$DRY_RUN" = 1 ]; then say "dry run: would run fanout-fleet join in $ct"; return 0; fi
  ig "$ct" "$INNER_HUB" test -x /opt/orbit-agent/current/bin/orbit-agent \
    || die "the inner gateway in $ct has no /opt/orbit-agent/current/bin/orbit-agent: build the runtime (--force)"
  cx "$ct" "$FLEET_TOOL" join || die "the inner fleet in $ct did not reach its joined state"
}

# The Hub's agent on every inner node (fanout-fleet.py agents), each restarted and online: after a new runtime. The
# converge then moves the proxies too, so nothing holds the previous build.
fleet_agents() { # fleet_agents <ct>
  local ct=$1
  tooling_push "$ct"
  if [ "$DRY_RUN" = 1 ]; then say "dry run: would run fanout-fleet agents in $ct"; return 0; fi
  cx "$ct" "$FLEET_TOOL" agents || die "the inner nodes in $ct did not come online with the Hub's agent"
  fleet_converge "$ct"
}

# The inner guests' journal cap alone (fanout-fleet.py journals), which frees the inner volume without a healthy Hub.
fleet_journals() { # fleet_journals <ct>
  tooling_push "$1" && cx "$1" "$FLEET_TOOL" journals
}

# The inner fleet converged (fanout-fleet.py converge): every guest's journal capped, one full node.converge of every inner
# node, so a role keeps no settings an older agent wrote, and every guest's package archives emptied. Fails when a step fails.
# The fleet is then proved, so the builds nothing uses go (orbit-runtime-refresh collect). One still in use only warns: the
# next converge collects it.
fleet_converge() { # fleet_converge <ct>
  local ct=$1
  if [ "$DRY_RUN" = 1 ]; then say "dry run: would run fanout-fleet converge in $ct"; return 0; fi
  cx "$ct" "$FLEET_TOOL" converge || die "the inner nodes' converge failed in $ct"
  cx "$ct" "$RUNTIME_REFRESH" collect || warn "$ct keeps a previous build"
}

# The inner guests' limits from inner-setup.sh's table (app-prod's room for production releases), applied live.
inner_limits() { # inner_limits <ct>
  local ct=$1
  tooling_push "$ct"
  if [ "$DRY_RUN" = 1 ]; then say "dry run: would set the inner guests' limits in $ct"; return 0; fi
  cx "$ct" /root/inner-setup.sh limits | sed "s/^/[$PROG] $ct inner limits: /" || die "cannot set the inner guests' limits in $ct"
}

# The base's own memory and swap limits (every clone copies them). Set while it is stopped.
base_limits() { # base_limits <ct>
  local ct=$1 kv
  for kv in limits.memory=$BASE_MEMORY limits.memory.swap=$BASE_SWAP; do
    [ "$(inc config get "$ct" "${kv%%=*}")" = "${kv#*=}" ] && continue
    run inc config set "$ct" "$kv"
    say "$ct: $kv"
  done
}

# One line per inner node: online, agent, roles. Fails when a node is offline or a role is not active.
fleet_check() { cx "$1" "$FLEET_TOOL" check; }

# Running-binary attestation (fanout-fleet.py attest --json): the SHA-256 of /proc/<MainPID>/exe of orbit-hub.service and
# of each inner node's orbit-agent.service against the staged builds. Prints the evidence JSON. Exits 0 when every process
# runs its staged binary, 10 when one runs a stale binary, 12 when the evidence is unobservable (MainPID 0 and the like).
fleet_attest() { # fleet_attest <ct> [node...]
  local ct=$1; shift
  tooling_push "$ct" >&2
  cx "$ct" "$FLEET_TOOL" attest --json "$@"
}

# Stops every inner guest that is not stopped. A failed list or a guest that does not stop fails it, so a caller never forces
# the container down under running guests. Incus's own output stays out of the error: it can quote a guest's configuration.
# shellcheck disable=SC2016 # expanded in the container
INNER_STOP_SH='states=$(incus list -c ns -f csv 2>/dev/null) || { echo "cannot list the inner guests (incus exit $?)" >&2; exit 1; }
guests=$(printf "%s\n" "$states" | awk -F, '"'"'NF && $2 != "STOPPED" { print $1 }'"'"') || exit 1
[ -n "$guests" ] || exit 0
incus stop --timeout "$1" $guests >/dev/null 2>&1 || { echo "cannot stop all of" $guests "(incus exit $?)" >&2; exit 1; }'

inner_stop_guests() { # inner_stop_guests <ct>
  cx "$1" sh -c "$INNER_STOP_SH" stop 90 || die "cannot stop the inner guests in $1"
}

# The scripts' EXIT trap: runs EXIT_HOOK <exit-code> (when a script set one), and keeps the exit code.
EXIT_HOOK=""
fanout_exit() {
  local rc=$?
  set +e
  [ -n "$EXIT_HOOK" ] && "$EXIT_HOOK" "$rc"
  exit "$rc"
}

# Stops a container after a failure, never failing itself: the running inner guests first, then the container cleanly, and
# forced only when the clean stop fails.
stop_after_failure() { # stop_after_failure <ct>
  local ct=$1 state
  [ "$(status_of "$ct")" = FROZEN ] && { inc resume "$ct" </dev/null || warn "cannot resume $ct"; }
  if [ "$(status_of "$ct")" = RUNNING ]; then
    # shellcheck disable=SC2016
    inc exec --force-noninteractive "$ct" -- sh -c 'incus list -c ns -f csv | awk -F, '"'"'$2 != "STOPPED" { print $1 }'"'"' | xargs -r incus stop --timeout 120' </dev/null \
      || warn "cannot stop the inner guests in $ct cleanly"
    inc stop "$ct" --timeout 180 </dev/null || { warn "$ct did not stop cleanly; forcing"; inc stop "$ct" --force </dev/null; }
  fi
  state=$(status_of "$ct")
  if [ "$state" = STOPPED ]; then say "$ct stopped"; else warn "$ct is ${state:-unknown} after the stop"; fi
}

# Stops the inner guests gracefully, then the container, and checks that it stopped.
stop_clean() {
  local ct=$1
  [ "$(status_of "$ct")" = FROZEN ] && run inc resume "$ct"
  if [ "$(status_of "$ct")" = RUNNING ]; then
    run inc exec --force-noninteractive "$ct" -- sh -c "$INNER_STOP_SH" stop 120 || die "cannot stop the inner guests in $ct"
    run inc stop "$ct" --timeout 180
  fi
  [ "$DRY_RUN" = 1 ] || [ "$(status_of "$ct")" = STOPPED ] || die "$ct is $(status_of "$ct") after the stop, not STOPPED"
}

# Starts a container only within the capacity rule and the guard (start_base_admitted in the weekend's migration-base.sh).
# Waits up to 30 minutes for room; a frozen container is resumed and does not take a second slot.
start_admitted() { # start_admitted <ct>
  local ct=$1 usage count cap guard_rc reason reported=0 started=$SECONDS state
  state=$(status_of "$ct")
  case "$state" in
    RUNNING) say "$ct is running"; return 0 ;;
    FROZEN) run inc resume "$ct"; return 0 ;;
    STOPPED) ;;
    *) die "$ct is in state '${state:-unknown}'" ;;
  esac
  [ "$DRY_RUN" = 1 ] && { run inc start "$ct"; return 0; }
  while :; do
    with_lock
    usage=$(clone_usage | head -1) || die "cannot read capacity on $FANOUT_HOST"
    read -r count cap <<<"$usage"
    guard_rc=0 reason=""
    # The base holds its own slot: it only stops briefly to retake its snapshots, and clones depend on it. A clone that
    # took the freed slot meanwhile must not keep the base down.
    if ((count >= cap)) && [ "$ct" != "$BASE" ]; then
      reason="$FANOUT_HOST has $count of $cap running bases and clones"
    elif [ "${FANOUT_GUARD_SKIP:-0}" != 1 ]; then
      reason=$("$FANOUT_HERE/fanout-guard.sh" "$FANOUT_HOST") || guard_rc=$?
      case "$guard_rc" in
        0) reason="" ;;
        1) ;;
        *) die "cannot read the host guard: $reason" ;;
      esac
    fi
    if [ -z "$reason" ]; then
      run inc start "$ct"
      release_lock
      return 0
    fi
    release_lock
    if ((SECONDS - started >= 1800)); then die "$reason after waiting 30 minutes to start $ct"; fi
    [ "$reported" = 1 ] || { say "$reason. Waiting up to 30 minutes to start $ct."; reported=1; }
    sleep 30
  done
}

# The fence: a marker and drop-ins that keep upstream (the Conn server) and the GitHub token timer off. Pushed into a
# stopped or running container.
fence_text() { printf '# %s\nFANOUT_CONTAINER=%s\nFANOUT_BASE=%s\nFANOUT_FROM=%s\nFANOUT_HOST=%s\n' "$1" "$2" "$BASE" "$3" "$FANOUT_HOST"; }
FENCE_UNITS=(orbit-github-token.service orbit-github-token.timer)
push_fence() { # push_fence <ct> <marker-file> <comment> <from>
  local ct=$1 marker=$2 tmp u
  tmp=$(mktemp -d)
  fence_text "$3" "$ct" "$4" >"$tmp/marker"
  printf '[Unit]\nConditionPathExists=!%s\n' "$marker" >"$tmp/dropin"
  run inc file push "$tmp/marker" "$ct$marker" --mode 0644 --uid 0 --gid 0
  for u in "${FENCE_UNITS[@]}"; do
    run inc file push "$tmp/dropin" "$ct/etc/systemd/system/$u.d/zz-orbit-fanout.conf" --create-dirs --mode 0644 --uid 0 --gid 0
  done
  rm -rf "$tmp"
}

# The files of the fan-out tooling, for the idle check.
TOOLING_FILES=(orbit-base.sh orbit-clone.sh fanout-common.sh fanout-state.py fanout-slots.sh fanout-fleet.py orbit-runtime-refresh inner-setup.sh)
tooling_digest() { (cd "$FANOUT_HERE" && cat "${TOOLING_FILES[@]}" | sha256sum | cut -c1-64); }
