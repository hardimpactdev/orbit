#!/usr/bin/env bash
# Keep the Orbit fan-out base current: one command brings the stopped base to orbit's main head, builds and installs the
# runtime in its inner fleet, checks the inner Hub, and snapshots it, so every new clone starts current.
#
# Commands:
#   seed       Beast only, once: make the standalone base `orbit-base` from a full copy of a standalone Ubuntu 26.04
#              container's root file system (`--source`, copied through a second pool so nothing stays cloned
#              from it) paired with a brand-new clean btrfs custom volume `inner-orbit-base` (never copied from an older
#              btrfs volume). Attaches to `orbitinst0` with ACL `orbit-instances,orbit-base`, sets up the inner proxy
#              DNAT (10.232.2.1:3128 -> host bridge), resets nested Incus and bootstraps fresh Ubuntu 26.04 inner guests
#              (`gateway`, `app-dev`, `app-prod`), then refreshes (or snapshots with --no-refresh).
#   refresh    skip it all when idle: stopped, and the newest snapshot's record names main's head, these scripts,
#              a runtime and a healthy Hub. Otherwise: set the base's memory limit, start it
#              (capacity rule and guard), keep the inner hub.env (APP_KEY, ORBIT_DOMAIN_SUFFIX=test, WSS realtime),
#              its egress proxy drop-in (<prefix>-egress-proxy.conf), and the inner guests' limits, bring /srv/workspace
#              to main at origin/main, ensure the container-local Rust toolchain, build the runtime (orbit-hub, orbit-agent
#              and orbit-bus, release, under the host's cargo slots) when it does not fit HEAD and switch the inner fleet to it
#              (orbit-runtime-refresh; the message bus starts beside NATS once the new Hub has its database), trust the Fleet Root CA in gateway, check the inner Hub, keep the inner fleet
#              joined (fanout-fleet.py join), cap the inner guests' journals, converge both nodes in full and empty the
#              guests' package archives (fanout-fleet.py converge),
#              stop cleanly, snapshot the container and its inner volume as base-<YYYYMMDD-HHMM>-<orbit sha12>, record
#              it and prune.
#   snapshot   stop the base cleanly and snapshot it as it is (no update).
#   status     the manifest, the base's snapshots and whether the newest is behind main.
#   prune      delete base snapshots beyond the newest --keep, never one a clone was made from.
#
# Run it on the host (Beast refreshes; Shark and Sabre get copies: orbit-host-copy.sh). From the Mac:
#   ssh 192.168.6.20 '~/orbit-fanout/orbit-base.sh refresh'

set -euo pipefail
PROG=$(basename "$0")
# shellcheck source=dev/fanout/fanout-common.sh
. "$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/fanout-common.sh"

KEEP="${FANOUT_BASE_KEEP:-3}"
KEEP_EXISTING=0
FORCE=0
REFRESH_AFTER_SEED=1
BASE_ADDRESS="${FANOUT_BASE_ADDRESS:-}"
STAGE_POOL="${FANOUT_STAGE_POOL:-orbit-tasks}"

usage() {
  cat <<EOF
Usage:
  $PROG [options] seed
  $PROG [options] refresh
  $PROG [options] snapshot
  $PROG [options] status
  $PROG [options] prune

Options:
  --dry-run              print the changes, make none (host reads still run; the base is not started)
  --keep <n>             base snapshots to keep (default $KEEP); a snapshot a clone was made from is never deleted
  --keep-existing        refresh or snapshot without pruning
  --force                refresh: no idle skip; rebuild the runtime even when it fits HEAD
  --no-refresh           seed: snapshot the imported base as it is instead of refreshing it
  --address <ipv4>       seed: the base's address on $NETWORK (default .198 of the bridge's /24)
  --source <container>   seed: the standalone Ubuntu 26.04 container to copy rootfs from (required, or FANOUT_SOURCE)
  --base <container>     the base container (default $BASE)
  -h, --help

Records: $STATE/base.json on this host (and $BASE_RECORD in the base). Clones: orbit-clone.sh.
EOF
}

# The snapshot name: base-<YYYYMMDD-HHMM>-<orbit sha12>, with seconds when that name is taken.
snapshot_name() {
  local name
  name="base-$(date -u +%Y%m%d-%H%M)-${1:0:12}"
  inc snapshot show "$BASE" "$name" >/dev/null 2>&1 && name="base-$(date -u +%Y%m%d-%H%M%S)-${1:0:12}"
  echo "$name"
}

