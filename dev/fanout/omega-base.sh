#!/usr/bin/env bash
# Keep the Omega fan-out base current: one command brings the stopped base to orbit-omega's main head, builds and installs the
# runtime in its inner fleet, checks the inner Gateway, and snapshots it, so every new clone starts current.
#
# Adapted from orbit-omega-panel-old scripts/migration-base.sh (the migration weekend). Same shape: idle skip, admitted start,
# a failure stops the base and takes no snapshot, container and inner volume snapshotted together, manifest, prune.
#
# Commands:
#   seed       Beast only, once: make the standalone base `omega-base` from full copies of the running Orbit Instance
#              instance-4401 (its root file system and its inner volume, separately, through a second pool so nothing
#              stays cloned from 4401; 4401 gets no lasting snapshot, no stop and no config change). The base gets its own address, ACL (4401's
#              rules), inner volume `inner-omega-base`, and the T3 and GitHub token fence. Then a refresh (or, with
#              --no-refresh, a plain snapshot).
#   refresh    skip it all when idle: stopped, and the newest snapshot's record names main's head, these scripts, the inner base
#              snapshots, a runtime and a healthy Gateway. Otherwise: set the base's memory limit, start it (capacity rule and
#              guard), wait for the inner Gateway (lifting the inner orbit-gateway unit's start limit), keep the inner
#              gateway.env (APP_KEY, ORBIT_DOMAIN_SUFFIX=omega), its egress proxy drop-in (<prefix>-egress-proxy.conf),
#              and the inner guests' limits, bring /srv/workspace to main at
#              origin/main, build the runtime (gateway and agent, release, under the host's cargo slots) when it does not fit
#              HEAD and switch the inner fleet to it (omega-runtime-refresh), check the inner Gateway, keep the inner fleet
#              joined (fanout-fleet.py join: app-dev and app-prod online through node:add, re-joined only when needed, with the
#              Gateway's agent and every role active), converge both nodes in full (a failed converge fails the refresh),
#              retake the inner guests' `base` snapshots, stop cleanly, snapshot the container and its inner volume as
#              base-<YYYYMMDD-HHMM>-<omega sha12>, record it and prune.
#   snapshot   stop the base cleanly and snapshot it as it is (no update).
#   status     the manifest, the base's snapshots and whether the newest is behind main.
#   prune      delete base snapshots beyond the newest --keep, never one a clone was made from.
#
# Run it on the host (Beast refreshes; Shark and Sabre get copies: omega-host-copy.sh). From the Mac:
#   ssh 192.168.6.20 '~/omega-fanout/omega-base.sh refresh'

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
  --source <container>   seed: the Orbit Instance to copy (default $SOURCE_INSTANCE)
  --base <container>     the base container (default $BASE)
  -h, --help

Records: $STATE/base.json on this host (and $BASE_RECORD in the base). Clones: omega-clone.sh.
EOF
}

# The snapshot name: base-<YYYYMMDD-HHMM>-<omega sha12>, with seconds when that name is taken.
snapshot_name() {
  local name
  name="base-$(date -u +%Y%m%d-%H%M)-${1:0:12}"
  inc snapshot show "$BASE" "$name" >/dev/null 2>&1 && name="base-$(date -u +%Y%m%d-%H%M%S)-${1:0:12}"
  echo "$name"
}

manifest_extras() {
  python3 -c 'import json,sys; print(json.dumps(dict(zip(["runtime_id","runtime_commit","tooling","inner_base","health","source"], sys.argv[1:]))))' \
    "${RUNTIME_ID:-}" "${RUNTIME_COMMIT:-}" "${TOOLING:-}" "${INNER_BASE_AT:-}" "${HEALTH:-}" "${SOURCE_NOTE:-}"
}

