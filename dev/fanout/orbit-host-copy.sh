#!/usr/bin/env bash
# Copy or refresh Beast's Orbit fan-out base on Shark or Sabre as that host's `orbit-base`, over the LAN. Run it from the Mac.
#
#   dev/fanout/orbit-host-copy.sh shark                    # newest Beast snapshot; a first copy or a refresh
#   dev/fanout/orbit-host-copy.sh sabre --snapshot base-20261211-2000-41705873bbc1
#   dev/fanout/orbit-host-copy.sh shark --rebind-only      # only rebind Beast's bridge address in an existing orbit-base
#   dev/fanout/orbit-host-copy.sh --preflight shark        # LAN route and sizes only, no change (no sudo)
#   dev/fanout/orbit-host-copy.sh --record-only shark      # step 2 only: the ACL and the container record (no sudo)
#   dev/fanout/orbit-host-copy.sh --runtime beast:orbit-beast-1 sabre:orbit-sabre-1   # relay a built runtime over the LAN
#   --keep-existing                                        # preserve destination and LAN holding snapshots
#
# Steps:
#   1. LAN sync: Beast pushes `zfs send -c` of the base snapshot (container and inner volume) straight to the host's LAN address
#      (Beast 192.168.6.20, Shark .40, Sabre .30; FANOUT_LAN_<HOST> overrides) into holding datasets <zpool>/mig-sync/orbit-base,
#      incrementally from the newest snapshot both hold. A route over the orbit/wg interface is refused.
#   2. The ACL orbit-base (the base's rules with the host's bridge address); on a first copy, the container record.
#   3. The root file system updated in place (rsync from the holding snapshot), so the base keeps the snapshots its clones use.
#   4. The inner volume: a new Incus volume per base snapshot, a ZFS clone of the holding snapshot, pointed at by inner-pool.
#   5. (The fence of upstream and the GitHub token timer is in the base already: orbit-base.sh seed pushed it.)
#   6. Beast's bridge address rebound to the host's in the container (when different) and fanout-inner-proxy.service DNATs
#      10.232.2.1:3128 to the host's proxy; the inner guests stopped cleanly; a reboot (never an nftables restart: it flushes
#      Incus's NAT); egress checked; one full node.converge of the inner nodes (fanout-fleet converge).
#   7. Readiness (a healthy inner Hub), then orbit-base.sh snapshot on the host.
#
# Steps 1, 3 and 4 run `sudo -n zfs`, `mount` and `rsync` as root on Beast and the host.

set -euo pipefail
PROG=$(basename "$0")
HERE=$(cd "$(dirname "$0")" && pwd)
PROJECT=orbit-instances-nested
POOL=orbit-instances
PROXY_ACL=orbit-instances
BEAST="${FANOUT_COPY_FROM:-beast}"
NAME=orbit-base
STATE=/var/lib/orbit-migration/orbit
REMOTE_DIR=orbit-fanout
BASE_ROOT_SIZE="${FANOUT_BASE_ROOT_SIZE:-50GiB}"
# Files inside the base that may hold the source host's bridge address.
REBIND_FILES="/etc/systemd/system/orbit-mail-2525.service /etc/systemd/system/orbit-mail-1025.service /etc/systemd/system.conf.d/90-orbit-runtime.conf /etc/systemd/system.conf.d/99-orbit-node-services.conf /etc/apt/apt.conf.d/90orbit-egress /etc/nftables.conf /etc/profile.d/99-orbit-node-services.sh /etc/profile.d/90-orbit-runtime.sh"
INNER_GUESTS="gateway app-dev app-prod"

die() { echo "$PROG: $*" >&2; exit 1; }
say() { echo "[$PROG] $*"; }
usage() { sed -n '2,31p' "$0" | sed 's/^# \{0,1\}//'; }

HOST=""
SNAP=""
REBIND_ONLY=0
PREFLIGHT=0
RECORD_ONLY=0
RUNTIME_FROM=""
KEEP_ARGS=""
while [ $# -gt 0 ]; do
  case "$1" in
    -h | --help) usage; exit 0 ;;
    --snapshot) SNAP=$2; shift ;;
    --rebind-only) REBIND_ONLY=1 ;;
    --preflight) PREFLIGHT=1 ;;
    --record-only) RECORD_ONLY=1 ;;
    --runtime) RUNTIME_FROM=$2; shift ;;
    --keep-existing) KEEP_ARGS=--keep-existing ;;
    -*) die "unknown option $1 (see --help)" ;;
    *) [ -z "$HOST" ] || die "one host at a time"; HOST=$1 ;;
  esac
  shift