manifest_extras() {
  python3 -c 'import json,sys; print(json.dumps(dict(zip(["runtime_id","runtime_commit","tooling","health","source"], sys.argv[1:]))))' \
    "${RUNTIME_ID:-}" "${RUNTIME_COMMIT:-}" "${TOOLING:-}" "${HEALTH:-}" "${SOURCE_NOTE:-}"
}

write_base_record() {
  local text
  text=$(python3 -c 'import json,sys; print(json.dumps(dict(zip(["snapshot","orbit_sha","orbit_branch","created","runtime_id","runtime_commit","health","source","host"], sys.argv[1:])), indent=2))' \
    "$1" "$WS_NEW" "$ORBIT_BRANCH" "$(now_utc)" "${RUNTIME_ID:-}" "${RUNTIME_COMMIT:-}" "${HEALTH:-}" "${SOURCE_NOTE:-}" "$FANOUT_HOST")
  run_in "$text" inc exec "$BASE" -- sh -c "cat > $BASE_RECORD"
}

drop_partial_snapshot() { # drop_partial_snapshot <snap> <volume>
  inc snapshot show "$BASE" "$1" >/dev/null 2>&1 && { inc snapshot delete "$BASE" "$1" </dev/null || warn "cannot delete the partial snapshot $BASE/$1"; }
  inc storage volume snapshot show "$POOL" "$2" "$1" >/dev/null 2>&1 && { inc storage volume snapshot delete "$POOL" "$2" "$1" </dev/null || warn "cannot delete the partial snapshot $2/$1"; }
  return 0
}

# Snapshots the stopped base and its inner volume, records them. Both or nothing.
take_snapshot() {
  local snap=$1 volume
  volume=$(inner_volume_of "$BASE")
  inc snapshot show "$BASE" "$snap" >/dev/null 2>&1 && die "$BASE already has snapshot $snap"
  [ "$DRY_RUN" = 1 ] || [ "$(status_of "$BASE")" = STOPPED ] || die "$BASE is $(status_of "$BASE"), not STOPPED; no snapshot"
  run inc snapshot create "$BASE" "$snap" </dev/null || die "cannot snapshot $BASE as $snap; no snapshot taken"
  if ! run inc storage volume snapshot create "$POOL" "$volume" "$snap" </dev/null; then
    drop_partial_snapshot "$snap" "$volume"
    die "cannot snapshot the inner volume $volume as $snap; its container snapshot was removed, no snapshot taken"
  fi
  if [ "$DRY_RUN" = 1 ]; then say "dry run: would record $snap in $STATE/base.json"; return; fi
  if ! mstate manifest-add "$BASE" "$snap" "$WS_NEW" "$ORBIT_BRANCH" "$(now_utc)" "$(manifest_extras)"; then
    drop_partial_snapshot "$snap" "$volume"
    die "cannot record $snap in $STATE/base.json; its snapshots were removed"
  fi
}

cmd_prune() {
  local existing in_use doomed volume snap
  [ "$KEEP_EXISTING" = 1 ] && return 0
  existing=$(base_snapshots | paste -sd, -)
  in_use=$(snapshots_in_use | paste -sd, -)
  doomed=$(mstate prune "$KEEP" "$existing" "$in_use")
  [ -n "$doomed" ] || { say "prune: nothing to delete (keep $KEEP; in use by clones: ${in_use:-none})"; return; }
  volume=$(inner_volume_of "$BASE")
  for snap in $doomed; do
    say "prune: $snap"
    run inc snapshot delete "$BASE" "$snap"
    inc storage volume snapshot show "$POOL" "$volume" "$snap" >/dev/null 2>&1 && run inc storage volume snapshot delete "$POOL" "$volume" "$snap"
    [ "$DRY_RUN" = 1 ] || mstate manifest-drop "$snap"
  done
}

with_base_lock() {
  state_ready
  [ "$DRY_RUN" = 1 ] && return 0
  exec 8>"$STATE/base.lock"
  command -v flock >/dev/null 2>&1 || return 0
  flock -w 900 8 || die "another base operation holds $STATE/base.lock"
}

publish_snapshot() {
  with_lock
  take_snapshot "$1"
  cmd_prune
  release_lock
}

