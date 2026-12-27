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
INNER_REALTIME_URL="wss://$INNER_HUB_ADDRESS:8443"
INNER_NATS_WS_PEM=/etc/nats/ws.pem
HUB_URL="${FANOUT_HUB_URL:-http://$INNER_HUB_ADDRESS:8080}"
# The base's own record and fence marker on disk: a clone can say which base it came from.
BASE_RECORD=/etc/orbit/orbit-fanout-base.json
FENCE_MARKER=/etc/orbit/orbit-fanout
# Files inside an outer container that may hold an earlier host bridge IP.
REBIND_FILES="/etc/systemd/system/orbit-mail-2525.service /etc/systemd/system/orbit-mail-1025.service /etc/systemd/system.conf.d/90-orbit-runtime.conf /etc/systemd/system.conf.d/99-orbit-node-services.conf /etc/apt/apt.conf.d/90orbit-egress /etc/nftables.conf /etc/profile.d/99-orbit-node-services.sh /etc/profile.d/90-orbit-runtime.sh"
TAG=user.fanout-clone
# The Rust inputs of the runtime: a runtime built from another commit is stale when these differ.
RUNTIME_SOURCES=(crates Cargo.toml Cargo.lock rust-toolchain.toml)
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
# after it installs the updated runtime.
# shellcheck disable=SC2016 # expanded in the container
HUB_HEALTH_SH='set -e; url=$1
h=$(curl -sS --noproxy "*" -m 5 -o /dev/null -w "%{http_code}" "$url/health") || h=none
[ "$h" = 200 ] || { echo "health $h"; exit 1; }
[ "$2" != boot ] || { echo "health 200"; exit 0; }
# A base runtime from before /hub/status serves the same status at /gateway/status.
c=$(curl -sS --noproxy "*" -m 5 -o /dev/null -w "%{http_code}" "$url/api/v1/hub/status") || c=none
p=hub; [ "$c" != 404 ] || p=gateway
s=$(curl -fsS --noproxy "*" -m 5 "$url/api/v1/$p/status") || { echo "status unreachable"; exit 1; }
printf "%s" "$s" | python3 -c "import json,sys; d=json.load(sys.stdin)[\"data\"]; ok=d.get(\"database_ok\") and d.get(\"nats_connected\"); print(\"health 200, database_ok %s, nats_connected %s, version %s\" % (d.get(\"database_ok\"), d.get(\"nats_connected\"), d.get(\"version\"))); sys.exit(0 if ok else 1)"'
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

# Every inner guest keeps its journal under 100 MiB. The guests share the inner volume, and an unbounded journal fills
# it: below 512 MiB free NATS JetStream stops and the inner Hub cannot start. inner-setup.sh writes the same drop-in for
# a new guest. journald restarts only when the file changed, and then trims the journal to the cap.
# shellcheck disable=SC2016 # expanded in the inner guest
JOURNALD_CAP_SH='set -e; d=$1; f=$d/10-orbit-size.conf
want=$(printf "[Journal]\nSystemMaxUse=100M\n")
mkdir -p "$d"
if [ ! -f "$f" ] || [ "$(cat "$f")" != "$want" ]; then
  printf "%s\n" "$want" > "$f"
  systemctl restart systemd-journald
  echo "journal capped at 100M"
fi'
journald_cap() { # journald_cap <ct>
  local ct=$1 guest
  for guest in "${INNER_GUESTS[@]}"; do
    ig "$ct" "$guest" sh -c "$JOURNALD_CAP_SH" journald /etc/systemd/journald.conf.d | sed "s/^/[$PROG] $ct inner $guest: /"
  done
}

# Waits for the container's systemd, the inner guests and a healthy inner Hub.
wait_outer_systemd() {
  local ct=$1 i
  for ((i = 0; i < 60; i++)); do
    cx "$ct" systemctl is-system-running 2>/dev/null | grep -qE 'running|degraded' && return 0
    sleep 2
  done
  die "systemd in $ct did not reach running/degraded within 120s"
}