done

# shellcheck source=dev/fanout/fanout-common.sh
FANOUT_HOSTS_ONLY=1 . "$HERE/fanout-common.sh"
on() { local h=$1; shift; fanout_ssh "$h" "$@"; }
# incus reads a YAML config from a standard input that is not a terminal, and an ssh channel never ends: no stdin for it.
inc_on() { local h=$1; shift; on "$h" "$(printf '%q ' incus --project "$PROJECT" "$@") </dev/null" </dev/null; }

# ---- the LAN: addresses and the route check, for every transfer ------------------------------------------------------
lan_of() { fanout_lan "$1"; }
# route_check <from-host> <lan-address>: the route from <from-host> to the address must not use WireGuard (orbit or wg*).
route_check() {
  local route
  route=$(on "$1" "ip -o route get $2") || die "$1 cannot route to $2"
  case "$route" in *" dev orbit"* | *" dev wg"*) die "$1 routes $2 over WireGuard ($route); transfers go over the LAN only" ;; esac
  say "$1 -> $2 over the LAN via $(grep -o 'dev [^ ]*' <<<"$route")"
}
mbps() { awk -v b="$1" -v s="$2" 'BEGIN { if (s < 1) s = 1; printf "%.1f MB/s", b / s / 1e6 }'; }

# ---- --runtime: relay a built runtime between clones on the same host or over the LAN (Sabre never builds) ----
if [ -n "$RUNTIME_FROM" ]; then
  src_host=${RUNTIME_FROM%%:*} src_ct=${RUNTIME_FROM#*:}
  dst_host=${HOST%%:*} dst_ct=${HOST#*:}
  [ -n "$src_ct" ] && [ "$src_ct" != "$RUNTIME_FROM" ] && [ -n "$dst_ct" ] && [ "$dst_ct" != "$HOST" ] \
    || die "usage: $PROG --runtime <host>:<clone> <host>:<clone>"
  [ "$RUNTIME_FROM" != "$HOST" ] || die "runtime relay needs two different clones"
  for clone in "$src_ct" "$dst_ct"; do
    [[ "$clone" =~ ^[a-z][a-z0-9-]{1,40}[a-z0-9]$ ]] || die "invalid clone name"
  done
  runtime_on() {
    local host=$1
    shift
    if fanout_is_here "$host"; then bash -c "$1"; else on "$host" "$@"; fi
  }
  for endpoint in "$src_host:$src_ct" "$dst_host:$dst_ct"; do
    runtime_on "${endpoint%%:*}" "test -n \"\$(incus config get --project $PROJECT ${endpoint#*:} user.fanout-clone.base)\"" \
      || die "$endpoint is not a fan-out clone"
  done
  dst_lan=$(lan_of "$dst_host"); [ -n "$dst_lan" ] || die "no LAN address for $dst_host"
  [ "$src_host" = "$dst_host" ] || route_check "$src_host" "$dst_lan"
  commit=$(runtime_on "$src_host" "incus exec --project $PROJECT $src_ct -- sed -n 's/^commit=//p' /srv/orbit-runtime/current/VERSION" </dev/null)
  head=$(runtime_on "$dst_host" "incus exec --project $PROJECT $dst_ct -- git -C /srv/workspace -c 'safe.directory=*' rev-parse HEAD" </dev/null)
  [ "$commit" = "$head" ] || die "$src_host:$src_ct runs a runtime of ${commit:0:12}; $dst_host:$dst_ct is at ${head:0:12}. Bring them to one commit first."
  say "relaying the runtime of ${commit:0:12} from $src_host:$src_ct to $dst_host:$dst_ct ($dst_lan)"
  # A runtime with the message bus brings that and its unit. The destination keeps none of an earlier one, which would be of
  # another build.
  bus=
  [ "$(runtime_on "$src_host" "incus exec --project $PROJECT $src_ct -- sh -c 'cd /srv/orbit-runtime/current && if [ -e bin/orbit-bus ]; then echo bus; else echo none; fi'" </dev/null)" != bus ] \
    || bus="orbit-bus -C /srv/orbit-runtime/current/units orbit-bus.service"
  pack="incus exec --project $PROJECT $src_ct -- tar -cf - -C /srv/orbit-runtime/current/bin orbit-hub $bus -C /srv/orbit-agent/current/bin orbit-agent </dev/null"
  prepare="incus exec --project $PROJECT $dst_ct -- runuser -u agent -- sh -c 'mkdir -p /srv/workspace/target/release && cd /srv/workspace/target/release && rm -f orbit-bus orbit-bus.service' </dev/null"
  unpack="incus exec --project $PROJECT $dst_ct -- runuser -u agent -- tar -C /srv/workspace/target/release -xmf -"
  if [ "$src_host" = "$dst_host" ]; then
    runtime_on "$dst_host" "set -eo pipefail; $prepare; $pack | $unpack"
  else
    started=$(date +%s)
    # Send the release binaries directly between the hosts over the LAN.
    bytes=$(runtime_on "$src_host" "set -o pipefail; $pack \
      | ssh -o BatchMode=yes $dst_lan 'cat > /tmp/fanout-runtime-$dst_ct.tar && wc -c < /tmp/fanout-runtime-$dst_ct.tar'") \
      || die "the relay to $dst_host failed"
    secs=$(( $(date +%s) - started ))
    say "runtime: $bytes bytes in ${secs}s = $(mbps "$bytes" "$secs") over the LAN"
    runtime_on "$dst_host" "set -e; $prepare
      $unpack < /tmp/fanout-runtime-$dst_ct.tar
      rm -f /tmp/fanout-runtime-$dst_ct.tar" || die "cannot unpack the runtime in $dst_host:$dst_ct"
  fi
  runtime_on "$dst_host" "cd ~/$REMOTE_DIR && FANOUT_HOST=$dst_host bash -c '. ./fanout-common.sh; tooling_push $dst_ct; runtime_publish $dst_ct; wait_fleet $dst_ct 120; hub_ca_trust $dst_ct; fleet_join $dst_ct; fleet_converge $dst_ct'"
  say "$dst_host:$dst_ct runs the runtime of ${commit:0:12}"
  exit 0
fi

case "$HOST" in shark | sabre) ;; *) usage >&2; die "host: shark or sabre" ;; esac