refresh_failed() { # refresh_failed <exit-code>
  [ "$1" = 0 ] && return 0
  release_lock
  warn "$PROG failed (exit $1): stopping $BASE; no snapshot taken, the manifest is unchanged (newest: $(newest_snapshot 2>/dev/null || echo none))"
  stop_after_failure "$BASE"
}
arm_failure_stop() {
  [ "$DRY_RUN" = 1 ] && return 0
  EXIT_HOOK=refresh_failed
  trap fanout_exit EXIT
  trap 'exit 130' INT
  trap 'exit 143' TERM HUP
}

guard_phase() {
  if [ "$DRY_RUN" = 0 ] && [ "${FANOUT_GUARD_SKIP:-0}" != 1 ]; then
    # shellcheck source=dev/fanout/fanout-slots.sh
    . "$FANOUT_HERE/fanout-slots.sh"
    MIG_WAIT_GUARD=1 mig_guard_or_refuse "$FANOUT_HOST"
  fi
}

idle_reason() { # idle_reason <orbit-head>
  local newest
  [ "$FORCE" = 1 ] && { echo "--force"; return; }
  [ "$(status_of "$BASE")" = STOPPED ] || { echo "$BASE is $(status_of "$BASE"), not STOPPED"; return; }
  newest=$(newest_snapshot)
  [ -n "$newest" ] || { echo "no base snapshot"; return; }
  mstate idle-check "$newest" "$1" "$TOOLING" 2>&1 || true
}

# The base brought current inside: workspace, Rust toolchain, runtime, health, Fleet Root CA, inner fleet. Needs the base running.
bring_current() {
  local t timings=()
  wait_outer_systemd "$BASE"
  if ! cx "$BASE" incus info "$INNER_HUB" >/dev/null 2>&1; then
    tooling_push "$BASE"
    t=$SECONDS; cx "$BASE" /root/inner-setup.sh || die "inner-setup.sh failed in $BASE"; timings+=("inner-setup $((SECONDS - t))s")
  fi
  if cx "$BASE" test -x "$RUNTIME_DIR/current/bin/orbit-hub" 2>/dev/null; then
    t=$SECONDS; wait_fleet "$BASE" 300 boot; timings+=("boot $((SECONDS - t))s")
  elif [ -n "$(runtime_id "$BASE")" ]; then
    die "the runtime in $BASE has no orbit-hub: $BASE was seeded before the Hub took that name; delete the base and seed it again"
  else
    say "$BASE: no runtime installed yet (initial seed); skipping pre-build gateway health check"
  fi
  hub_unit_fix "$BASE"
  hub_env_ensure "$BASE"
  hub_proxy_ensure "$BASE"
  inner_limits "$BASE"
  guard_phase
  t=$SECONDS; sync_workspace "$BASE"; timings+=("sources $((SECONDS - t))s")
  t=$SECONDS; rust_toolchain_ensure "$BASE"; timings+=("rust $((SECONDS - t))s")
  guard_phase
  t=$SECONDS; runtime_install "$BASE" "$FORCE"; timings+=("runtime $((SECONDS - t))s")
  RUNTIME_ID=$(runtime_id "$BASE") RUNTIME_COMMIT=$(runtime_commit "$BASE")
  wait_fleet "$BASE" 120
  hub_ca_trust "$BASE"
  HEALTH=ok
  t=$SECONDS; fleet_join "$BASE"; timings+=("fleet $((SECONDS - t))s")
  t=$SECONDS; fleet_converge "$BASE"; timings+=("converge $((SECONDS - t))s")
  TIMINGS="${timings[*]}"
}