wait_fleet() {
  local ct=$1 bound=${2:-240} phase=${3:-ready} out="" started=$SECONDS fixed=0
  say "waiting for systemd and the inner fleet in $ct"
  wait_outer_systemd "$ct"
  while ((SECONDS - started < bound)); do
    out=$(hub_health "$ct" "$phase" 2>&1) && break
    if [ "$fixed" = 0 ] && ((SECONDS - started > 30)); then
      hub_env_ensure "$ct" || true
      hub_db_ready "$ct" || true
      nats_auth_ensure "$ct" || true
      hub_unit_fix "$ct" || true
      journald_cap "$ct" || true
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

# Whether the runtime fits HEAD: built from HEAD, or from a commit with the same Rust inputs. Prints the reason when not.
runtime_stale_reason() { # runtime_stale_reason <ct>
  local ct=$1 built head
  built=$(runtime_commit "$ct")
  head=$(as_agent "$ct" "$WORKSPACE" git rev-parse HEAD)
  [ -n "$built" ] || { echo "no runtime VERSION in $ct"; return; }
  [ "$built" = "$head" ] && return 0
  as_agent "$ct" "$WORKSPACE" git cat-file -e "$built^{commit}" 2>/dev/null || { echo "runtime commit ${built:0:12} unknown to the checkout"; return; }
  as_agent "$ct" "$WORKSPACE" git diff --quiet "$built" "$head" -- "${RUNTIME_SOURCES[@]}" \
    || echo "runtime built from ${built:0:12}, HEAD ${head:0:12} changes ${RUNTIME_SOURCES[*]}"
}

# The release build of HEAD (gateway and agent) as agent in the container, under the host's cargo slots and guard, then the
# runtime folder switched and the inner services restarted (orbit-runtime-refresh). Skipped when the runtime fits HEAD.
runtime_install() { # runtime_install <ct> [force]
  local ct=$1 force=${2:-0} reason jobs
  local hub_package=orbit-hub agent_package=orbit-agent
  reason=$(runtime_stale_reason "$ct")
  if [ -z "$reason" ] && [ "$force" != 1 ]; then
    say "$ct: runtime $(runtime_id "$ct") fits HEAD; no build"
    return 0
  fi
  [ "$NO_BUILD" = 1 ] && die "$FANOUT_HOST never builds ($reason): relay a runtime: dev/fanout/orbit-host-copy.sh --runtime <host>:<clone> $FANOUT_HOST:$ct (from the Mac)"
  say "$ct: building the runtime (${reason:-forced})"
  [ "$DRY_RUN" = 1 ] && { show as_agent "$ct" "$WORKSPACE" dev/cargo.sh build --release -p "$hub_package" -p "$agent_package"; printf '\n'; return 0; }
  rust_toolchain_ensure "$ct"
  # shellcheck disable=SC2016
  # shellcheck source=dev/fanout/fanout-slots.sh
  . "$FANOUT_HERE/fanout-slots.sh"
  jobs=$(( $(nproc) / 2 > 0 ? $(nproc) / 2 : 1 ))
  mig_slot_acquire_guarded "$FANOUT_HOST" "$ct: cargo build --release (runtime)"
  as_agent "$ct" "$WORKSPACE" env CARGO_BUILD_JOBS="$jobs" CARGO_INCREMENTAL=0 MIG_CARGO_MIN_DISK_GB=5 nice -n 10 \
    dev/cargo.sh build --locked --release -p "$hub_package" -p "$agent_package" || { mig_slot_release; die "the runtime build failed in $ct"; }
  mig_slot_release
  hub_env_ensure "$ct"
  hub_proxy_ensure "$ct"
  tooling_push "$ct"
  cx "$ct" "$RUNTIME_REFRESH" || die "orbit-runtime-refresh failed in $ct"
  hub_db_ready "$ct"
  nats_auth_ensure "$ct"
  RUNTIME_CHANGED=1
}

# The inner Hub's environment: APP_KEY, which the laravel-rust Hub needs to start (AES-256-CBC, Laravel's "base64:"
# form; crates/hub/src/app.rs), generated in the inner guest when missing and never printed (clones share their base's
# key, as they share its database); the private Route suffix; the serving node identity for the inner network; and the
# NATS WebSocket listener settings when provided. A running Hub restarts when the file changed.
# shellcheck disable=SC2016 # expanded in the inner guest
HUB_ENV_SH='set -e; f=$1; suffix=$2; node=$3; address=$4; cidr=$5; realtime_url=${6:-}; nats_ws_pem=${7:-}; changed=0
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
# Callers are known by their WireGuard address; the Hub reads no bearer token.
if grep -q "^ORBIT_TOKEN=" "$f"; then sed -i "/^ORBIT_TOKEN=/d" "$f"; echo "ORBIT_TOKEN removed from $f"; changed=1; fi
[ "$changed" = 0 ] || systemctl try-restart orbit-hub'
hub_env_ensure() {
  ig "$1" "$INNER_HUB" sh -c "$HUB_ENV_SH" env /etc/orbit/hub.env "$INNER_DOMAIN_SUFFIX" "$INNER_HUB" "$INNER_HUB_ADDRESS" "$INNER_WIREGUARD_CIDR" "$INNER_REALTIME_URL" "$INNER_NATS_WS_PEM" | sed "s/^/[$PROG] $1 inner gateway: /"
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
# (/var/lib/orbit/pre-schema-<time>/), and start it again: it builds a fresh database, and fanout-fleet.py join adds the
# inner nodes again. Run it after the runtime switch: an older runtime may still start on the old database.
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
systemctl reset-failed orbit-hub 2>/dev/null || true; systemctl start orbit-hub
echo "hub.db the schema migration cannot adopt moved aside to $aside; the Hub starts on a fresh one"'
hub_db_ready() { ig "$1" "$INNER_HUB" sh -c "$HUB_DB_SH" | sed "s/^/[$PROG] $1 inner gateway: /"; }

# The container's copies of the fan-out tools it runs itself: the runtime refresh, the fleet tool and the inner setup.
tooling_push() { # tooling_push <ct>
  run inc file push "$FANOUT_HERE/orbit-runtime-refresh" "$1$RUNTIME_REFRESH" --mode 0755 --uid 0 --gid 0
  run inc file push "$FANOUT_HERE/agent-retention.py" "$1/usr/local/sbin/agent-retention.py" --mode 0755 --uid 0 --gid 0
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

# The Hub's agent on every inner node (fanout-fleet.py agents), each restarted and online: after a new runtime.
fleet_agents() { # fleet_agents <ct>
  local ct=$1
  tooling_push "$ct"
  if [ "$DRY_RUN" = 1 ]; then say "dry run: would run fanout-fleet agents in $ct"; return 0; fi
  cx "$ct" "$FLEET_TOOL" agents || die "the inner nodes in $ct did not come online with the Hub's agent"
}

# One full node.converge of every inner node (fanout-fleet.py converge): every role runs again with the current agent, so a
# role keeps no settings an older agent wrote. Fails when the Operation fails.
fleet_converge() { # fleet_converge <ct>
  local ct=$1
  if [ "$DRY_RUN" = 1 ]; then say "dry run: would run fanout-fleet converge in $ct"; return 0; fi
  cx "$ct" "$FLEET_TOOL" converge || die "the inner nodes' converge failed in $ct"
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

# The inner guests' Instance pools (inner-setup.sh): custom volumes on the inner pool, outside the guests' root disks, so a
# guest snapshot does not hold them. Each gets its own `base` snapshot beside the guests', or a reset leaves the containers
# of the last proof on the pool while the restored Hub and Incus have forgotten them.
inner_pool_volumes() { cx "$1" incus storage volume list inner type=custom -f csv -c n; }

inner_stop_guests() { # inner_stop_guests <ct>
  # shellcheck disable=SC2016
  cx "$1" sh -c 'incus list -c ns -f csv | awk -F, '"'"'$2 != "STOPPED" { print $1 }'"'"' | xargs -r incus stop --timeout 90' \
    || die "cannot stop the inner guests in $1"
}

# The pools' `base` snapshots, retaken. The guests must be stopped.
inner_pool_snapshot() { # inner_pool_snapshot <ct>
  local ct=$1 vol vols
  vols=$(inner_pool_volumes "$ct") || die "cannot list the inner pool volumes in $ct"
  for vol in $vols; do
    if cx "$ct" incus storage volume snapshot show inner "$vol" base >/dev/null 2>&1; then
      cx "$ct" incus storage volume snapshot delete inner "$vol" base || die "cannot delete the old base of $vol in $ct"
    fi
    cx "$ct" incus storage volume snapshot create inner "$vol" base || die "cannot take base of $vol in $ct"
  done
}

# A clone of a base taken before the pools had `base` snapshots: take them now, while the clone is still its base.
inner_pool_base_ensure() { # inner_pool_base_ensure <ct>
  local ct=$1 vol vols missing=0
  vols=$(inner_pool_volumes "$ct") || die "cannot list the inner pool volumes in $ct"
  for vol in $vols; do cx "$ct" incus storage volume snapshot show inner "$vol" base >/dev/null 2>&1 || missing=1; done
  [ "$missing" = 1 ] || return 0
  inner_stop_guests "$ct"
  inner_pool_snapshot "$ct"
  inner_start "$ct"
  say "inner pool base taken in $ct: ${vols//$'\n'/ }"
}

# The inner guests' `base` snapshots: what a proof's --reset restores. Taken with the guests stopped.
inner_retake_base() { # inner_retake_base <ct>
  local ct=$1 guest states running=()
  if [ "$DRY_RUN" = 1 ]; then say "dry run: would stop ${INNER_GUESTS[*]} in $ct and retake their base snapshots"; return 0; fi
  states=$(cx "$ct" incus list -c ns -f csv) || die "cannot list the inner guests in $ct"
  for guest in "${INNER_GUESTS[@]}"; do
    grep -q "^$guest," <<<"$states" || die "no inner guest $guest in $ct"
    grep -qx "$guest,RUNNING" <<<"$states" && running+=("$guest")
  done
  [ "${#running[@]}" -eq 0 ] || cx "$ct" incus stop --timeout 90 "${running[@]}" || die "cannot stop the inner guests in $ct"
  for guest in "${INNER_GUESTS[@]}"; do
    if cx "$ct" incus snapshot show "$guest" base >/dev/null 2>&1; then
      cx "$ct" incus snapshot delete "$guest" base || die "cannot delete the old base of $guest in $ct"
    fi
    cx "$ct" incus snapshot create "$guest" base || die "cannot take base of $guest in $ct"
  done
  inner_pool_snapshot "$ct"
  INNER_BASE_AT=$(now_utc)
  say "inner base retaken in $ct: ${INNER_GUESTS[*]} (stopped)"
}

inner_start() { # inner_start <ct>
  local ct=$1
  # shellcheck disable=SC2016 # awk's fields, in the container
  cx "$ct" sh -c 'incus list -c ns -f csv | awk -F, '"'"'$2 == "STOPPED" { print $1 }'"'"' | xargs -r incus start' \
    || die "cannot start the inner guests in $ct"
}

# Restores the inner guests to their `base` snapshots and starts them: a clean inner fleet for a proof.
inner_reset() { # inner_reset <ct>
  local ct=$1 guest vol vols
  cx "$ct" incus snapshot show gateway base >/dev/null 2>&1 || die "$ct has no inner base snapshots (orbit-base.sh refresh takes them)"
  vols=$(inner_pool_volumes "$ct") || die "cannot list the inner pool volumes in $ct"
  inner_stop_guests "$ct"
  for guest in "${INNER_GUESTS[@]}"; do cx "$ct" incus snapshot restore "$guest" base || die "cannot restore $guest/base in $ct"; done
  for vol in $vols; do
    cx "$ct" incus storage volume snapshot restore inner "$vol" base \
      || die "cannot restore $vol/base in $ct (orbit-clone.sh create takes it on a clone of an older base)"
  done
  inner_start "$ct"
  say "inner fleet in $ct reset to its base snapshots"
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
    # shellcheck disable=SC2016
    run inc exec --force-noninteractive "$ct" -- sh -c 'incus list -c ns -f csv | awk -F, '"'"'$2 != "STOPPED" { print $1 }'"'"' | xargs -r incus stop --timeout 120'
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
TOOLING_FILES=(orbit-base.sh orbit-clone.sh fanout-common.sh fanout-state.py fanout-slots.sh fanout-fleet.py agent-retention.py orbit-runtime-refresh inner-setup.sh)
tooling_digest() { (cd "$FANOUT_HERE" && cat "${TOOLING_FILES[@]}" | sha256sum | cut -c1-64); }