t0=$SECONDS
beast_bridge_cidr=$(on "$BEAST" incus network get orbitinst0 ipv4.address) || die "$BEAST unreachable or without orbitinst0"
[[ "$beast_bridge_cidr" == */24 ]] || die "$BEAST orbitinst0 is $beast_bridge_cidr; a /24 is expected"
BEAST_BRIDGE=${beast_bridge_cidr%/*}
bridge=$(on "$HOST" incus network get orbitinst0 ipv4.address) || die "$HOST unreachable or without orbitinst0"
bridge_ip=${bridge%/*}
[[ "$bridge" == */24 ]] || die "$HOST orbitinst0 is $bridge; a /24 is expected"
address=${bridge_ip%.*}.198
say "$HOST: bridge $bridge (source $BEAST $BEAST_BRIDGE), base address $address"

sync_scripts() { on "$HOST" "mkdir -p ~/$REMOTE_DIR" && rsync -a -e "ssh -o BatchMode=yes" "$HERE/" "$(fanout_lan_route "$HOST"):$REMOTE_DIR/"; }
on_fanout() { on "$HOST" "cd ~/$REMOTE_DIR && FANOUT_HOST=$HOST bash -c $(printf '%q' ". ./fanout-common.sh && $1")"; }
start_destination_base() { on_fanout "start_admitted $NAME"; }