cmd_refresh() {
  local t0=$SECONDS head idle snap
  exists_container "$BASE" || die "no base container $BASE in project $PROJECT (seed it first: $PROG seed, on Beast)"
  with_base_lock
  head=$(remote_head "$ORBIT_REPO" "$ORBIT_BRANCH")
  [ -n "$head" ] || die "cannot read the $ORBIT_BRANCH head from $ORBIT_REPO"
  TOOLING=$(tooling_digest)
  say "base $BASE ($(status_of "$BASE")); $ORBIT_BRANCH head ${head:0:12}"
  idle=$(idle_reason "$head")
  if [ -z "$idle" ]; then
    say "idle: $(newest_snapshot) is at the $ORBIT_BRANCH head with these scripts; nothing to refresh (--force refreshes anyway)"
    with_lock; cmd_prune; release_lock
    echo "snapshot  $(newest_snapshot) (current, refresh skipped)"
    return
  fi
  say "refresh needed: $idle"
  if [ "$DRY_RUN" = 1 ]; then
    cat <<EOF
  1. limits.memory $BASE_MEMORY on $BASE; start it (capacity rule and guard); wait for the inner Hub's health;
     hub.env (ORBIT_DOMAIN_SUFFIX=$INNER_DOMAIN_SUFFIX, WSS realtime); <prefix>-egress-proxy.conf drop-in on the inner
     Hub (proxy from the inner fleet, NO_PROXY $INNER_NO_PROXY); the inner guests' limits (inner-setup.sh limits)
  2. /srv/workspace: main at origin/main ${head:0:12} (refuse local changes to tracked files); container-local Rust toolchain
  3. cargo build --locked --release -p orbit-hub -p orbit-agent -p orbit-bus as agent, when the runtime does not fit HEAD;
     orbit-runtime-refresh: the Hub beside NATS, then its database, then orbit-bus, or the runtime from before again
  4. the inner Hub's health + Fleet Root CA trust; the inner fleet joined (fanout-fleet.py join: node:add only when needed,
     the agent, every role active); fanout-fleet.py converge, which must succeed: every inner guest's journal
     capped at 100M, one full node.converge of app-dev and app-prod, apt-get clean in every inner guest; then the
     previous runtime and agent builds go (orbit-runtime-refresh collect)
  5. stop ${INNER_GUESTS[*]}, then $BASE; snapshot it and its inner volume as base-<YYYYMMDD-HHMM>-${head:0:12}; record; prune to $KEEP
EOF
    return
  fi
  arm_failure_stop
  guard_phase
  base_limits "$BASE"
  start_admitted "$BASE"
  bring_current
  snap=$(snapshot_name "$WS_NEW")
  write_base_record "$snap"
  stop_clean "$BASE"
  publish_snapshot "$snap"
  # shellcheck disable=SC2034 # read by fanout_exit
  EXIT_HOOK=""
  say "refreshed in $((SECONDS - t0))s ($TIMINGS)"
  echo "snapshot  $snap"
  echo "orbit     $WS_NEW ($ORBIT_BRANCH)"
  echo "runtime   $RUNTIME_ID (build of ${RUNTIME_COMMIT:0:12})"
}

cmd_snapshot() {
  local snap
  exists_container "$BASE" || die "no base container $BASE in project $PROJECT"
  with_base_lock
  arm_failure_stop
  base_limits "$BASE"
  start_admitted "$BASE"
  [ "$DRY_RUN" = 1 ] || wait_fleet "$BASE" 300
  WS_NEW=$(as_agent "$BASE" "$WORKSPACE" git rev-parse HEAD 2>/dev/null || echo unknown)
  RUNTIME_ID=$(runtime_id "$BASE") RUNTIME_COMMIT=$(runtime_commit "$BASE") HEALTH=ok TOOLING=$(tooling_digest)
  snap=$(snapshot_name "$WS_NEW")
  [ "$DRY_RUN" = 1 ] || write_base_record "$snap"
  stop_clean "$BASE"
  publish_snapshot "$snap"
  # shellcheck disable=SC2034 # read by fanout_exit
  EXIT_HOOK=""
  echo "snapshot  $snap"
  echo "orbit     $WS_NEW"
}

# ---- seed: the standalone base on Beast (fresh inner btrfs volume + clean inner Ubuntu 26.04 fleet) ---------------------

address_free() {
  incus query "/1.0/instances?recursion=1&all-projects=true" | python3 -c '
import json, sys
for i in json.load(sys.stdin):
    for d in i.get("expanded_devices", {}).values():
        if d.get("type") == "nic" and d.get("ipv4.address") == sys.argv[1]:
            sys.exit(i["name"] + " holds " + sys.argv[1])' "$1"
}

