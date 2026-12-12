#!/usr/bin/env bash
# ZFS clones of the stopped Orbit fan-out base, one per workstream or proof.
#
# Orbit has no record of a clone; the Incus keys user.fanout-clone.* and this host's registry ($FANOUT_STATE/clones.json)
# are the only records.
#
# Commands:
#   create <name>     copy the newest base snapshot (container + inner volume) to <name>: its own address, ACL and inner
#                     volume, T3 and the GitHub token timer kept off, started, and "ready" once the inner Gateway is healthy.
#                     --ref <branch|sha> checks that out from origin instead of the base's main and installs its runtime.
#                     --replace destroys a clone of that name first and keeps its address.
#   refresh <name>    bring a running clone's /srv/workspace to origin/main (or --ref) and its runtime to HEAD, with the
#                     Gateway's agent on every inner node.
#   runtime <name>    build HEAD's runtime in the clone (not on Sabre) and switch the inner fleet to it, after new commits:
#                     the inner Gateway and NATS restart, and every inner node gets the new agent and restarts it.
#   reset <name>      restore the clone's inner guests to their base snapshots and start them (a clean inner fleet).
#   check <name>      shell, Rust toolchain, checkout at origin/main with its remote, nested Incus, egress (apt, GitHub) from
#                     the clone and from an inner guest, the inner Gateway's health and its GitHub API egress through the proxy.
#   destroy <name>    stop and delete a clone this script made, with its inner volume and ACL, and drop it from the registry.
#   list              the clones: registry and Incus state.
#   capacity          running bases and clones against this host's cap.
#
# A clone is not an Orbit Instance. Orbit does not know its address.

set -euo pipefail
PROG=$(basename "$0")
# shellcheck source=dev/fanout/fanout-common.sh
. "$(cd "$(dirname "$0")" && pwd)/fanout-common.sh"

SNAPSHOT="${FANOUT_CLONE_SNAPSHOT:-}"
# Orbit hands out the lowest free address from .2 upward, so clones take the highest free addresses from .253 downward and
# never go below this floor. .254 is Orbit's image build container; .199 and .198 are the bases.
MIN_HOST="${FANOUT_CLONE_MIN_HOST:-200}"
ADDRESS=""
START=1
REPLACE=0
REF=""