# The outer container's files Orbit wrote with the bridge address.
# shellcheck disable=SC2016,SC2086 # expanded in the container; one word per file
rebind_outer() {
  if [ "$BEAST_BRIDGE" != "$bridge_ip" ]; then
    inc_on "$HOST" exec "$NAME" -- sh -c 'set -e; old=$1; new=$2; shift 2; for f in "$@"; do [ ! -f "$f" ] || sed -i -E "s/$old([^0-9]|\$)/$new\1/g" "$f"; done
      if grep -lsE "$old([^0-9]|\$)" "$@"; then echo "still bound to the old bridge (above)" >&2; exit 1; fi' rebind "${BEAST_BRIDGE//./\\.}" "$bridge_ip" $REBIND_FILES \
      || die "the rebind of $BEAST_BRIDGE inside $HOST's $NAME failed"
  fi
  local np="localhost,127.0.0.1,::1,$bridge_ip,10.45.0.1,10.45.0.0/24,10.232.2.0/24"
  inc_on "$HOST" exec "$NAME" -- systemctl set-environment \
    "HTTP_PROXY=http://$bridge_ip:3128" "HTTPS_PROXY=http://$bridge_ip:3128" \
    "http_proxy=http://$bridge_ip:3128" "https_proxy=http://$bridge_ip:3128" \
    "NO_PROXY=$np" "no_proxy=$np" || true
  inner_proxy_dnat
}

# The inner fleet's proxy is the container's own address on the fleet network ($INNER_PROXY, the guests' gateway), never the
# host's bridge: a nested Node's own Instance bridge can hold the same address. A oneshot unit in the container DNATs
# $INNER_PROXY:3128 from the fleet network to the host's proxy, after nftables.service and at every boot.
INNER_PROXY=10.232.2.1
inner_proxy_dnat() {
  local nft unit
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
  inc_on "$HOST" exec "$NAME" -- sh -c 'set -e; printf "%s\n" "$1" > /etc/orbit/fanout-inner-proxy.nft
    printf "%s\n" "$2" > /etc/systemd/system/fanout-inner-proxy.service
    systemctl daemon-reload; systemctl enable --quiet fanout-inner-proxy.service; nft -f /etc/orbit/fanout-inner-proxy.nft
    nft list table ip fanout_inner_proxy | grep -q "dnat to $3:3128"' dnat "$nft" "$unit" "$bridge_ip" \
    || die "cannot set the inner proxy DNAT in $HOST's $NAME"
  say "inner proxy: $INNER_PROXY:3128 in $NAME forwards to the host's $bridge_ip:3128"
}
# shellcheck disable=SC2016 # expanded in the container and its guests
INNER_REBIND='set -e; old=$1; new=$2; shift 2
for g in "$@"; do
  for k in HTTP_PROXY HTTPS_PROXY http_proxy https_proxy NO_PROXY no_proxy; do
    v=$(incus config get "$g" "environment.$k")
    case "$v" in *"$new"*|"") ;; *) incus config set "$g" "environment.$k=$(printf "%s" "$v" | sed -E "s/$old([^0-9]|\$)/$new\1/g")" ;; esac
  done
  incus exec "$g" -- sh -c '"'"'old=$1; new=$2; files=$(grep -rlsIE "$old([^0-9]|\$)" /etc | grep -v "\.bak" || true)
    for f in $files; do sed -i -E "s/$old([^0-9]|\$)/$new\1/g" "$f"; done
    left=$(grep -rlsIE "$old([^0-9]|\$)" /etc | grep -v "\.bak" || true); [ -z "$left" ] || { echo "$left" >&2; exit 1; }
    echo "$(echo $files | wc -w) files"'"'"' rebind "$old" "$new" </dev/null | sed "s/^/  $g: /"
done'
rebind_inner() {
  say "rebinding $BEAST_BRIDGE to $INNER_PROXY (the container's own fleet address) in the inner fleet"
  # shellcheck disable=SC2086 # one word per guest
  inc_on "$HOST" exec "$NAME" -- sh -c "$INNER_REBIND" rebind "${BEAST_BRIDGE//./\\.}" "$INNER_PROXY" $INNER_GUESTS || die "the inner rebind in $HOST's $NAME failed"
  on_fanout "hub_proxy_ensure $NAME"
  # No service restarts in place: restarting nftables in the container flushes the ruleset, Incus's NAT for the inner bridge
  # with it. The guests stop first, then the container reboots and comes up as a clone would.
  on_fanout "inner_stop_guests $NAME" || die "the inner guests in $HOST's $NAME did not stop; $NAME keeps running"
  # A loaded host can miss the clean shutdown window; the guests are already stopped, so a forced stop loses nothing.
  inc_on "$HOST" stop "$NAME" --timeout 90 || inc_on "$HOST" stop "$NAME" --force || die "$HOST's $NAME did not stop"
  start_destination_base
  on_fanout "wait_fleet $NAME"
  on_fanout "hub_github_check $NAME" \
    || die "the inner gateway in $HOST's $NAME cannot reach api.github.com through its proxy after the rebind"
  say "the inner gateway reaches https://api.github.com through $INNER_PROXY:3128 (to $bridge_ip:3128)"
  # The rebind edits files, not what the inner nodes' Incus holds (the Instance profile's proxy, the Instance image). One
  # full node.converge renders those for this host, as orbit-base.sh refresh does on Beast, before the snapshot
  # step, so every clone of this copy starts converged.
  on_fanout "tooling_push $NAME && fleet_converge $NAME"
}