cmd_seed() {
  local t0=$SECONDS t bridge bridge_ip prefix address stage_address src_json np
  [ "$FANOUT_HOST" = beast ] || die "seed runs on Beast; Shark and Sabre get copies (orbit-host-copy.sh)"
  exists_container "$BASE" && die "$BASE exists; refresh it ($PROG refresh)"
  exists_volume "inner-$BASE" && die "volume inner-$BASE exists"
  exists_acl "$BASE" && die "ACL $BASE exists"
  exists_acl "$PROXY_ACL" || die "host proxy ACL $PROXY_ACL not found"
  [ -n "$SOURCE_INSTANCE" ] || die "seed needs --source <container> (or FANOUT_SOURCE)"
  exists_container "$SOURCE_INSTANCE" || die "no source container $SOURCE_INSTANCE in project $PROJECT"
  [ "$(status_of "$SOURCE_INSTANCE")" = RUNNING ] || [ "$(status_of "$SOURCE_INSTANCE")" = STOPPED ] \
    || die "$SOURCE_INSTANCE is $(status_of "$SOURCE_INSTANCE")"
  src_json=$(incus query "/1.0/instances/$SOURCE_INSTANCE?project=$PROJECT")
  bridge=$(incus network get "$NETWORK" ipv4.address)
  [[ "$bridge" == */24 ]] || die "$NETWORK is $bridge; a /24 is expected"
  bridge_ip=${bridge%/*}
  prefix=${bridge_ip%.*}
  address=${BASE_ADDRESS:-$prefix.198}
  address_free "$address" || die "pick another --address"
  # The stage container needs an address of its own while both exist (Incus refuses two NICs with one static address).
  stage_address=""
  for h in 197 196 195 194 193 192 191 190; do address_free "$prefix.$h" 2>/dev/null && { stage_address=$prefix.$h; break; }; done
  [ -n "$stage_address" ] || die "no free stage address in $prefix.190-197"
  say "seed: $BASE from $SOURCE_INSTANCE rootfs + fresh inner-$BASE ($INNER_VOLUME_SIZE btrfs), network $NETWORK ($bridge_ip), address $address, ACL $PROXY_ACL,$BASE"
  if [ "$DRY_RUN" = 1 ]; then
    cat <<EOF
  1. create fresh btrfs custom volume $POOL/inner-$BASE ($INNER_VOLUME_SIZE, zfs.block_mode=true, security.shifted=true)
  2. incus copy $SOURCE_INSTANCE --instance-only -> $STAGE_POOL (full) -> $BASE on $POOL (root $BASE_ROOT_SIZE); delete stage container
  3. unset volatile MAC and ID map keys; ACL $BASE for $bridge_ip/32; eth0 on $NETWORK ($address, ACL $PROXY_ACL,$BASE);
     explicit proxy env vars for $bridge_ip:3128; fence upstream and GitHub token timer at $FENCE_MARKER
  4. boot $BASE, remove stale files, rebind outer proxy files + DNAT ($INNER_PROXY:3128 -> $bridge_ip:3128),
     reset nested Incus cleanly, run inner-setup.sh to bootstrap fresh Ubuntu 26.04 gateway, app-dev and app-prod
  5. refresh (or snapshot with --no-refresh)
EOF
    return
  fi
  with_base_lock
  # 1. Brand-new clean btrfs volume directly on $POOL so its fsid has no METADATA_UUID flag and clones cleanly with `incus storage volume copy`.
  t=$SECONDS
  inc storage volume create "$POOL" "inner-$BASE" \
    size="$INNER_VOLUME_SIZE" \
    zfs.block_mode=true \
    block.filesystem=btrfs \
    block.mount_options=user_subvol_rm_allowed,discard \
    security.shifted=true \
    user.fanout-base="$BASE" </dev/null || die "cannot create inner volume $POOL/inner-$BASE"
  say "fresh inner volume inner-$BASE created in $((SECONDS - t))s ($INNER_VOLUME_SIZE btrfs)"

  # 2. Full rootfs copy through $STAGE_POOL so $BASE has no ZFS origin in $SOURCE_INSTANCE.
  local tmp_ct="fanout-seed-$$"
  t=$SECONDS
  inc copy "$SOURCE_INSTANCE" "$tmp_ct" --instance-only --storage "$STAGE_POOL" \
    -d "inner-pool,source=inner-$BASE" \
    -d "eth0,network=$NETWORK" \
    -d "eth0,ipv4.address=$stage_address" \
    -d "eth0,security.acls=$PROXY_ACL" \
    -c boot.autostart=false </dev/null || die "cannot copy $SOURCE_INSTANCE to $STAGE_POOL"
  inc copy "$tmp_ct" "$BASE" --instance-only --storage "$POOL" \
    -d "eth0,network=$NETWORK" \
    -d "eth0,ipv4.address=$address" \
    -d "eth0,security.acls=$PROXY_ACL" </dev/null || die "cannot copy the root file system back to $POOL"
  inc delete "$tmp_ct" </dev/null || warn "cannot delete $tmp_ct"
  say "root file system copied in $((SECONDS - t))s"

  # 3. Clean identity, ACL, root size, explicit proxy env vars (overriding default profile), no proxy devices, fence before first boot.
  inc config unset "$BASE" volatile.eth0.hwaddr 2>/dev/null || true
  for k in volatile.idmap.base volatile.idmap.current volatile.idmap.next volatile.last_state.idmap volatile.eth0.host_name; do
    inc config unset "$BASE" "$k" 2>/dev/null || true
  done
  inc config device set "$BASE" root size="$BASE_ROOT_SIZE" </dev/null \
    || inc config device override "$BASE" root size="$BASE_ROOT_SIZE" </dev/null
  python3 -c '
import json, sys
base, bridge_ip = sys.argv[1], sys.argv[2]
print(json.dumps({
    "description": f"Orbit fan-out base {base}",
    "egress": [{
        "action": "allow",
        "destination": f"{bridge_ip}/32",
        "protocol": "tcp",
        "destination_port": "1025",
        "description": "Orbit development SMTP",
        "state": "enabled",
    }],
    "ingress": [{
        "action": "allow",
        "source": f"{bridge_ip}/32",
        "protocol": "tcp",
        "destination_port": "8080",
        "state": "enabled",
    }],
    "config": {"user.fanout-base": base},
}))' "$BASE" "$bridge_ip" | incus network acl create "$BASE" || die "cannot create ACL $BASE"
  inc config device set "$BASE" eth0 \
    network="$NETWORK" \
    ipv4.address="$address" \
    security.acls="$PROXY_ACL,$BASE" \
    security.acls.default.egress.action=reject \
    security.acls.default.ingress.action=reject \
    security.ipv4_filtering=true \
    security.mac_filtering=true \
    security.port_isolation=true </dev/null
  python3 -c 'import json,sys; [print(k) for k,v in json.load(sys.stdin)["devices"].items() if v.get("type")=="proxy"]' <<<"$src_json" \
    | while read -r dev; do inc config device remove "$BASE" "$dev" </dev/null || true; done
  np="localhost,127.0.0.1,::1,$bridge_ip,10.45.0.1,10.45.0.0/24,10.232.2.0/24"
  inc config set "$BASE" \
    boot.autostart=false \
    environment.HTTP_PROXY="http://$bridge_ip:3128" \
    environment.HTTPS_PROXY="http://$bridge_ip:3128" \
    environment.http_proxy="http://$bridge_ip:3128" \
    environment.https_proxy="http://$bridge_ip:3128" \
    environment.NO_PROXY="$np" \
    environment.no_proxy="$np" \
    user.fanout-base="$BASE" \
    user.fanout-base.source="$SOURCE_INSTANCE" </dev/null
  inc config set "$BASE" --property description="Orbit fan-out base (standalone, seeded from $SOURCE_INSTANCE $(now_utc))" </dev/null
  base_limits "$BASE"
  push_fence "$BASE" "$FENCE_MARKER" "Orbit fan-out base, not an Orbit Instance." "$SOURCE_INSTANCE"
  SOURCE_NOTE="seeded from $SOURCE_INSTANCE rootfs + fresh inner-$BASE $(now_utc)"
  release_lock 2>/dev/null || true
  exec 8>&-

  # 4. Boot $BASE, strip stale artifacts, rebind proxy + DNAT, reset nested Incus and bootstrap fresh Ubuntu 26.04 inner fleet.
  arm_failure_stop
  start_admitted "$BASE"
  wait_outer_systemd "$BASE"
  for u in "${FENCE_UNITS[@]}"; do
    cx "$BASE" systemctl is-active --quiet "$u" && die "$u is active in $BASE"
  done
  # shellcheck disable=SC2016 # expanded in the container
  cx "$BASE" sh -c 'set -e
    base=$1
    echo "$base" > /etc/hostname
    hostname "$base"
    sed -i -E "s/(^127\.0\.1\.1[[:space:]].*)/127.0.1.1 $base/" /etc/hosts || true
    rm -rf /srv/workspace/target
    systemctl daemon-reload
    mkdir -p /etc/orbit
    printf "N\n" > /etc/orbit/apparmor-off' clean "$BASE" || die "cannot clean stale files in $BASE"
  outer_proxy_rebind "$BASE" "$bridge_ip"
  # Re-init nested Incus against the empty /srv/inner-pool volume so no stale DB state from $SOURCE_INSTANCE remains.
  # shellcheck disable=SC2016 # expanded in the container
  cx "$BASE" bash -c 'set -euo pipefail
    systemctl stop incus.service incus.socket 2>/dev/null || true
    rm -rf /var/lib/incus/*
    [ ! -f /etc/nftables.conf ] || nft -f /etc/nftables.conf
    nft -f /etc/orbit/fanout-inner-proxy.nft
    systemctl start incus.socket incus.service
    for _ in $(seq 1 30); do incus info >/dev/null 2>&1 && break; sleep 1; done
    incus info >/dev/null 2>&1 || { echo "nested incus did not start" >&2; exit 1; }
    incus admin init --minimal </dev/null' || die "cannot initialize nested Incus in $BASE"
  tooling_push "$BASE"
  t=$SECONDS
  cx "$BASE" /root/inner-setup.sh || die "inner-setup.sh failed in $BASE"
  say "fresh inner fleet bootstrapped in $((SECONDS - t))s"
  # shellcheck disable=SC2034 # read by fanout_exit
  EXIT_HOOK=""
  say "seeded $BASE in $((SECONDS - t0))s; $([ "$REFRESH_AFTER_SEED" = 1 ] && echo refreshing || echo snapshotting)"
  if [ "$REFRESH_AFTER_SEED" = 1 ]; then
    DISCARD_LOCAL=1 FORCE=1 cmd_refresh
  else
    cmd_snapshot
  fi
}

cmd_status() {
  local newest rec orbit head
  echo "base $BASE ($(status_of "$BASE")), project $PROJECT, host $FANOUT_HOST, records $STATE"
  newest=$(newest_snapshot)
  echo "snapshots: $(base_snapshots | paste -sd' ' -)"
  echo "in use by clones: $(snapshots_in_use | paste -sd' ' -)"
  [ -n "$newest" ] || { echo "no base snapshot"; return; }
  rec=$(mstate manifest-get "$newest" 2>/dev/null || true)
  echo "newest: $newest ${rec:-(not in the manifest)}"
  orbit=$(python3 -c 'import json,sys; print(json.loads(sys.argv[1] or "{}").get("orbit_sha") or "")' "$rec")
  head=$(remote_head "$ORBIT_REPO" "$ORBIT_BRANCH")
  [ -n "$orbit" ] && [ -n "$head" ] && { [ "$orbit" = "$head" ] && echo "orbit ${orbit:0:12} = $ORBIT_BRANCH head" || echo "orbit ${orbit:0:12} BEHIND $ORBIT_BRANCH head ${head:0:12}"; }
  return 0
}

[[ "${BASH_SOURCE[0]}" == "$0" ]] || return 0

ARGS=()
while [ $# -gt 0 ]; do
  case "$1" in
    --dry-run) DRY_RUN=1 ;;
    --keep) KEEP=$2; shift ;;
    --keep-existing) KEEP_EXISTING=1 ;;
    --force) FORCE=1 ;;
    --no-refresh) REFRESH_AFTER_SEED=0 ;;
    --address) BASE_ADDRESS=$2; shift ;;
    --source) SOURCE_INSTANCE=$2; shift ;;
    --base) BASE=$2; shift ;;
    -h | --help) usage; exit 0 ;;
    -*) die "unknown option $1 (see --help)" ;;
    *) ARGS+=("$1") ;;
  esac
  shift
done
set -- "${ARGS[@]+"${ARGS[@]}"}"
[[ "$KEEP" =~ ^[1-9][0-9]*$ ]] || die "--keep $KEEP: a whole number of 1 or more"
command -v incus >/dev/null || die "incus not found"
command -v python3 >/dev/null || die "python3 not found"
[ "$DRY_RUN" = 1 ] && say "dry run: no changes"

case "${1:-}" in
  seed) cmd_seed ;;
  refresh) cmd_refresh ;;
  snapshot) cmd_snapshot ;;
  status) cmd_status ;;
  prune) with_lock; cmd_prune ;;
  *) usage; exit 1 ;;
esac