usage() {
  cat <<EOF
Usage:
  $PROG [options] create <name>
  $PROG [options] refresh <name>
  $PROG [options] runtime <name>
  $PROG [options] reset <name>
  $PROG [options] check <name>
  $PROG [options] destroy <name>
  $PROG [options] list
  $PROG [options] capacity

Options:
  --dry-run              print the changes, make none (reads still run)
  --base <container>     the base container (default $BASE)
  --snapshot <name>      create: the base snapshot to copy (default: the newest in $STATE/base.json)
  --address <ipv4>       create: the clone's address on $NETWORK (default: the highest free one, never below .$MIN_HOST)
  --ref <branch|sha>     create, refresh: check out this orbit branch (or full commit) from origin, then install its runtime
  --no-start             create: leave the clone stopped
  --replace              create: destroy the clone of that name first (only one this script made) and reuse its address
  -h, --help

Hosts: FANOUT_HOST=beast|shark|sabre (default: this host's name). Caps: Beast 6, Shark 4, Sabre 2 running bases and clones.
Sabre never builds: relay a runtime with orbit-host-copy.sh --runtime.
Reach a clone: incus exec --project $PROJECT <name> -- su - agent  (or fanout-x.sh <name> -- <command> from the Mac).
EOF
}

check_name() {
  local name=$1
  [[ "$name" =~ ^[a-z][a-z0-9-]{1,40}[a-z0-9]$ ]] || die "name '$name': lowercase letters, digits and dashes, 3-42 characters"
  [[ "$name" == instance-* ]] && die "name '$name': instance-* names belong to Orbit"
  [[ "$name" == mig-* ]] && die "name '$name': mig-* names belong to the migration tooling"
  [[ "$name" == "$BASE" ]] && die "name '$name' is the base"
  return 0
}
is_clone() { [ -n "$(inc config get "$1" "$TAG.base" 2>/dev/null)" ] || is_partial_clone "$1"; }
in_registry() { mstate registry-list 2>/dev/null | cut -f1 | grep -qx "$1"; }
# A create that failed after its copy leaves a container without the clone keys (creates before 2026-12-07 15:00 set them only
# after the copy). It is this script's when the registry names it, its inner-pool is inner-<name> and its eth0 holds the
# registry's address: the two devices this script's copy sets.
is_partial_clone() {
  local reg
  reg=$(mstate registry-list 2>/dev/null | awk -F'\t' -v n="$1" '$1 == n { print $2 }')
  [ -n "$reg" ] && [ "$(inc config device get "$1" inner-pool source 2>/dev/null)" = "inner-$1" ] \
    && [ "$(inc config device get "$1" eth0 ipv4.address 2>/dev/null)" = "$reg" ]
}
# Leftovers of a failed create of <name>: the registry names it, and each part that exists is marked as this clone's.
partial_create_leftovers() {
  local name=$1
  in_registry "$name" || return 1
  exists_container "$name" || exists_volume "inner-$name" || exists_acl "$name" || return 1
  if exists_container "$name"; then
    [ -z "$(inc config get "$name" "$TAG.base" 2>/dev/null)" ] && is_partial_clone "$name" || return 1
    [ "$(status_of "$name")" = STOPPED ] || return 1
  fi
  if exists_volume "inner-$name"; then [ "$(inc storage volume get "$POOL" "inner-$name" "$TAG" 2>/dev/null)" = "$name" ] || return 1; fi
  if exists_acl "$name"; then [ "$(incus network acl get "$name" "$TAG" 2>/dev/null)" = "$name" ] || return 1; fi
  return 0
}
# Unsets a key only when it is set (a host copy of the base does not carry user.fanout-base.source).
unset_if_set() { [ -z "$(inc config get "$1" "$2" 2>/dev/null)" ] || run inc config unset "$1" "$2"; }

# The addresses any NIC on the network holds, in every project, the dnsmasq reservations, and both registries.
used_addresses() {
  incus query "/1.0/instances?recursion=1&all-projects=true" | python3 -c '
import json, sys
net = sys.argv[1]
for inst in json.load(sys.stdin):
    for dev in inst.get("expanded_devices", {}).values():
        if dev.get("type") == "nic" and dev.get("network") == net and dev.get("ipv4.address"):
            print(dev["ipv4.address"])
' "$NETWORK"
  if [ -d "/var/lib/incus/networks/$NETWORK/dnsmasq.hosts" ]; then
    cat "/var/lib/incus/networks/$NETWORK/dnsmasq.hosts/"* 2>/dev/null | tr ',' '\n' | grep -E '^[0-9]+\.[0-9]+\.[0-9]+\.[0-9]+$' || true
  fi
  mstate registry-addresses 2>/dev/null || true
  [ -f "$MIG_STATE/clones.json" ] && python3 -c 'import json,sys; [print(r.get("address","")) for r in json.load(open(sys.argv[1])).get("clones",{}).values()]' "$MIG_STATE/clones.json" 2>/dev/null || true
  # Every family registry under $MIG_STATE (earlier fan-out families included) keeps its clone addresses reserved.
  for registry in "$MIG_STATE"/*/clones.json; do
    [ -f "$registry" ] && python3 -c 'import json,sys; [print(r.get("address","")) for r in json.load(open(sys.argv[1])).get("clones",{}).values()]' "$registry" 2>/dev/null || true
  done
}

pick_address() {
  local bridge prefix used host
  bridge=$(incus network get "$NETWORK" ipv4.address)
  [[ "$bridge" == */24 ]] || die "$NETWORK is $bridge; this script handles a /24 bridge only"
  prefix=${bridge%.*}
  used=$(used_addresses | sort -u)
  if [ -n "$ADDRESS" ]; then
    [[ "$ADDRESS" == "$prefix".* ]] || die "--address $ADDRESS is not on $NETWORK ($bridge)"
    host=${ADDRESS##*.}
    { [ "$host" -ge "$MIN_HOST" ] && [ "$host" -le 253 ]; } || die "--address $ADDRESS: use .$MIN_HOST-.253, Orbit hands out addresses from .2 up"
    if grep -qx "$ADDRESS" <<<"$used"; then
      { [ "$REPLACE" = 1 ] && [ "$DRY_RUN" = 1 ]; } || die "--address $ADDRESS is in use"
    fi
    echo "$ADDRESS"; return
  fi
  for ((host = 253; host >= MIN_HOST; host--)); do
    if ! grep -qx "$prefix.$host" <<<"$used"; then echo "$prefix.$host"; return; fi
  done
  die "no free address in $prefix.$MIN_HOST-$prefix.253"
}