if [ "$REBIND_ONLY" = 1 ]; then
  inc_on "$HOST" info "$NAME" >/dev/null 2>&1 || die "$HOST has no $NAME"
  sync_scripts
  start_destination_base
  on_fanout "wait_fleet $NAME"
  rebind_outer
  rebind_inner
  on "$HOST" "FANOUT_HOST=$HOST ~/$REMOTE_DIR/orbit-base.sh $KEEP_ARGS snapshot" | grep -v '^  '
  say "$HOST's $NAME rebound to $bridge_ip and snapshotted in $((SECONDS - t0))s"
  exit 0
fi

# ---- the LAN sync: Beast pushes zfs streams to the host's LAN address ----------------------------------------------------
lan=$(lan_of "$HOST")
[ -n "$lan" ] || die "no LAN address for $HOST"
STATS=""

# sync_one <src dataset> <holding name>: brings <host>:<holding> to @snapshot-$SNAP. Appends "bytes seconds" to STATS.
sync_one() {
  local src=$1 dst=$HOLD/$2 have common="" rollback="" snaps size started secs
  have=$(on "$HOST" "sudo -n zfs list -H -t snapshot -o name -s createtxg $dst 2>/dev/null | sed 's/.*@//'" || true)
  if grep -qx "snapshot-$SNAP" <<<"$have"; then say "$HOST:$dst holds snapshot-$SNAP already"; return 0; fi
  snaps=$(on "$BEAST" "sudo -n zfs list -H -t snapshot -o name -s createtxg $SRC_POOL/$src | sed 's/.*@//'")
  grep -qx "snapshot-$SNAP" <<<"$snaps" || die "Beast has no $SRC_POOL/$src@snapshot-$SNAP"
  while read -r s; do grep -qx "$s" <<<"$have" && common=$s; done < <(sed "/^snapshot-$SNAP\$/q" <<<"$snaps")
  [ "$common" != "snapshot-$SNAP" ] || return 0
  if [ -n "$KEEP_ARGS" ]; then
    [ -z "$have" ] || [ "$common" = "$(tail -1 <<<"$have")" ] \
      || die "$HOST:$dst has holding snapshots beyond the newest common snapshot"
  elif [ -n "$common" ]; then
    rollback=-F
  fi
  local send="sudo -n zfs send -c ${common:+-i @$common} $SRC_POOL/$src@snapshot-$SNAP"
  size=$(on "$BEAST" "${send/zfs send/zfs send -nP} | awk '/^size/ { print \$2 }'")
  say "$2: ${common:+incremental from $common, }$(awk -v b="$size" 'BEGIN { printf "%.2f GB", b / 1e9 }') to $lan"
  started=$(date +%s)
  # A full stream into a new holding file system: never mounted. An incremental lands on an unmodified holding dataset.
  on "$BEAST" "set -o pipefail; $send | ssh -o BatchMode=yes -o ServerAliveInterval=30 $lan 'sudo -n zfs recv -u $rollback $( [ -z "$common" ] && [ "$2" = base-ct ] && echo "-o canmount=noauto -o mountpoint=none" ) $dst'" \
    || die "the zfs stream of $2 to $HOST ($lan) failed"
  secs=$(( $(date +%s) - started )); [ "$secs" -gt 0 ] || secs=1
  say "$2: $size bytes in ${secs}s = $(mbps "$size" "$secs") over the LAN"
  STATS+="$2 $size B ${secs}s $(mbps "$size" "$secs"); "
}