write_base_record() {
  local text
  text=$(python3 -c 'import json,sys; print(json.dumps(dict(zip(["snapshot","omega_sha","omega_branch","created","runtime_id","runtime_commit","inner_base","health","source","host"], sys.argv[1:])), indent=2))' \
    "$1" "$WS_NEW" "$OMEGA_BRANCH" "$(now_utc)" "${RUNTIME_ID:-}" "${RUNTIME_COMMIT:-}" "${INNER_BASE_AT:-}" "${HEALTH:-}" "${SOURCE_NOTE:-}" "$FANOUT_HOST")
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
  if ! mstate manifest-add "$BASE" "$snap" "$WS_NEW" "$OMEGA_BRANCH" "$(now_utc)" "$(manifest_extras)"; then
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

idle_reason() { # idle_reason <omega-head>
  local newest
  [ "$FORCE" = 1 ] && { echo "--force"; return; }
  [ "$(status_of "$BASE")" = STOPPED ] || { echo "$BASE is $(status_of "$BASE"), not STOPPED"; return; }
  newest=$(newest_snapshot)
  [ -n "$newest" ] || { echo "no base snapshot"; return; }
  mstate idle-check "$newest" "$1" "$TOOLING" 2>&1 || true
}

# The base brought current inside: workspace, runtime, health, inner base. Needs the base running.
bring_current() {
  local t timings=()
  t=$SECONDS; wait_fleet "$BASE" 300 boot; timings+=("boot $((SECONDS - t))s")
  gateway_unit_fix "$BASE"
  gateway_env_ensure "$BASE"
  gateway_proxy_ensure "$BASE"
  inner_limits "$BASE"
  guard_phase
  t=$SECONDS; sync_workspace "$BASE"; timings+=("sources $((SECONDS - t))s")
  guard_phase
  t=$SECONDS; runtime_install "$BASE" "$FORCE"; timings+=("runtime $((SECONDS - t))s")
  RUNTIME_ID=$(runtime_id "$BASE") RUNTIME_COMMIT=$(runtime_commit "$BASE")
  wait_fleet "$BASE" 120
  HEALTH=ok
  wait_fleet "$BASE" 120
  t=$SECONDS; fleet_join "$BASE"; timings+=("fleet $((SECONDS - t))s")
  t=$SECONDS; fleet_converge "$BASE"; timings+=("converge $((SECONDS - t))s")
  t=$SECONDS; inner_retake_base "$BASE"; timings+=("inner base $((SECONDS - t))s")
  TIMINGS="${timings[*]}"
}

cmd_refresh() {
  local t0=$SECONDS head idle snap
  exists_container "$BASE" || die "no base container $BASE in project $PROJECT (seed it first: $PROG seed, on Beast)"
  with_base_lock
  head=$(remote_head "$OMEGA_REPO" "$OMEGA_BRANCH")
  [ -n "$head" ] || die "cannot read the $OMEGA_BRANCH head from $OMEGA_REPO"
  TOOLING=$(tooling_digest)
  say "base $BASE ($(status_of "$BASE")); $OMEGA_BRANCH head ${head:0:12}"
  idle=$(idle_reason "$head")
  if [ -z "$idle" ]; then
    say "idle: $(newest_snapshot) is at the $OMEGA_BRANCH head with these scripts; nothing to refresh (--force refreshes anyway)"
    with_lock; cmd_prune; release_lock
    echo "snapshot  $(newest_snapshot) (current, refresh skipped)"
    return
  fi
  say "refresh needed: $idle"
  if [ "$DRY_RUN" = 1 ]; then
    cat <<EOF
  1. limits.memory $BASE_MEMORY on $BASE; start it (capacity rule and guard); wait for the inner Gateway's health;
     ORBIT_DOMAIN_SUFFIX=$INNER_DOMAIN_SUFFIX in the inner gateway.env; <prefix>-egress-proxy.conf drop-in on the inner
     Gateway (proxy from the inner fleet, NO_PROXY $INNER_NO_PROXY); the inner guests' limits (inner-setup.sh limits)
  2. /srv/workspace: main at origin/main ${head:0:12} (refuse local changes to tracked files)
  3. cargo build --locked --release -p orbit-gateway -p orbit-agent as agent, when the runtime does not fit HEAD; omega-runtime-refresh
  4. the inner Gateway's health; the inner fleet joined (fanout-fleet.py join: node:add only when needed, the agent, every role active);
     one full node.converge of app-dev and app-prod (fanout-fleet.py converge), which must succeed
     stop ${INNER_GUESTS[*]} and retake their base snapshots
  5. stop $BASE; snapshot it and its inner volume as base-<YYYYMMDD-HHMM>-${head:0:12}; record; prune to $KEEP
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
  echo "omega     $WS_NEW ($OMEGA_BRANCH)"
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
  inner_retake_base "$BASE"
  snap=$(snapshot_name "$WS_NEW")
  [ "$DRY_RUN" = 1 ] || write_base_record "$snap"
  stop_clean "$BASE"
  publish_snapshot "$snap"
  # shellcheck disable=SC2034 # read by fanout_exit
  EXIT_HOOK=""
  echo "snapshot  $snap"
  echo "omega     $WS_NEW"
}

# ---- seed: the standalone base from full copies of the source Instance (Beast) --- ----------------------------------------

address_free() {
  incus query "/1.0/instances?recursion=1&all-projects=true" | python3 -c '
import json, sys
for i in json.load(sys.stdin):
    for d in i.get("expanded_devices", {}).values():
        if d.get("type") == "nic" and d.get("ipv4.address") == sys.argv[1]:
            sys.exit(i["name"] + " holds " + sys.argv[1])' "$1"
}

cmd_seed() {
  local t0=$SECONDS t bridge prefix address stage_address src_volume src_json
  [ "$FANOUT_HOST" = beast ] || die "seed runs on Beast; Shark and Sabre get copies (omega-host-copy.sh)"
  exists_container "$BASE" && die "$BASE exists; refresh it ($PROG refresh)"
  exists_volume "inner-$BASE" && die "volume inner-$BASE exists"
  exists_acl "$BASE" && die "ACL $BASE exists"
  exists_container "$SOURCE_INSTANCE" || die "no source Instance $SOURCE_INSTANCE in project $PROJECT"
  [ "$(status_of "$SOURCE_INSTANCE")" = RUNNING ] || [ "$(status_of "$SOURCE_INSTANCE")" = STOPPED ] \
    || die "$SOURCE_INSTANCE is $(status_of "$SOURCE_INSTANCE")"
  src_json=$(incus query "/1.0/instances/$SOURCE_INSTANCE?project=$PROJECT")
  src_volume=$(python3 -c 'import json,sys; print(json.load(sys.stdin)["devices"].get("inner-pool",{}).get("source",""))' <<<"$src_json")
  [ -n "$src_volume" ] || die "$SOURCE_INSTANCE has no inner-pool device"
  bridge=$(incus network get "$NETWORK" ipv4.address)
  [[ "$bridge" == */24 ]] || die "$NETWORK is $bridge; a /24 is expected"
  prefix=${bridge%.*}
  address=${BASE_ADDRESS:-$prefix.198}
  address_free "$address" || die "pick another --address"
  # The stage container needs an address of its own while both exist (Incus refuses two NICs with one static address).
  stage_address=""
  for h in 197 196 195 194 193 192 191 190; do address_free "$prefix.$h" 2>/dev/null && { stage_address=$prefix.$h; break; }; done
  [ -n "$stage_address" ] || die "no free stage address in $prefix.190-197"
  say "seed: $BASE from $SOURCE_INSTANCE (inner volume $src_volume), address $address, ACL $BASE"
  if [ "$DRY_RUN" = 1 ]; then
    cat <<EOF
  1. incus storage volume copy $POOL/$src_volume -> $STAGE_POOL (full) -> $POOL/inner-$BASE; the stage volume deleted
  2. incus copy $SOURCE_INSTANCE --instance-only -> $STAGE_POOL (full) -> $BASE on $POOL; the stage container deleted
  3. unset the source's volatile MAC and ID map keys; ACL $BASE from ${SOURCE_INSTANCE}'s rules; eth0 $address; fence T3 and the token timer
  4. refresh (or snapshot with --no-refresh)
EOF
    return
  fi
  with_base_lock
  # 1-2. Two full copies through a second pool: an Incus copy inside one ZFS pool is a ZFS clone that would keep a snapshot
  # of 4401's datasets alive, and the project blocks exports (restricted backups). A copy between pools is a full stream,
  # so the base has no origin in 4401 (as mig-base had none in 4321). Incus takes and removes a temporary snapshot of the
  # running source for each copy; nothing else touches it.
  local tmp_ct="fanout-seed-$$" tmp_vol="inner-fanout-seed-$$"
  t=$SECONDS
  inc storage volume copy "$POOL/$src_volume" "$STAGE_POOL/$tmp_vol" --volume-only </dev/null || die "cannot copy $src_volume to $STAGE_POOL"
  inc storage volume copy "$STAGE_POOL/$tmp_vol" "$POOL/inner-$BASE" --volume-only </dev/null || die "cannot copy the inner volume back to $POOL"
  inc storage volume delete "$STAGE_POOL" "$tmp_vol" </dev/null || warn "cannot delete $STAGE_POOL/$tmp_vol"
  inc storage volume set "$POOL" "inner-$BASE" user.fanout-base="$BASE"
  say "inner volume inner-$BASE copied in $((SECONDS - t))s ($(inc storage volume get "$POOL" "inner-$BASE" size))"
  t=$SECONDS
  inc copy "$SOURCE_INSTANCE" "$tmp_ct" --instance-only --storage "$STAGE_POOL" -d "inner-pool,source=inner-$BASE" \
    -d "eth0,ipv4.address=$stage_address" -c boot.autostart=false </dev/null || die "cannot copy $SOURCE_INSTANCE to $STAGE_POOL"
  inc copy "$tmp_ct" "$BASE" --instance-only --storage "$POOL" -d "eth0,ipv4.address=$address" </dev/null || die "cannot copy the root file system back to $POOL"
  inc delete "$tmp_ct" </dev/null || warn "cannot delete $tmp_ct"
  say "root file system copied in $((SECONDS - t))s"
  # 3. Its own identity on the bridge and in the ID map; its own ACL; no proxy devices; the fence before the first boot.
  inc config unset "$BASE" volatile.eth0.hwaddr || true
  for k in volatile.idmap.base volatile.idmap.current volatile.idmap.next volatile.last_state.idmap volatile.eth0.host_name; do
    inc config unset "$BASE" "$k" 2>/dev/null || true
  done
  incus query "/1.0/network-acls/$SOURCE_INSTANCE" | python3 -c '
import json, sys
d = json.load(sys.stdin)
print(json.dumps({"description": "Omega fan-out base " + sys.argv[1] + " (the rules of " + sys.argv[2] + ")",
                  "egress": d.get("egress") or [], "ingress": d.get("ingress") or [], "config": {"user.fanout-base": sys.argv[1]}}))' \
    "$BASE" "$SOURCE_INSTANCE" | incus network acl create "$BASE" || die "cannot create ACL $BASE"
  inc config device set "$BASE" eth0 security.acls="orbitinst0-proxy,$BASE"
  python3 -c 'import json,sys; [print(k) for k,v in json.load(sys.stdin)["devices"].items() if v.get("type")=="proxy"]' <<<"$src_json" \
    | while read -r dev; do inc config device remove "$BASE" "$dev" || true; done
  inc config set "$BASE" boot.autostart=false user.fanout-base="$BASE" user.fanout-base.source="$SOURCE_INSTANCE"
  inc config set "$BASE" --property description="Omega fan-out base (standalone, seeded from $SOURCE_INSTANCE $(now_utc))"
  push_fence "$BASE" /etc/orbit/omega-fanout "Omega fan-out base or clone, not an Orbit Instance. /etc/orbit still names $SOURCE_INSTANCE." "$SOURCE_INSTANCE"
  SOURCE_NOTE="seeded from $SOURCE_INSTANCE (full copies) $(now_utc)"
  release_lock 2>/dev/null || true
  exec 8>&-
  say "seeded $BASE in $((SECONDS - t0))s; $([ "$REFRESH_AFTER_SEED" = 1 ] && echo refreshing || echo snapshotting)"
  if [ "$REFRESH_AFTER_SEED" = 1 ]; then
    # The seed is a copy of someone's checkout: local changes there stay in the source.
    DISCARD_LOCAL=1 FORCE=1 cmd_refresh
  else
    cmd_snapshot
  fi
}

cmd_status() {
  local newest rec omega head
  echo "base $BASE ($(status_of "$BASE")), project $PROJECT, host $FANOUT_HOST, records $STATE"
  newest=$(newest_snapshot)
  echo "snapshots: $(base_snapshots | paste -sd' ' -)"
  echo "in use by clones: $(snapshots_in_use | paste -sd' ' -)"
  [ -n "$newest" ] || { echo "no base snapshot"; return; }
  rec=$(mstate manifest-get "$newest" 2>/dev/null || true)
  echo "newest: $newest ${rec:-(not in the manifest)}"
  omega=$(python3 -c 'import json,sys; print(json.loads(sys.argv[1] or "{}").get("omega_sha") or "")' "$rec")
  head=$(remote_head "$OMEGA_REPO" "$OMEGA_BRANCH")
  [ -n "$omega" ] && [ -n "$head" ] && { [ "$omega" = "$head" ] && echo "omega ${omega:0:12} = $OMEGA_BRANCH head" || echo "omega ${omega:0:12} BEHIND $OMEGA_BRANCH head ${head:0:12}"; }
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