# Under the host lock, through incus start.
clone_cap_or_refuse() {
  local count cap
  read -r count cap <<<"$(clone_usage | head -1)" || die "cannot read capacity on $FANOUT_HOST"
  if [ "$count" -ge "$cap" ]; then
    echo "$PROG: $FANOUT_HOST is at its cap: $count running bases and clones of $cap" >&2
    exit 12
  fi
  say "cap: $count running of $cap on $FANOUT_HOST"
}

guard_or_refuse() {
  [ "$DRY_RUN" = 1 ] || [ "${FANOUT_GUARD_SKIP:-0}" = 1 ] && return 0
  "$FANOUT_HERE/fanout-guard.sh" "$FANOUT_HOST" || { echo "$PROG: the host guard says pause; nothing new starts" >&2; exit 11; }
}

warn_behind() {
  local snap=$1 rec orbit head
  rec=$(mstate manifest-get "$snap" 2>/dev/null || true)
  orbit=$(python3 -c 'import json,sys; print(json.loads(sys.argv[1] or "{}").get("orbit_sha") or "")' "$rec")
  head=$(remote_head "$ORBIT_REPO" "$ORBIT_BRANCH")
  if [ -n "$orbit" ] && [ -n "$head" ] && [ "$orbit" != "$head" ]; then
    warn "base $snap is at ${orbit:0:12}, $ORBIT_BRANCH is at ${head:0:12}: refresh the clone ($PROG refresh <name>) or the base (orbit-base.sh refresh)"
  fi
  return 0
}

# A clone of a host-copied base keeps the base's hostname: the copied record has no Incus templates to rename it on first
# start. Set it to the clone's name (and the 127.0.1.1 line), when it differs.
clone_hostname() { # clone_hostname <name>
  local name=$1 now
  now=$(cx "$name" hostname)
  [ "$now" = "$name" ] && return 0
  # shellcheck disable=SC2016 # expanded in the clone
  cx "$name" sh -c 'echo "$1" > /etc/hostname; hostname "$1"; sed -i -E "s/(^127\.0\.1\.1[[:space:]].*)\b$2\b/\1$1/" /etc/hosts' set "$name" "$now"
  say "$name: hostname $name (was $now)"
}