source_record=$(on "$BEAST" "python3 -c 'import json; d=json.load(open(\"$STATE/base.json\")); print(d[\"base\"], d[\"newest\"])'") \
  || die "cannot read Beast's fan-out base manifest ($STATE/base.json)"
read -r BEAST_BASE newest <<<"$source_record"
[ "$BEAST_BASE" = "$NAME" ] || die "unknown Beast fan-out base: $BEAST_BASE"
SNAP=${SNAP:-$newest}
[[ "$SNAP" =~ ^base-[a-zA-Z0-9-]+$ ]] || die "invalid Beast base snapshot: $SNAP"
source_volume=$(on "$BEAST" "incus query '/1.0/instances/$BEAST_BASE/snapshots/$SNAP?project=$PROJECT'" \
  | python3 -c 'import json,sys; print(json.load(sys.stdin)["devices"]["inner-pool"]["source"])') \
  || die "cannot read Beast's inner volume for $BEAST_BASE/$SNAP"
[[ "$source_volume" =~ ^inner-[a-zA-Z0-9-]+$ ]] || die "invalid Beast inner volume: $source_volume"
SRC_CT="containers/${PROJECT}_$BEAST_BASE"
SRC_INNER="custom/${PROJECT}_$source_volume"
SRC_POOL=$(on "$BEAST" incus storage get "$POOL" zfs.pool_name)
HPOOL=$(on "$HOST" incus storage get "$POOL" zfs.pool_name)
HOLD=${HPOOL%%/*}/mig-sync/$NAME
route_check "$BEAST" "$lan"

if [ "$PREFLIGHT" = 1 ]; then
  say "preflight: Beast $BEAST_BASE/$SNAP ($SRC_POOL/$SRC_CT, $SRC_POOL/$SRC_INNER) -> $HOST $HOLD/{base-ct,base-inner}, base $NAME at $address"
  on "$BEAST" "zfs list -H -o name,refer $SRC_POOL/$SRC_CT $SRC_POOL/$SRC_INNER" | sed 's/^/  source /'
  on "$HOST" "zfs list -H -o name,avail $HPOOL" | sed 's/^/  destination /'
  say "preflight only: nothing changed. The copy itself runs sudo -n zfs on Beast and $HOST."
  exit 0
fi
if [ "$RECORD_ONLY" = 0 ]; then
source_bytes=$(on "$BEAST" "sudo -n zfs get -Hp -o value volsize $SRC_POOL/$SRC_INNER@snapshot-$SNAP")
[[ "$source_bytes" =~ ^[1-9][0-9]*$ ]] || die "cannot read the size of Beast's $source_volume/$SNAP"

# 0. The host's scripts.
sync_scripts
on "$HOST" "sudo -n zfs list -H $HOLD >/dev/null 2>&1 || sudo -n zfs create -p -o canmount=off -o mountpoint=none $HOLD"

# 1. The streams.
t1=$SECONDS
sync_one "$SRC_CT" base-ct
sync_one "$SRC_INNER" base-inner
say "LAN sync done in $((SECONDS - t1))s: ${STATS:-nothing to send}"
fi

# 2. The host's ACL and, on a first copy, the container record: an empty container with the base's config, the host's address,
# the default profile, no proxy device.
on "$BEAST" "incus query /1.0/network-acls/$BEAST_BASE" | python3 -c '
import json, sys
d = json.load(sys.stdin)
text = json.dumps({"description": "Orbit fan-out base (the rules of Beast " + sys.argv[3] + ")", "egress": d.get("egress") or [],
                   "ingress": d.get("ingress") or [], "config": {"user.fanout-base": sys.argv[4]}})
print(text.replace(sys.argv[1] + "/32", sys.argv[2] + "/32"))' "$BEAST_BRIDGE" "$bridge_ip" "$BEAST_BASE" "$NAME" >"${TMPDIR:-/tmp}/acl-$NAME-$HOST.json"
on "$HOST" "incus network acl show $NAME >/dev/null 2>&1 && incus network acl edit $NAME || incus network acl create $NAME" <"${TMPDIR:-/tmp}/acl-$NAME-$HOST.json" >/dev/null
rm -f "${TMPDIR:-/tmp}/acl-$NAME-$HOST.json"

np="localhost,127.0.0.1,::1,$bridge_ip,10.45.0.1,10.45.0.0/24,10.232.2.0/24"
# The base's own config keys, as Beast holds them (no volatile, image or user keys): -c pairs for init, key=value for set.
# They go in at init: the project restricts containers to an isolated ID map (restricted.containers.privilege=isolated), so an
# empty record without security.idmap.isolated=true is refused. Set again on every run, so a partial run is completed.
cfg=()
while IFS= read -r kv; do cfg+=("$kv"); done < <(on "$BEAST" "incus query '/1.0/instances/$BEAST_BASE?project=$PROJECT'" | python3 -c '
import json, sys
d = json.load(sys.stdin)
for k, v in sorted(d["config"].items()):
    if not k.startswith(("volatile.", "image.", "user.")):
        print(k + "=" + v)')
printf '%s\n' "${cfg[@]}" | grep -qx 'security.idmap.isolated=true' || die "Beast's $BEAST_BASE has no security.idmap.isolated=true; the project requires it"
init_args=()
for kv in "${cfg[@]}"; do init_args+=(-c "$kv"); done
if ! inc_on "$HOST" info "$NAME" >/dev/null 2>&1; then
  on "$HOST" "incus list --all-projects -c n4 -f csv | grep -q '$address ' && exit 1 || exit 0" || die "$address is in use on $HOST"
  say "first copy: creating the $NAME record on $HOST (${cfg[*]})"
  inc_on "$HOST" init --empty "$NAME" --storage "$POOL" --profile default "${init_args[@]}" -c boot.autostart=false
fi
inc_on "$HOST" config set "$NAME" "${cfg[@]}"
# The devices, each added when missing (a rerun after a partial run completes them).
if [ "$(inc_on "$HOST" config device get "$NAME" root size 2>/dev/null || true)" != "$BASE_ROOT_SIZE" ]; then
  inc_on "$HOST" config device override "$NAME" root size="$BASE_ROOT_SIZE" >/dev/null 2>&1 || inc_on "$HOST" config device set "$NAME" root size="$BASE_ROOT_SIZE" >/dev/null 2>&1 \
    || inc_on "$HOST" config device add "$NAME" root disk pool="$POOL" path=/ size="$BASE_ROOT_SIZE"
fi
if inc_on "$HOST" config device get "$NAME" eth0 network >/dev/null 2>&1; then
  inc_on "$HOST" config device set "$NAME" eth0 network=orbitinst0 ipv4.address="$address" security.acls="$PROXY_ACL,$NAME"
else
  on "$HOST" "incus list --all-projects -c n4 -f csv | grep -v '^$NAME,' | grep -q '$address ' && exit 1 || exit 0" || die "$address is in use on $HOST"
  inc_on "$HOST" config device add "$NAME" eth0 nic network=orbitinst0 name=eth0 ipv4.address="$address" security.acls="$PROXY_ACL,$NAME" \
    security.acls.default.egress.action=reject security.acls.default.ingress.action=reject security.ipv4_filtering=true security.mac_filtering=true security.port_isolation=true
fi
inc_on "$HOST" config set "$NAME" \
  environment.HTTP_PROXY="http://$bridge_ip:3128" \
  environment.HTTPS_PROXY="http://$bridge_ip:3128" \
  environment.http_proxy="http://$bridge_ip:3128" \
  environment.https_proxy="http://$bridge_ip:3128" \
  environment.NO_PROXY="$np" \
  environment.no_proxy="$np" \
  user.fanout-base="$NAME" \
  boot.autostart=false
inc_on "$HOST" config set "$NAME" --property description="Orbit fan-out base: copy of Beast $BEAST_BASE/$SNAP"
if [ "$RECORD_ONLY" = 1 ]; then
  say "--record-only: the ACL and the $NAME record on $HOST are in place; nothing else changed"
  inc_on "$HOST" config show "$NAME" | grep -vE '^  volatile\.' | sed 's/^/  /'
  exit 0
fi

# 3. The container's root file system, updated in place from the holding snapshot (rsync): the base keeps its snapshots, which
# the host's clones were made from. Both sides are unshifted on disk (idmapped mounts), so ownership copies as it is.
say "rootfs: rsync from $HOLD/base-ct@snapshot-$SNAP into $NAME"
[ "$(on "$HOST" "incus list --project $PROJECT -c s -f csv '^$NAME\$'")" = STOPPED ] || on_fanout "stop_clean $NAME"
on "$HOST" "set -e
  V=$HOLD/view-ct; D=$HPOOL/containers/${PROJECT}_$NAME
  sudo -n zfs destroy $HOLD/view-ct 2>/dev/null || true
  sudo -n mkdir -p /var/tmp/fanout-sync-view /var/tmp/fanout-sync-dst
  sudo -n zfs clone -o readonly=on -o mountpoint=/var/tmp/fanout-sync-view $HOLD/base-ct@snapshot-$SNAP \$V
  sudo -n mount -t zfs \$D /var/tmp/fanout-sync-dst
  trap 'sudo -n umount /var/tmp/fanout-sync-dst; sudo -n zfs destroy $HOLD/view-ct' EXIT
  sudo -n rsync -aHAXS --numeric-ids --delete /var/tmp/fanout-sync-view/rootfs/ /var/tmp/fanout-sync-dst/rootfs/
  sudo -n du -sh /var/tmp/fanout-sync-dst/rootfs | cut -f1" | sed 's/^/  rootfs size: /'

# 4. The inner volume: a new Incus volume per base snapshot, a ZFS clone of the holding snapshot (no copy), and the base's
# inner-pool pointed at it. Older inner volumes stay while a clone or an older base snapshot uses them.
vol="inner-$NAME-$(cut -d- -f2,3 <<<"$SNAP")"
say "inner volume: $vol, a clone of $HOLD/base-inner@snapshot-$SNAP"
if ! inc_on "$HOST" storage volume show "$POOL" "$vol" >/dev/null 2>&1; then
  on "$HOST" "set -e; incus storage volume create --project $PROJECT $POOL $vol zfs.block_mode=true block.filesystem=btrfs block.mount_options=user_subvol_rm_allowed,discard size=${source_bytes}B security.shifted=true user.fanout-base=$NAME </dev/null
    D=$HPOOL/custom/${PROJECT}_$vol
    sudo -n zfs destroy \$D
    sudo -n zfs clone -o volmode=none -o incus:content_type=filesystem $HOLD/base-inner@snapshot-$SNAP \$D"
fi
if inc_on "$HOST" config device get "$NAME" inner-pool source >/dev/null 2>&1; then
  inc_on "$HOST" config device set "$NAME" inner-pool source="$vol"
else
  inc_on "$HOST" config device add "$NAME" inner-pool disk pool="$POOL" source="$vol" path=/srv/inner-pool
fi

# 6. Boot, rebind Beast's bridge address in the container, check egress.
say "starting $NAME; rebinding $BEAST_BRIDGE to $bridge_ip inside"
start_destination_base
for _ in $(seq 1 60); do inc_on "$HOST" exec "$NAME" -- systemctl is-system-running 2>/dev/null | grep -qE 'running|degraded' && break; sleep 2; done
rebind_outer
inc_on "$HOST" exec "$NAME" -- runuser -u agent -- bash -lc 'git ls-remote https://github.com/hardimpactdev/orbit.git HEAD >/dev/null' || die "$HOST's $NAME has no egress through $bridge_ip:3128"

# 8. Readiness, the inner rebind (with its reboot), then the host's base snapshot.
on_fanout "wait_fleet $NAME"
rebind_inner
on "$HOST" "FANOUT_HOST=$HOST ~/$REMOTE_DIR/orbit-base.sh $KEEP_ARGS snapshot" | grep -v '^  '
# Holding snapshots older than this one are dropped unless an inner volume is still cloned from them.
if [ -z "$KEEP_ARGS" ]; then
  on "$HOST" "for d in $HOLD/base-ct $HOLD/base-inner; do for s in \$(sudo -n zfs list -H -t snapshot -o name -s createtxg \$d | head -n -1); do sudo -n zfs destroy \$s 2>/dev/null || true; done; done"
fi
say "$HOST's $NAME is a fan-out base at $address, from Beast $BEAST_BASE/$SNAP, in $((SECONDS - t0))s (LAN: ${STATS:-nothing sent})"