cmd_create() {
  local name=$1 snap snap_json address volume acl dev t0=$SECONDS t old proxies
  check_name "$name"
  state_ready
  exists_container "$BASE" || die "no base container $BASE in project $PROJECT"
  if [ "$REPLACE" = 1 ]; then
    if exists_container "$name" || exists_volume "inner-$name" || exists_acl "$name"; then
      if exists_container "$name"; then
        is_clone "$name" || die "--replace: $name has no $TAG.base key: not a clone this script made"
        old=$(inc config get "$name" "$TAG.snapshot" 2>/dev/null || true)
        [ -n "$ADDRESS" ] || ADDRESS=$(inc config get "$name" "$TAG.address" 2>/dev/null || true)
      fi
      say "--replace: destroying $name${old:+ (from $old)} first${ADDRESS:+, keeping its address $ADDRESS}"
      cmd_destroy "$name"
    fi
  fi
  if [ "$REPLACE" = 0 ] && partial_create_leftovers "$name"; then
    say "$name: cleaning up the leftovers of a failed create (registry entry, and its container, inner volume or ACL)"
    cmd_destroy "$name"
  fi
  guard_or_refuse
  with_lock
  snap=${SNAPSHOT:-$(newest_snapshot)}
  [ -n "$snap" ] || die "$BASE has no base-* snapshot; run orbit-base.sh refresh (Beast) or orbit-host-copy.sh first"
  snap_json=$(incus query "/1.0/instances/$BASE/snapshots/$snap?project=$PROJECT" 2>/dev/null) || die "$BASE has no snapshot $snap"
  volume=$(python3 -c 'import json,sys; print(json.load(sys.stdin)["devices"].get("inner-pool",{}).get("source",""))' <<<"$snap_json")
  [ -n "$volume" ] || die "$BASE/$snap has no inner-pool device"
  inc storage volume snapshot show "$POOL" "$volume" "$snap" >/dev/null 2>&1 \
    || die "inner volume $volume has no snapshot $snap; orbit-base.sh takes both"
  acl=$(inc config device get "$BASE" eth0 security.acls)
  [[ "$acl" == *"$BASE"* ]] || die "$BASE eth0 has no ACL named $BASE ($acl)"
  if [ "$DRY_RUN" = 0 ]; then
    exists_container "$name" && die "container $name exists (create --replace $name recreates it)"
    exists_volume "inner-$name" && die "volume inner-$name exists"
    exists_acl "$name" && die "ACL $name exists"
  fi
  [ "$START" = 0 ] || clone_cap_or_refuse
  address=$(pick_address)
  say "base $BASE/$snap, inner volume $volume/$snap"
  say "clone $name: address $address, ACL ${acl/$BASE/$name}, inner volume inner-$name"

  run inc storage volume copy "$POOL/$volume/$snap" "$POOL/inner-$name" --target-project "$PROJECT"
  run inc storage volume set "$POOL" "inner-$name" "$TAG=$name"
  # The ACL: the base's own rules under the clone's name.
  run_in "$(incus query "/1.0/network-acls/$BASE" | python3 -c '
import json, sys
d = json.load(sys.stdin)
print(json.dumps({"description": "Orbit fan-out clone " + sys.argv[1] + " (copy of " + sys.argv[2] + ")",
                  "egress": d.get("egress") or [], "ingress": d.get("ingress") or [],
                  "config": {"user.fanout-clone": sys.argv[1]}}, indent=2))' "$name" "$BASE")" incus network acl create "$name"
  # The clone keys go on with the copy, so a create that fails later still leaves a container marked as this script's.
  run inc copy "$BASE/$snap" "$name" --target-project "$PROJECT" \
    -c "$TAG.base=$BASE" -c "$TAG.snapshot=$snap" -c "$TAG.address=$address" \
    --device "eth0,ipv4.address=$address" --device "inner-pool,source=inner-$name"
  [ "$DRY_RUN" = 1 ] || mstate registry-add "$name" "$address" "$BASE" "$snap" "$(now_utc)"
  run inc config device set "$name" eth0 security.acls="${acl/$BASE/$name}"
  proxies=$(python3 -c 'import json,sys; [print(k) for k,v in json.load(sys.stdin)["devices"].items() if v.get("type")=="proxy"]' <<<"$snap_json")
  for dev in $proxies; do run inc config device remove "$name" "$dev"; done
  unset_if_set "$name" user.fanout-base
  unset_if_set "$name" user.fanout-base.source
  run inc config set "$name" "$TAG.base=$BASE" "$TAG.snapshot=$snap" "$TAG.address=$address" boot.autostart=false
  run inc config set "$name" --property description="Orbit fan-out clone of $BASE/$snap"
  # The base carries the fence (marker and drop-ins); the marker gets the clone's name.
  push_fence "$name" "$FENCE_MARKER" "Orbit fan-out clone, not an Orbit Instance." "$BASE/$snap"

  if [ "$START" = 0 ]; then
    release_lock
    warn_behind "$snap"
    say "created $name, stopped (--no-start)"
    return
  fi
  t=$SECONDS
  guard_or_refuse
  run inc start "$name"
  release_lock
  [ "$DRY_RUN" = 1 ] && return 0
  wait_fleet "$name"
  local boot=$((SECONDS - t))
  clone_hostname "$name"
  inner_pool_base_ensure "$name"
  wait_fleet "$name"
  for dev in "${FENCE_UNITS[@]}"; do
    cx "$name" systemctl is-active --quiet "$dev" && die "$dev is active in $name"
  done
  if [ -n "$REF" ]; then
    sync_workspace "$name" "$REF"
    runtime_install "$name"
    wait_fleet "$name" 120
    gateway_ca_trust "$name"
    fleet_agents "$name"
    inner_retake_base "$name"
    inner_start "$name"
    wait_fleet "$name" 120
  else
    warn_behind "$snap"
  fi
  say "ready: $name at $address from $snap in $((SECONDS - t0))s (boot ${boot}s${REF:+; $REF ${WS_NEW:0:12}})"
  echo "ready $name $address $((SECONDS - t0))s"
  say "shell: ssh $(fanout_lan "$FANOUT_HOST") incus exec --project $PROJECT $name -- su - agent"
}

running_clone() {
  local name=$1
  check_name "$name"
  exists_container "$name" || die "no container $name"
  is_clone "$name" || die "$name has no $TAG.base key: not a clone this script made"
  [ "$(status_of "$name")" = RUNNING ] || die "$name is $(status_of "$name"); start it first (incus start --project $PROJECT $name)"
}

cmd_refresh() {
  local name=$1 t0=$SECONDS
  running_clone "$name"
  guard_or_refuse
  sync_workspace "$name" "${REF:-$ORBIT_BRANCH}"
  runtime_install "$name"
  wait_fleet "$name" 120
  gateway_ca_trust "$name"
  fleet_agents "$name"
  say "refreshed $name in $((SECONDS - t0))s: ${WS_NEW:0:12}, runtime $(runtime_id "$name")"
}

cmd_runtime() {
  local name=$1
  running_clone "$name"
  guard_or_refuse
  runtime_install "$name"
  wait_fleet "$name" 120
  gateway_ca_trust "$name"
  fleet_agents "$name"
}

cmd_reset() {
  local name=$1
  running_clone "$name"
  inner_reset "$name"
  wait_fleet "$name" 180
}

# The clone checks: shell, Rust toolchain, the checkout at origin/main with a working remote, nested Incus, egress through
# the host's proxy (apt and GitHub, from the clone and from an inner guest), and the inner Gateway's health and GitHub API
# egress through its configured proxy. Prints one line per check; exits 1 when any fails.
CHECK_SH='set -u; fail=0
ok() { printf "ok    %-14s %s\n" "$1" "$2"; }
bad() { printf "FAIL  %-14s %s\n" "$1" "$2"; fail=1; }
a() { runuser -u agent -- bash -lc "cd /srv/workspace && $1" 2>&1; }
o=$(a "id -un; hostname") && ok shell "$(echo $o | tr "\n" " ")" || bad shell "$o"
o=$(a "rustc --version && cargo --version") && ok rust "$(echo $o | tr "\n" " ")" || bad rust "$o"
head=$(a "git rev-parse HEAD") ; br=$(a "git rev-parse --abbrev-ref HEAD"); url=$(a "git remote get-url origin")
remote=$(a "git ls-remote origin refs/heads/main" | cut -f1)
if [ -n "$remote" ] && a "git fetch -q origin main" >/dev/null; then
  if [ "$br" = main ]; then
    if a "git merge-base --is-ancestor HEAD origin/main" >/dev/null; then
      behind=$(a "git rev-list --count HEAD..origin/main")
      ok checkout "$br ${head%"${head#????????????}"} on origin/main ($behind behind; refresh brings it to the head), remote $url reachable (main ${remote%"${remote#????????????}"})"
    else
      bad checkout "$br $head is not on origin/main $(a "git rev-parse origin/main"), remote $url: ${remote:-unreachable}"
    fi
  else
    ok checkout "$br ${head%"${head#????????????}"}, remote $url reachable (main ${remote%"${remote#????????????}"})"
  fi
else bad checkout "$br $head, remote $url: ${remote:-unreachable}"; fi
if o=$(incus launch images:alpine/3.22 fanout-nest-probe -s inner --no-profiles -q 2>&1) && incus exec fanout-nest-probe -- sh -c "id -u; touch /probe" >/dev/null 2>&1; then
  ok nested-incus "launched and ran alpine/3.22 on pool inner ($(incus version | tail -1 | tr -d " "))"
else bad nested-incus "$o"; fi
incus delete -f fanout-nest-probe >/dev/null 2>&1; incus image list -f csv -c f 2>/dev/null | xargs -r -n1 incus image delete >/dev/null 2>&1
aptq() { o=$(apt-get -q update 2>&1); n=$(printf "%s\n" "$o" | grep -cE "^(Hit|Get):"); if printf "%s\n" "$o" | grep -qE "^(Err:|W: Failed|E: )"; then echo "FAIL $(printf "%s\n" "$o" | grep -E "^(Err:|W: Failed|E: )" | head -2 | tr "\n" " ")"; return 1; fi; echo "$n sources reached"; }
o=$(aptq) && ok apt "clone: $o via $(sed -n "s/.*::http::Proxy \"\(.*\)\";/\1/p" /etc/apt/apt.conf.d/90orbit-egress)" || bad apt "clone: $o"
c=$(curl -sS -o /dev/null -m 20 -w "%{http_code}" https://github.com 2>&1) && ok github "clone: https://github.com $c via ${HTTPS_PROXY:-$(sed -n "s/.*Proxy \"\(.*\)\";/\1/p" /etc/apt/apt.conf.d/90orbit-egress | head -1)}" || bad github "clone: $c"
o=$(incus exec app-dev -- sh -c "o=\$(apt-get -q update 2>&1); if printf \"%s\" \"\$o\" | grep -qE \"^(Err:|W: Failed|E: )\"; then echo apt FAIL; exit 1; fi; echo apt \$(printf \"%s\n\" \"\$o\" | grep -cE \"^(Hit|Get):\") sources reached,; curl -sS -o /dev/null -m 20 -w \"github %{http_code} via \$HTTPS_PROXY\" -x \"\$HTTPS_PROXY\" https://github.com" </dev/null 2>&1) && ok inner-egress "app-dev: $(echo $o | tr "\n" " ")" || bad inner-egress "app-dev: $o"
exit $fail'
cmd_check() {
  local name=$1 rc=0
  running_clone "$name"
  say "checks in $name ($FANOUT_HOST)"
  cx "$name" bash -lc "$CHECK_SH" || rc=1
  if out=$(gateway_health "$name" 2>&1); then printf 'ok    %-14s %s\n' gateway "$out"; else printf 'FAIL  %-14s %s\n' gateway "$out"; rc=1; fi
  if out=$(gateway_github_check "$name" 2>&1); then printf 'ok    %-14s %s\n' gateway-github "$out"; else printf 'FAIL  %-14s %s\n' gateway-github "$out"; rc=1; fi
  fleet_check "$name" || rc=1
  printf '%-20s %s\n' "runtime" "$(runtime_id "$name") (build of $(runtime_commit "$name" | cut -c1-12))"
  return $rc
}

cmd_destroy() {
  local name=$1
  check_name "$name"
  if exists_container "$name"; then
    is_clone "$name" || die "$name has no $TAG.base key: not a clone this script made"
    [ "$(status_of "$name")" = FROZEN ] && run inc resume "$name"
    if [ "$(status_of "$name")" != STOPPED ]; then
      run inc stop "$name" --timeout 60 || run inc stop "$name" --force ||
        [ "$(status_of "$name")" = STOPPED ] || die "$name did not stop"
    fi
    run inc delete "$name"
  else
    say "no container $name"
  fi
  if exists_volume "inner-$name"; then
    [ "$(inc storage volume get "$POOL" "inner-$name" "$TAG")" = "$name" ] || die "volume inner-$name has no $TAG=$name"
    run inc storage volume delete "$POOL" "inner-$name"
  else
    say "no volume inner-$name"
  fi
  if exists_acl "$name"; then
    [ "$(incus network acl get "$name" "$TAG")" = "$name" ] || die "ACL $name has no $TAG=$name"
    run incus network acl delete "$name"
  else
    say "no ACL $name"
  fi
  if [ "$DRY_RUN" = 0 ] && [ -d "$STATE" ]; then
    mstate registry-remove "$name"
  fi
  say "destroyed $name"
}

cmd_list() {
  local registry
  registry=$(mstate registry-list 2>/dev/null || true)
  incus query "/1.0/instances?recursion=1&project=$PROJECT" | python3 -c '
import json, sys
reg = {}
for line in sys.argv[1].splitlines():
    name, address, base, created = (line.split("\t") + ["", "", "", ""])[:4]
    reg[name] = (address, base, created)
rows = {}
for i in json.load(sys.stdin):
    c = i["config"]
    if "user.fanout-clone.base" in c:
        rows[i["name"]] = (i["status"], c.get("user.fanout-clone.address", ""),
                           c["user.fanout-clone.base"] + "/" + c.get("user.fanout-clone.snapshot", ""),
                           reg.get(i["name"], ("", "", "(not in the registry)"))[2])
for name, (address, base, created) in reg.items():
    rows.setdefault(name, ("MISSING", address, base, created))
for name in sorted(rows):
    print("%-28s %-8s %-15s %-52s %s" % ((name,) + rows[name]))
if not rows: print("no clones")' "$registry"
}

ARGS=()
while [ $# -gt 0 ]; do
  case "$1" in
    --dry-run) DRY_RUN=1 ;;
    --base) BASE=$2; shift ;;
    --snapshot) SNAPSHOT=$2; shift ;;
    --address) ADDRESS=$2; shift ;;
    --ref) REF=$2; shift ;;
    --no-start) START=0 ;;
    --replace) REPLACE=1 ;;
    -h | --help) usage; exit 0 ;;
    -*) die "unknown option $1 (see --help)" ;;
    *) ARGS+=("$1") ;;
  esac
  shift
done
set -- "${ARGS[@]+"${ARGS[@]}"}"
command -v incus >/dev/null || die "incus not found (run it on the host: ssh <LAN address> ~/orbit-fanout/$PROG ...)"
command -v python3 >/dev/null || die "python3 not found"
[ "$DRY_RUN" = 1 ] && say "dry run: no changes"
if [ -n "$REF" ]; then
  [[ "$REF" =~ ^[0-9a-f]{7,39}$ ]] && die "--ref $REF: give the full 40-character commit, or a branch"
  [[ "$REF" =~ ^[A-Za-z0-9][A-Za-z0-9._/-]*$ ]] && [[ "$REF" != *..* ]] || die "--ref '$REF': not a branch name or a commit"
fi

case "${1:-}" in
  create) [ $# -eq 2 ] || die "usage: $PROG create <name>"; cmd_create "$2" ;;
  refresh) [ $# -eq 2 ] || die "usage: $PROG refresh <name>"; cmd_refresh "$2" ;;
  runtime) [ $# -eq 2 ] || die "usage: $PROG runtime <name>"; cmd_runtime "$2" ;;
  reset) [ $# -eq 2 ] || die "usage: $PROG reset <name>"; cmd_reset "$2" ;;
  check) [ $# -eq 2 ] || die "usage: $PROG check <name>"; cmd_check "$2" ;;
  destroy) [ $# -eq 2 ] || die "usage: $PROG destroy <name>"; cmd_destroy "$2" ;;
  list) cmd_list ;;
  capacity) clone_usage ;;
  *) usage; exit 1 ;;
esac
