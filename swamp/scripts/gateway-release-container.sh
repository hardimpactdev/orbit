#!/usr/bin/env bash
# orbit-gateway-recovery-protocol: 4
# Run one release phase on the Gateway Node. The Swamp run orders the phases.
set -euo pipefail
umask 077
action=$1 sha=$2 operation=$3
shift 3
[[ $sha =~ ^[a-f0-9]{40}$ && $operation =~ ^[1-9][0-9]*$ ]] || exit 64
id=${sha:0:12}
root=/home/orbit
mirror=$root/shared/orbit.git
home=$root/.orbit
inventory=$home/gateway-containers.json
upstream=/etc/caddy/orbit-gateway-upstream.caddy
prep=prepare-gateway
candidate=gateway-$id
project=orbit-releases
checkout=/home/orbit/orbit
app=$checkout/apps/gateway
runtime=/opt/orbit-runtime/current
engine=orbit-gateway-engine.service
rust_units=(orbit-gateway-rust.service orbit-gateway-rust-worker.service)
rust_service_account=orbit
if [[ -f /etc/orbit/gateway-rust-user ]]; then
  read -r rust_service_account </etc/orbit/gateway-rust-user
fi
# The scheduler: a timer that starts one schedule:run each minute, and that run (ADR 0269, part 3).
scheduler=(orbit-gateway-scheduler.timer orbit-gateway-scheduler.service)
claim=$checkout/swamp/ansible/files/gateway-web/orbit-gateway-scheduler-claim
incus_cli=(incus --force-local --project "$project")
fail() { echo "gateway.release_container_failed: $*" >&2; exit 1; }
src() { git -c safe.directory="$mirror" -C "$mirror" show "$sha:$1"; }
ctl() { python3 <(src swamp/scripts/release-container.py) "$@"; }
enter() { local machine=$1; shift; "${incus_cli[@]}" exec "$machine" --cwd /home/orbit -- "$@"; }
user() { local machine=$1; shift; enter "$machine" runuser -u orbit -- env HOME=/home/orbit "PATH=$runtime/bin:$runtime/php/8.5/bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin" ORBIT_GATEWAY_SSH_MUX=/run/orbit/ssh-mux ORBIT_GATEWAY_CONTAINER=1 "$@"; }
php() { local machine=$1; shift; user "$machine" "$runtime/php/8.5/bin/php" "$@"; }
artisan() { local machine=$1; shift; php "$machine" "$app/artisan" "$@"; }
field() { jq -er "$1" "$inventory"; }
retained() { [[ -f $inventory ]] && jq -e --arg sha "$sha" '.live == $sha' "$inventory" >/dev/null; }
rollback_target() { [[ -f $inventory ]] && jq -e --arg sha "$sha" '.old == $sha' "$inventory" >/dev/null; }
owned_sha() { "${incus_cli[@]}" config get "$1" user.orbit.release.commit; }
grants() {
  # The child interpreter expands this program.
  # shellcheck disable=SC2016
  php "$1" -r 'require $argv[1]."/vendor/autoload.php"; $grants = (new App\Infrastructure\GatewayReleases\SwampGrantRenderer)->render($argv[2]); echo $grants["grants/orbit-gateway.yaml"],"---\n",$grants["grants/orbit-serve.yaml"];' "$app" "$checkout/swamp"
}
cache_config() {
  local machine=$1 before after
  /usr/local/libexec/orbit-gateway-environment refresh
  before=$(user "$machine" sha256sum "$root/shared/gateway.env")
  user "$machine" env ORBIT_AGENT_DELIVERY="$checkout/apps/agent/delivery/manifest.json" "$runtime/php/8.5/bin/php" "$app/artisan" config:cache --no-interaction --quiet
  after=$(user "$machine" sha256sum "$root/shared/gateway.env")
  [[ $before == "$after" ]] || fail 'Gateway environment changed while caching'
  printf '%s\n' "$after"
}
release_runtime() (
  # Read every installer input from the same admitted commit, before the candidate has a checkout.
  local stage
  stage=$(mktemp -d /run/orbit-gateway-runtime.XXXXXXXX)
  trap 'rm -rf -- "$stage"' EXIT
  git -c safe.directory="$mirror" -C "$mirror" archive "$sha" -- \
    bin/gateway-container-prepare apps/gateway/resources/machine-software/core.yaml \
    swamp/ansible/{ansible.cfg,gateway-container-runtime.yml,transport-exit-codes.json,tasks/artifact-fetch.yml,library/orbit_artifact.py} \
    | tar -x -C "$stage"
  python3 "$stage/bin/gateway-container-prepare" --release-runtime
)
check_release() { src bin/gateway-release-check | bash -se -- "$@"; }
private_ready() { check_release "$sha" "$(ctl address gateway "$id")"; }
rust_release_policy() {
  # Positional parameters are expanded by the guest shell.
  # shellcheck disable=SC2016
  user "$1" sh -ec 'cd "$1"; exec "$2" "$3" check-release' rust-release "$app" "$runtime/php/8.5/bin/php" \
    "$checkout/swamp/ansible/files/gateway-web/orbit-gateway-rust-start.php"
}
start_rust() {
  local machine=$1 action=$2 policy
  policy=$(rust_release_policy "$machine") || fail 'Rust Gateway configuration check failed'
  case "$policy" in
    required) enter "$machine" systemctl "$action" "${rust_units[@]}" || fail 'enabled Rust Gateway failed readiness' ;;
    optional)
      if ! enter "$machine" systemctl "$action" "${rust_units[@]}"; then
        printf '%s\n' 'Gateway release continuing with PHP: optional Rust Gateway failed to start' >&2
      fi
      ;;
    *) fail 'invalid Rust Gateway readiness policy' ;;
  esac
}
verify_candidate() {
  local bind_changed=$1 desired cached fresh
  /usr/local/libexec/orbit-gateway-environment refresh
  desired=$(user "$candidate" sha256sum "$root/shared/gateway.env")
  cached=$(user "$candidate" cat "$root/.gateway-env-digest" 2>/dev/null || :)
  if [[ $desired != "$cached" || $bind_changed == true ]] || ! enter "$candidate" systemctl is-active --quiet orbit-gateway-web.service; then
    user "$candidate" rm -f -- "$root/.gateway-env-digest"
    fresh=$(set -e; cache_config "$candidate")
    start_rust "$candidate" restart
    enter "$candidate" systemctl restart orbit-gateway-web.service
    printf '%s\n' "$fresh" | user "$candidate" tee "$root/.gateway-env-digest" >/dev/null
  else
    start_rust "$candidate" start
  fi
  private_ready
  # The child interpreter expands this program.
  # shellcheck disable=SC2016
  php "$candidate" -r '
    require $argv[1]."/vendor/autoload.php"; $app=require $argv[1]."/bootstrap/app.php";
    $app->make(Illuminate\Contracts\Console\Kernel::class)->bootstrap();
    if (App\Infrastructure\Gateway\GatewayQueueRedis::configured()) {
        App\Infrastructure\Gateway\GatewayQueueRedis::configure();
        Illuminate\Support\Facades\Redis::connection("gateway")->ping();
    }' "$app"
}
host_ready() { src swamp/scripts/gateway-release-host-check.py | runuser -u caddy -- python3 - "$checkout" "$sha"; }

journal=/var/lib/orbit/gateway-release-switch
record_switch() {
  printf '%s\n' "$sha" > "$journal/candidate"
  printf '%s\n' "$operation" > "$journal/operation.next"
  # Persist the recovery data before making the operation visible to --recover.
  sync -f "$journal"
  mv -fT "$journal/operation.next" "$journal/operation"
  sync -f "$journal"
}
clear_switch() {
  rm -f -- "$journal/operation"
  sync -f "$journal"
}
# Inventory: live, the stopped rollback release (old), an earlier stopped release kept while live is unverified,
# and the releases that passed public verification. An inventory from before verification trusts what it holds.
# `engine: "container"` records that a verified handover moved the engine consumer into the live container. Until
# then the host owns it. Only a completed handover writes it, and every later inventory keeps it.
engine_moved=false
set_inventory() {
  local live=$1 old=${2:-} verified=${3-__keep__} earlier=${4:-} tmp retired=false
  if [[ -f $journal/host-retired ]] || { [[ -f $inventory ]] && jq -e '.host_retired == true' "$inventory" >/dev/null; }; then retired=true; fi
  if [[ $verified == __keep__ ]]; then verified=$(verified_list "$inventory"); fi
  if engine_in_container; then engine_moved=true; fi
  tmp=$(mktemp "$home/.gateway-containers.XXXXXXXX")
  jq -n --arg live "$live" --arg old "$old" --arg earlier "$earlier" --arg verified "$verified" --argjson retired "$retired" \
    --argjson moved "$engine_moved" '
    ($verified | split(" ") | map(select(. != ""))) as $known |
    {version:2,live:$live,old:(if $old == "" then null else $old end)} +
    (if $earlier == "" then {} else {earlier:$earlier} end) +
    {verified:([$live,$old,$earlier] | map(select(. != "" and ([.] | inside($known)))) | unique),host_retired:$retired} +
    (if $moved then {engine:"container"} else {} end)' > "$tmp"
  chown orbit:orbit "$tmp"
  chmod 0600 "$tmp"
  mv -fT "$tmp" "$inventory"
  sync -f "$home"
}
engine_in_container() { [[ -f $inventory ]] && jq -e '.engine == "container"' "$inventory" >/dev/null; }
verified_list() {
  [[ -f $1 ]] || return 0
  jq -r 'if has("verified") then .verified else [.live, .old] end | map(select(. != null)) | join(" ")' "$1"
}
is_verified() { [[ " $(verified_list "$2") " == *" $1 "* ]]; }
mark_verified() {
  [[ -f $inventory && ! -e $journal/operation ]] || return 0
  [[ $(field '.live') == "$1" ]] || return 0
  is_verified "$1" "$inventory" && return 0
  # A Gateway with the bus is verified only with its engine consumer running at this commit in live.
  engine_serves "gateway-${1:0:12}" "$1" || fail "the engine consumer does not run ${1:0:12} in live; it stays unverified"
  set_inventory "$1" "$(field '.old // ""')" "$(verified_list "$inventory") $1" "$(field '.earlier // ""')"
}
# A failed lookup stops the phase; callers assign the result before they test it.
record_of() {
  local listing
  listing=$("${incus_cli[@]}" list "$1" --format json) || fail "cannot read the container $1"
  jq -c --arg name "$1" 'map(select(.name==$name))|first // {}' <<< "$listing"
}
# A retained release is a stopped clone that cannot start with the Node.
parked() {
  jq -e --arg sha "$2" '.status == "Stopped" and (.config | .["user.orbit.release.target"]=="gateway" and
    .["user.orbit.release.role"]=="candidate" and .["user.orbit.release.commit"]==$sha and .["boot.autostart"]=="false")' \
    <<< "$1" >/dev/null
}
# The journaled previous live, or nothing when the host served before the switch.
former_sha() {
  [[ $(cat "$journal/machine") != host ]] || return 0
  jq -er '.live | select(test("^[0-9a-f]{40}$"))' "$journal/inventory"
}
discard_legacy() {
  local discarded=$1 live=$2 name stale
  [[ $discarded =~ ^[a-f0-9]{40}$ ]] && [[ $discarded != "$live" ]] && [[ $discarded != "$sha" ]] ||
    fail 'Gateway rollback is unavailable; deploy a corrective commit'
  name=gateway-${discarded:0:12}
  stale=$("${incus_cli[@]}" list "$name" --format json | jq -c --arg name "$name" 'map(select(.name==$name))|first // {}')
  if [[ $stale != '{}' ]]; then
    jq -e --arg sha "$discarded" '(.status == "Frozen" or .status == "Stopped") and (.config |
      .["user.orbit.release.target"]=="gateway" and .["user.orbit.release.role"]=="candidate" and
      .["user.orbit.release.commit"]==$sha and .["boot.autostart"]=="false")' <<< "$stale" >/dev/null ||
      fail 'legacy rollback is not safely parked'
    # Never delete a dataset another release still depends on; ctl promotes the dependents first.
    ctl remove gateway "${discarded:0:12}" --force >&2
  fi
  ctl forget gateway "${discarded:0:12}" >&2
}
# Drop a recorded parked release whose container is gone; refuse one that exists but is not parked.
present() {
  local name=gateway-${1:0:12} record
  record=$(record_of "$name")
  if [[ $record == '{}' ]]; then
    echo "gateway.release_container_missing: ${1:0:12} is gone; Orbit forgets it" >&2
    ctl forget gateway "${1:0:12}" >&2
    return 1
  fi
  parked "$record" "$1" || [[ $2 == rollback && $1 == "$sha" ]] ||
    fail "the retained Gateway release ${1:0:12} is running; finish its rollback or release it first"
}
park_rollback() {
  local started record live
  started=$(cut -d' ' -f2 "$journal/rollback")
  [[ $started =~ ^[a-f0-9]{40}$ ]] || fail 'invalid rollback intent'
  record=$(record_of "gateway-${started:0:12}")
  live=$(jq -r '.live' "$inventory")
  if [[ $record != '{}' ]] && [[ $live != "$started" ]]; then
    echo "gateway.release_rollback_parked: ${started:0:12} started without a switch; it is stopped again" >&2
    ctl retire gateway "${started:0:12}" "$operation" >&2
  fi
}
# The only step that clears a recovery marker (rollback intent or prep owed): a successful Incus lookup must show old
# and any started rollback target that does not serve stopped or absent, and preparation seed-ready from live.
confirm_settled() {
  local listing live each started=''
  listing=$("${incus_cli[@]}" list --format json) || fail 'cannot read the Gateway containers'
  live=$(field '.live')
  if [[ -f $journal/rollback ]]; then started=$(cut -d' ' -f2 "$journal/rollback"); fi
  for each in "$(field '.old // ""')" "$started"; do
    [[ -n $each ]] && [[ $each != "$live" ]] || continue
    jq -e --arg name "gateway-${each:0:12}" 'all(.[]; .name != $name or .status == "Stopped")' <<< "$listing" >/dev/null ||
      fail "gateway-${each:0:12} is not stopped yet"
  done
  jq -e --arg sha "$live" 'any(.[]; .name == "prepare-gateway" and .status == "Stopped" and
    .config["user.orbit.release.seeded-from"] == $sha and .config["user.orbit.release.seed-ready"] == "true")' <<< "$listing" >/dev/null ||
    fail 'preparation is not rebuilt from the serving release yet'
  rm -f -- "$journal/rollback" "$journal/prep-owed"
  sync -f "$journal"
}
# Finish what recovery markers record: park a rollback target that started without a switch, delete the earlier
# release once live verifies, rebuild preparation, then confirm.
settle_all() {
  if [[ -f $journal/rollback ]]; then park_rollback; fi
  gateway_slot rollback
  if [[ -f $journal/prep-owed || -n $(field '.earlier // ""') ]]; then settle_slot "$(field '.live')"; fi
  confirm_settled
}
# Count every Gateway container. At most three exist at any moment: preparation or its promoted candidate,
# live and the stopped old.
three_containers() {
  local records
  records=$("${incus_cli[@]}" list --format json)
  jq -e --arg allowed "$*" '
    [.[] | select(.name=="prepare-gateway" or (.name | test("^gateway-[a-f0-9]{12}$")) or .config["user.orbit.release.target"]=="gateway")] as $owned |
    ($owned|length) <= 3 and ([$owned[].name] - ($allowed | split(" "))) == []' <<< "$records" >/dev/null
}
gateway_slot() {
  local live='' old='' earlier='' changed=false legacy corrective
  [[ ! -e $journal/operation ]] || fail 'finish the interrupted Gateway handover first'
  # A forward release first finishes what recovery markers record: an interrupted rollback, an owed preparation.
  # When only preparation is owed, nothing stopped is left to free and live never verified (a first engine takeover whose
  # public check failed), a corrective build proceeds: it seeds preparation from live itself and verifies nothing.
  corrective=false
  if [[ ! -f $journal/rollback ]] && [[ -f $journal/prep-owed ]] && [[ -f $inventory ]]; then
    if [[ -z $(field '.old // ""') ]] && [[ -z $(field '.earlier // ""') ]] && ! is_verified "$(field '.live')" "$inventory"; then corrective=true; fi
  fi
  if [[ ${1:-} != rollback ]] && [[ $corrective == false ]] && [[ -f $journal/rollback || -f $journal/prep-owed ]]; then settle_all; fi
  if [[ -f $inventory ]]; then
    live=$(field '.live | select(test("^[0-9a-f]{40}$"))')
    old=$(field '.old // ""')
    if [[ -f $journal/pending-prune ]]; then
      legacy=$(cat "$journal/pending-prune")
      if [[ $legacy != "$old" ]]; then discard_legacy "$legacy" "$live"; fi
      rm -- "$journal/pending-prune"
      sync -f "$journal"
    fi
    # Protocol 1 kept a frozen release that cannot serve a rollback of this protocol.
    if [[ -n $old && $(field '.version') == 1 ]]; then
      discard_legacy "$old" "$live"
      old=''
      changed=true
    fi
    earlier=$(field '.earlier // ""')
    if [[ -n $old ]]; then
      [[ $old =~ ^[a-f0-9]{40}$ ]] && [[ $old != "$live" ]] || fail 'invalid Gateway rollback release'
      present "$old" "${1:-}" || { old=''; changed=true; }
    fi
    if [[ -n $earlier ]]; then present "$earlier" '' || { earlier=''; changed=true; }; fi
    if [[ $changed == true ]]; then set_inventory "$live" "$old" __keep__ "$earlier"; fi
    # A forward build needs the preparation slot that an unverified live's earlier release holds.
    if [[ ${1:-} != rollback && -n $earlier ]]; then settle_all; earlier=''; fi
  fi
  three_containers prepare-gateway "gateway-${live:0:12}" "${old:+gateway-${old:0:12}}" "${earlier:+gateway-${earlier:0:12}}" "$candidate" ||
    fail 'another Gateway clone occupies a slot; finish its operation or release its unused clone'
}
# Once live has passed a durable public check: delete the earlier release it kept and rebuild preparation.
settle_slot() {
  local live=$1 earlier record
  printf '%s %s\n' "$operation" "$live" > "$journal/prep-owed"
  sync -f "$journal"
  check_release "$live" >&2 || fail 'the serving Gateway release has not passed its public check; roll back to old or deploy a fix once it does'
  mark_verified "$live"
  earlier=$(field '.earlier // ""')
  record='{}'
  if [[ -n $earlier ]]; then record=$(record_of "gateway-${earlier:0:12}"); fi
  if [[ $record != '{}' ]]; then
    parked "$record" "$earlier" || fail "stopped release ${earlier:0:12} is not parked"
    ctl remove gateway "${earlier:0:12}" >&2
  fi
  if [[ -n $earlier ]]; then ctl forget gateway "${earlier:0:12}" >&2; fi
  set_inventory "$live" "$(field '.old // ""')"
  ctl seed gateway "${live:0:12}" "$operation" >&2
}
set_upstream() {
  local addr=$1 tmp
  tmp=$(mktemp /etc/caddy/.orbit-gateway-upstream.XXXXXXXX)
  printf 'vars gateway_release_upstream %s:8080\n' "$addr" > "$tmp"
  chmod 0644 "$tmp"
  mv -fT "$tmp" "$upstream"
}
run_on() {
  local target=$1; shift
  if [[ $target == host ]]; then "$@"; else enter "$target" "$@"; fi
}
remember_background() {
  local machine=$1
  # Save only units that were running. A running unit that runs the Gateway's schedule:work is a release from before the
  # scheduler timer: it stops, and the timer, which every switch adds, takes its place.
  # The child interpreter expands this program.
  # shellcheck disable=SC2016
  run_on "$machine" bash -euc '
    for unit in orbit-agent-view.service orbit-runtime-hibernator.timer orbit-gateway-engine.service orbit-gateway-scheduler.timer; do
      if systemctl is-active --quiet "$unit"; then echo "$unit"; fi
    done' </dev/null
  schedule_work_units "$machine" active
}
unit_wanted() {
  local definition=/var/lib/orbit/gateway-processes/$1.json
  [[ ! -f $definition ]] || jq -e '.removed != true and .desired == "running"' "$definition" >/dev/null
}
active_horizons() {
  run_on "$1" systemctl list-units --state=active,activating,deactivating --type=service --plain --no-legend \
    'orbit-process-*-horizon.service' orbit-gateway-horizon.service | awk '{print $1}'
}
drain_active_horizons() {
  local machine=$1 unit units pid failed=0
  local pids=()
  units=$(active_horizons "$machine") || return 1
  while IFS= read -r unit; do
    [[ -n $unit ]] || continue
    # Stop all old consumers promptly; one long job must not leave another worker claiming jobs.
    run_on "$machine" /bin/sh "$checkout/swamp/scripts/gateway-release-drain.sh" "$unit" </dev/null &
    pids+=("$!")
  done <<< "$units"
  for pid in "${pids[@]}"; do wait "$pid" || failed=1; done
  [[ $failed == 0 && -z $(active_horizons "$machine") ]] || fail 'previous Gateway still has active Horizon consumers'
}
drain_http() {
  local prev=$1
  # Older releases can have a finite service stop timeout. Do not force a request to end.
  enter "$prev" install -d /run/systemd/system/orbit-gateway-web.service.d
  printf '[Service]\nKillMode=mixed\nSendSIGKILL=no\nTimeoutStopSec=infinity\n' |
    enter "$prev" tee /run/systemd/system/orbit-gateway-web.service.d/drain.conf >/dev/null
  enter "$prev" systemctl daemon-reload
  enter "$prev" systemctl stop orbit-gateway-web.service
  [[ $(enter "$prev" systemctl show -p ActiveState --value orbit-gateway-web.service) == inactive ]] || fail 'former Gateway HTTP still draining'
}
wanted_horizons() {
  local admitted=$1 observed=${2:-/dev/null}
  if [[ $# == 1 && -f $journal/horizons && -f $journal/candidate && $(cat "$journal/candidate") == "$sha" ]]; then
    observed=$journal/horizons
  fi
  src swamp/scripts/gateway-release-horizons.py | python3 - "$admitted" "$observed"
}
start_horizons() {
  local machine=$1 selected=$2 unit selected_units group
  selected_units=$(wanted_horizons "$selected" "${@:3}") || return 1
  while IFS= read -r unit; do
    [[ -n $unit ]] || continue
    unit_wanted "$unit" || continue
    if [[ $unit == orbit-gateway-horizon.service ]] && [[ $machine != host ]]; then
      # Laravel resolves the authoritative Gateway queue in this release.
      # shellcheck disable=SC2016
      configured=$(php "$machine" -r 'require $argv[1]."/vendor/autoload.php"; $app=require $argv[1]."/bootstrap/app.php"; $app->make(Illuminate\Contracts\Console\Kernel::class)->bootstrap(); echo App\Infrastructure\Gateway\GatewayQueueRedis::configured() ? "yes" : "no";' "$app") || return 1
      if [[ $configured != yes ]]; then
        if grep -qxF "$unit" "$journal/horizons"; then
          fail 'the former fallback Horizon was active but the selected Gateway queue is not configured'
        fi
        continue
      fi
    fi
    run_on "$machine" systemctl enable --now -- "$unit" </dev/null >&2 || return 1
    run_on "$machine" systemctl is-active --quiet -- "$unit" </dev/null || return 1
    group=$(run_on "$machine" systemctl show --property=ControlGroup --value -- "$unit") || return 1
    php "$machine" "$checkout/bin/gateway-horizon-ready" "$app" "$group" || return 1
  done <<< "$selected_units"
}
# Whether a unit runs schedule:work, by what it executes: the former owner's units recorded at the switch, or a unit of
# this machine whose command runs it. Such a unit only stops: the scheduler timer runs in its place. A failed query stops the phase.
runs_schedule_work() {
  local machine=$1 unit=$2 command
  if grep -qxF -- "$unit" "$journal/schedule-work-owner" 2>/dev/null; then return 0; fi
  command=$(run_on "$machine" systemctl show -p ExecStart --value -- "$unit" </dev/null) || fail "cannot read $unit on $machine"
  [[ $command == *schedule:work* ]]
}
start_background() {
  local machine=$1 unit
  while IFS= read -r unit; do
    [[ -n $unit ]] || continue
    if runs_schedule_work "$machine" "$unit"; then continue; fi
    unit_wanted "$unit" || continue
    # The former engine stops with the other units; only a configured bus, recorded at the switch, starts one here.
    if [[ $unit == "$engine" ]] && [[ ! -f $journal/engine ]]; then continue; fi
    run_on "$machine" systemctl enable --now "$unit" </dev/null >&2 || return 1
    run_on "$machine" systemctl is-active --quiet "$unit" </dev/null || return 1
  done < "${2:-$journal/background}"
}
# The exclusive background units (agent view, hibernator, scheduler, engine) run only in live. Each stops confirmed:
# a successful query must show it inactive and not enabled, so it cannot start again with its container. A unit whose
# file is gone cannot start again, but its process may still run: it stops too. A failed query stops the phase.
stop_background() {
  local machine=$1 unit state stop
  while IFS= read -r unit; do
    [[ -n $unit ]] || continue
    state=$(run_on "$machine" systemctl show -p LoadState -p ActiveState -p UnitFileState -- "$unit" </dev/null) ||
      fail "cannot read $unit on $machine; it may still run"
    stop=present
    case $state in *LoadState=not-found*) stop=gone ;; esac
    case $state in *LoadState=not-found*ActiveState=inactive*|*LoadState=not-found*ActiveState=failed*) continue ;; esac
    if [[ $stop == gone ]]; then
      run_on "$machine" systemctl stop -- "$unit" </dev/null >&2 || fail "cannot stop $unit on $machine"
    else
      run_on "$machine" systemctl disable --now -- "$unit" </dev/null >&2 || fail "cannot stop and disable $unit on $machine"
    fi
    state=$(run_on "$machine" systemctl show -p ActiveState -p UnitFileState -- "$unit" </dev/null) ||
      fail "cannot confirm that $unit stopped on $machine"
    case $state in *UnitFileState=enabled*) fail "$unit on $machine is still enabled" ;; esac
    case $state in *ActiveState=inactive*|*ActiveState=failed*) ;; *) fail "$unit on $machine is still running" ;; esac
  done < "${2:-$journal/background}"
  if grep -qxF "${scheduler[0]}" "${2:-$journal/background}"; then stop_scheduler_run "$machine"; fi
}
# Once the timer stopped, no tick starts a run. A run that is still going ends with its minute: wait for its process,
# bounded, then stop it. Confirmed inactive like the other units; the run unit has no install section, so it is never enabled.
stop_scheduler_run() {
  local machine=$1 run=${scheduler[1]} state pid
  pid=$(run_on "$machine" systemctl show -p MainPID --value -- "$run" </dev/null) || fail "cannot read $run on $machine; it may still run"
  if [[ $pid =~ ^[1-9][0-9]*$ ]]; then
    run_on "$machine" timeout 75 tail --pid="$pid" -f /dev/null </dev/null || :
  fi
  state=$(run_on "$machine" systemctl show -p ActiveState --value -- "$run" </dev/null) ||
    fail "cannot read $run on $machine; it may still run"
  case $state in inactive|failed) return 0 ;; esac
  run_on "$machine" systemctl stop -- "$run" </dev/null >&2 || fail "cannot stop $run on $machine"
  state=$(run_on "$machine" systemctl show -p ActiveState --value -- "$run" </dev/null) ||
    fail "cannot confirm that $run stopped on $machine"
  case $state in inactive|failed) ;; *) fail "$run on $machine is still running" ;; esac
}
# The former scheduler stops by what runs, not by unit names: every service that executes schedule:work, whatever its
# PHP, flags, path or working directory, is disabled and stopped, confirmed, and no schedule:work process may remain.
# A release from before the timer runs one; a later one has none. A failed query stops the phase.
# A release container runs only the Gateway. On the host, only what runs the Gateway's own artisan counts, whatever its
# user: an absolute path to this checkout's artisan, or a relative artisan from its directory. Other applications'
# schedulers there are never touched.
gateway_artisan() { if [[ $1 == host ]]; then printf '%s\n%s\n' "$app" "$(readlink -m -- "$app")"; else printf '\n\n'; fi; }
# The units that run the Gateway's schedule:work: all of them, or only the running ones. A failed query fails.
schedule_work_units() {
  local machine=$1 mode=${2:-all} dirs
  dirs=$(gateway_artisan "$machine")
  # The child interpreter expands this program.
  # shellcheck disable=SC2016
  run_on "$machine" bash -euo pipefail -c '
    { if [ "$1" = active ]; then systemctl list-units --state=active --type=service --plain --no-legend
      else systemctl list-unit-files --type=service --plain --no-legend; systemctl list-units --all --type=service --plain --no-legend; fi; } |
      awk "\$1 !~ /@\\.service$/ {print \$1}" | sort -u | while IFS= read -r unit; do
        command=$(systemctl show -p ExecStart --value -- "$unit")
        case $command in *schedule:work*) ;; *) continue ;; esac
        if [ -n "$2" ]; then
          dir=$(readlink -m -- "$(systemctl show -p WorkingDirectory --value -- "$unit")")
          case $command in
            *"$2/artisan"* | *"$3/artisan"*) ;;
            *" artisan "* | *" ./artisan "*) [ "$dir" = "$3" ] || continue ;;
            *) continue ;;
          esac
        fi
        echo "$unit"
      done' schedule-work "$mode" "$(sed -n 1p <<< "$dirs")" "$(sed -n 2p <<< "$dirs")" </dev/null
}
stop_schedule_work() {
  local machine=$1 units dirs left
  units=$(schedule_work_units "$machine") || fail "cannot list the units on $machine; schedule:work may still run"
  printf '%s\n' "$units" > "$journal/schedule-work"
  stop_background "$machine" "$journal/schedule-work"
  dirs=$(gateway_artisan "$machine")
  # The processes of the Gateway's schedule:work, by command line and working directory. pgrep finds none: exit 1.
  # The child interpreter expands this program.
  # shellcheck disable=SC2016
  left=$(run_on "$machine" bash -euo pipefail -c '
    rc=0
    found=$(pgrep -a -f -- "(^|[/ ])artisan( [^ ]+)* sched""ule:work( |\$)") || rc=$?
    [ "$rc" -le 1 ] || exit 2
    printf "%s\n" "$found" | while read -r pid command; do
      [ -n "$pid" ] || continue
      if [ -n "$1" ]; then
        cwd=$(readlink -m -- "/proc/$pid/cwd")
        case $command in
          *"$1/artisan"* | *"$2/artisan"*) ;;
          *" artisan "* | *" ./artisan "*) [ "$cwd" = "$2" ] || continue ;;
          *) continue ;;
        esac
      fi
      echo "$pid"
    done' processes "$(sed -n 1p <<< "$dirs")" "$(sed -n 2p <<< "$dirs")" </dev/null) ||
    fail "cannot read the processes on $machine; schedule:work may still run"
  [[ -z $left ]] || fail "a schedule:work process still runs on $machine"
}
# The Gateway's configured machine bus decides whether it runs an engine consumer at all (ADR 0271): yes or no.
bus_state() {
  local answer
  # The child interpreter expands this program.
  # shellcheck disable=SC2016
  answer=$(php "$1" -r 'require $argv[1]."/vendor/autoload.php"; $app=require $argv[1]."/bootstrap/app.php"; $app->make(Illuminate\Contracts\Console\Kernel::class)->bootstrap(); echo App\Infrastructure\Engine\GatewayBus::enabled() ? "yes" : "no";' "$app" </dev/null) || return 1
  case $answer in yes|no) ;; *) return 1 ;; esac
  printf '%s\n' "$answer"
}
# The engine consumer serves a release when it runs in that release's container, unrestarted, from a checkout whose
# REVISION is the release's commit; read-only. A Gateway without the bus needs none. A notify unit's start already waited
# for the consumer's ready notice, sent once its subscriptions were confirmed.
engine_serves() {
  local machine=$1 revision=$2 bus=${3:-} answer
  # A switch that recorded an engine owner passes yes: the engine is required, and no further query can waive it.
  if [[ -z $bus ]]; then bus=$(bus_state "$machine") || return 1; fi
  if [[ $bus != yes ]]; then return 0; fi
  # The child shell expands this program.
  # shellcheck disable=SC2016
  answer=$(enter "$machine" /bin/sh -ec '
    pid=$(systemctl show -p MainPID --value "$1")
    test "$pid" -gt 0
    test "$(systemctl show -p NRestarts --value "$1")" = 0
    revision=$(cat "/proc/$pid/cwd/../../REVISION")
    test "$(systemctl show -p MainPID --value "$1")" = "$pid"
    systemctl is-active --quiet "$1"
    echo "$revision"' engine "$engine" </dev/null) || return 1
  [[ $answer == "$revision" ]]
}
# A candidate consumer that is not ready stops again, confirmed, and the previous owner consumes again; the release
# fails with its handover open, so nothing verifies until --recover completes it.
hand_back_engine() {
  local owner back
  owner=$(cat "$journal/engine")
  rm -f -- "$journal/quiet"
  sync -f "$journal"
  printf '%s\n' "$engine" > "$journal/engine-unit"
  stop_background "$candidate" "$journal/engine-unit"
  back=false
  if [[ $owner == host ]] || [[ $running == true ]]; then
    if run_on "$owner" systemctl enable --now -- "$engine" </dev/null >&2; then
      if run_on "$owner" systemctl is-active --quiet -- "$engine" </dev/null; then back=true; fi
    fi
  fi
  if [[ $back == true ]]; then
    fail "the engine consumer did not start at $sha in $candidate; $owner consumes again. The open handover refuses builds and rollbacks: fix the cause and run --recover"
  fi
  fail "the engine consumer did not start at $sha in $candidate and $owner cannot consume again: no consumer runs. Fix the cause and run --recover"
}
# A candidate whose scheduler timer does not start stops it again, confirmed, and the former live schedules again with
# the units it ran, so the Gateway never stays without a scheduler; the release fails with its handover open, as for the
# engine, and --recover hands the scheduler over once the cause is fixed.
hand_back_scheduler() {
  local unit back=false
  printf '%s\n' "${scheduler[0]}" > "$journal/scheduler-unit"
  stop_background "$candidate" "$journal/scheduler-unit"
  # Only a running former live container is an owner; the host's scheduler units are gone once a release moved it.
  if [[ $prev != host ]] && [[ $running == true ]]; then
    while IFS= read -r unit; do
      [[ $unit == "${scheduler[0]}" ]] || grep -qxF -- "$unit" "$journal/schedule-work-owner" 2>/dev/null || continue
      run_on "$prev" systemctl cat -- "$unit" </dev/null >/dev/null 2>&1 || continue
      if run_on "$prev" systemctl enable --now -- "$unit" </dev/null >&2 &&
          run_on "$prev" systemctl is-active --quiet -- "$unit" </dev/null; then back=true; fi
    done < "$journal/background"
  fi
  if [[ $back == true ]]; then
    fail "the scheduler did not start in $candidate; $prev schedules again. The open handover refuses builds and rollbacks: fix the cause and run --recover"
  fi
  fail "the scheduler did not start in $candidate and $prev cannot schedule again: no scheduler runs. Fix the cause and run --recover"
}
# The handover marker sits in the state directory that every release container mounts. It names this operation and
# candidate from before the candidate fences until the inventory names the candidate as live. While it exists the
# outgoing release's scheduled fence repair skips, also after a crash between routing and the inventory write.
handover=$home/gateway-handover
routed=false
handover_abandoned() { if [[ $routed != true ]]; then rm -f -- "$handover"; sync -f "$home"; fi; }
fence_admissions() {
  # A marker present on entry may belong to a switch that already routed traffic; only publish_forward, after the
  # inventory write, removes it. This invocation removes only a marker it created, before its first routing attempt.
  if [[ ! -e $handover ]]; then
    printf '%s %s\n' "$operation" "$sha" > "$handover.next"
    chown orbit:orbit "$handover.next"
    mv -fT "$handover.next" "$handover"
    sync -f "$home"
    # A switch that fails before routing leaves the outgoing release live and removes the marker.
    trap handover_abandoned EXIT
  fi
  artisan "$candidate" operations:check-cleanup --fence-only --json >&2
}
publish_forward() {
  local addr earlier
  [[ $(cat "$journal/candidate") == "$sha" && $(cat "$journal/operation") == "$operation" ]] || fail 'handover identity changed'
  # This marker is durable before either Caddy input changes. A crash or uncertain reload
  # can only republish this same candidate; an earlier backend can never be selected again.
  [[ $(owned_sha "$candidate") == "$sha" &&
    $("${incus_cli[@]}" config get "$candidate" user.orbit.release.operation) == "$operation" ]] || fail 'candidate identity changed'
  "${incus_cli[@]}" config set "$candidate" boot.autostart=true
  addr=$(ctl address gateway "$id")
  routed=true
  set_upstream "$addr"
  sync -f /etc/caddy
  /usr/local/libexec/orbit-gateway-site container >&2
  # Retire decides which stopped release stays. Until then the inventory keeps the earlier one.
  earlier=$(jq -r '.old // ""' "$journal/inventory" 2>/dev/null || :)
  if [[ $earlier == "$sha" ]]; then earlier=$(former_sha); fi
  set_inventory "$sha" "$earlier" "$(verified_list "$journal/inventory")" \
    "$(jq -r --arg sha "$sha" '.earlier // "" | select(. != $sha)' "$journal/inventory" 2>/dev/null || :)"
  # The inventory durably names the candidate as live: the handover is published.
  rm -f -- "$handover"
  sync -f "$home"
  # The release now serving rewrites the Operation-version fence from its own policy at once. A draining outgoing
  # worker may have changed it since this release fenced. The scheduler's inline repair is the fallback.
  artisan "$candidate" operations:repair-fence --release-lock-held >&2 ||
    echo 'gateway.release_fence_repair_deferred: the scheduler repairs the Operation-version fence' >&2
}
waits=/var/lib/orbit/release-response-wait
# The former live's web server stopped, but its kernel can still hold response bytes for slow clients, and a
# container stop drops them. The workflow's bounded Ansible wait writes "<operation> drained|timeout" here. Without
# it (console rollback, --recover), each retry probes once, and the bound counts from the first probe.
response_gate() {
  local machine=$1 record=$waits/$1 probe queued first='' listing words gone=false
  words=''
  if [[ -f $record ]]; then words=$(cat "$record"); fi
  if [[ $words =~ ^$operation\ (drained|timeout)$ ]]; then return 0; fi
  # The start is saved before any Incus call, so a hung or failing lookup still counts against one deadline.
  install -d -m 0700 "$waits"
  if [[ $words =~ ^$operation\ waiting\ ([0-9]+)$ ]]; then first=${BASH_REMATCH[1]}; else
    first=$(date +%s)
    printf '%s waiting %s\n' "$operation" "$first" > "$record"
  fi
  # Every connected or closing socket counts; a closed server leaves FIN-WAIT and LAST-ACK sockets with bytes.
  # Only a probe that ran, or a lookup that succeeded and shows the container stopped or absent, counts as drained.
  if probe=$(timeout 15 "${incus_cli[@]}" exec "$machine" --cwd /home/orbit -- ss -tanH '( sport = :8080 )' </dev/null); then
    queued=$(awk '$1 != "LISTEN" && $1 != "TIME-WAIT" && $3 > 0 {n++} END {print n+0}' <<< "$probe")
    if [[ $queued == 0 ]]; then printf '%s drained\n' "$operation" > "$record"; return 0; fi
  elif listing=$(timeout 15 "${incus_cli[@]}" list "$machine" --format json); then
    gone=$(jq -r --arg name "$machine" 'all(.[]; .name != $name or .status == "Stopped")' <<< "$listing")
    if [[ $gone == true ]]; then printf '%s drained\n' "$operation" > "$record"; return 0; fi
  fi
  if (( $(date +%s) - first >= ${GATEWAY_REQUEST_TIMEOUT:-600} )); then
    echo "gateway.release_response_wait_timeout: $machine still had queued response bytes; it stops now" >&2
    printf '%s timeout\n' "$operation" > "$record"
    return 0
  fi
  fail "$machine still has queued response bytes; retry the phase to keep waiting"
}

# After the switch, one ordered list of steps. Each step checks state and then acts or skips, so the forward
# release, a native or console rollback and --recover all replay it the same way:
#   1. Horizon on the new live          5. response gate (bounded, durable)
#   2. public check, recorded           6. stop the former live with boot.autostart=false
#   3. scheduler and background move    7. old = the most recent verified former live; delete the rest
#   4. drain HTTP and Horizon (quiesce) 8. rebuild preparation from the new live
finish_forward() {
  local mode=${1:-retire} prev previous_sha='' exists='{}' unit service_failed=false running=false http_pid drain_failed=0 enabled
  local verified=false known current each old='' kept='' journal_old='' journal_earlier='' record takeover unquiet
  local -a parked_releases=()
  [[ $(field '.live') == "$sha" ]] || fail 'candidate no longer serves'
  if [[ ! -f $journal/operation ]]; then return; fi
  [[ $(cat "$journal/operation") == "$operation" && $(cat "$journal/candidate") == "$sha" ]] || fail 'handover identity changed'
  start_horizons "$candidate" "$(cat "$journal/horizon")"
  if check_release "$sha" >&2; then verified=true; fi
  known=$(verified_list "$journal/inventory")
  current=$(verified_list "$inventory")
  known="$known $current"
  prev=$(cat "$journal/machine")
  if [[ $prev != host ]]; then
    previous_sha=$(former_sha)
    [[ $prev == "gateway-${previous_sha:0:12}" ]] && [[ $previous_sha != "$sha" ]] || fail 'previous Gateway identity changed'
    exists=$(record_of "$prev")
    # A retry after the former live was deleted still forgets its power records.
    if [[ $exists == '{}' ]]; then ctl forget gateway "${previous_sha:0:12}" >&2; fi
    if [[ $exists != '{}' ]]; then
      jq -e --arg sha "$previous_sha" '.config | .["user.orbit.release.role"]=="candidate" and
        .["user.orbit.release.target"]=="gateway" and .["user.orbit.release.commit"]==$sha' <<< "$exists" >/dev/null ||
        fail 'previous Gateway container changed'
      "${incus_cli[@]}" config set "$prev" boot.autostart=false
      if [[ $(jq -r .status <<< "$exists") != Stopped ]]; then running=true; fi
      parked_releases[0]=$previous_sha
    fi
  fi
  if [[ -f $journal/inventory ]]; then
    journal_old=$(jq -r '.old // empty' "$journal/inventory")
    journal_earlier=$(jq -r '.earlier // empty' "$journal/inventory")
    for each in "$journal_old" "$journal_earlier"; do
      [[ -n $each ]] && [[ $each != "$sha" ]] && [[ $each != "$previous_sha" ]] || continue
      [[ $each =~ ^[a-f0-9]{40}$ ]] || fail 'invalid earlier rollback identity'
      record=$(record_of "gateway-${each:0:12}")
      if [[ $record != '{}' ]]; then parked_releases[${#parked_releases[@]}]=$each; else ctl forget gateway "${each:0:12}" >&2; fi
    done
  fi
  # old is the most recent verified former live, else empty. Newest first: the former live, then earlier ones.
  # A release from before the engine moved has no engine unit: the takeover keeps none of them as old.
  # Nor does a release from before the scheduler timer: no rollback can bring schedule:work back.
  takeover=false
  if [[ $prev != host ]] && grep -qxF host "$journal/engine" 2>/dev/null; then takeover=true; fi
  if [[ -f $journal/scheduler-takeover ]]; then takeover=true; fi
  for each in "${parked_releases[@]}"; do
    [[ $takeover == false ]] || break
    # A former live that stopped before this handover confirmed its units quiet could start them with it: never old.
    if [[ $each == "$previous_sha" ]] && [[ $running == false ]] && [[ ! -f $journal/quiet ]]; then continue; fi
    if [[ " $known " == *" $each "* ]]; then old=$each; break; fi
  done
  # The former owner stops first. A schedule:work claims no minute, so its stop, by what runs, carries correctness; the
  # timers and their runs claim each minute in shared state, so their overlap cannot run a minute twice.
  if [[ $prev == host ]] || [[ $running == true ]]; then
    stop_background "$prev"
    stop_schedule_work "$prev"
    # A schedule:work claims no minute: the minute it stopped in counts as run, so the catch-up skips it.
    if [[ -s $journal/schedule-work-owner ]]; then
      user "$candidate" "$claim" record </dev/null || fail "cannot record the minute schedule:work stopped in"
    fi
  fi
  # A run whose claim fails runs nothing: the claim must work before the timer starts.
  user "$candidate" "$claim" check </dev/null ||
    fail "the scheduler's minute claim does not work in $candidate; the handover stays open: fix the claim state and run --recover"
  # No schedule:work runs or is enabled where the timer starts.
  stop_schedule_work "$candidate"
  # The first release with the engine in live takes the consumer an earlier release left on the host.
  if [[ -f $journal/host-background ]]; then stop_background host "$journal/host-background"; fi
  # Preserve desired services across an unhealthy release so a corrective deploy can start them.
  if start_background "$candidate"; then
    rm -f "$journal/retry-background"
  else
    cp "$journal/background" "$journal/retry-background"
    service_failed=true
    # Another unit's failure stops the list early; the scheduler still starts, or goes back to the former live.
    if ! { run_on "$candidate" systemctl enable --now -- "${scheduler[0]}" </dev/null >&2 &&
        run_on "$candidate" systemctl is-active --quiet -- "${scheduler[0]}" </dev/null; }; then
      hand_back_scheduler
    fi
  fi
  # Always run the current minute in the new live once: its claim skips the run when either side ran the minute already.
  # The guard keeps this start out of a minute's last 2 s, where the claim would skip it and the minute would be lost.
  /usr/local/libexec/orbit-gateway-release-phase scheduler-window "$sha" "$operation"
  run_on "$candidate" systemctl start --no-block -- "${scheduler[1]}" </dev/null >&2 ||
    fail "the scheduler's run did not start in $candidate; the handover stays open: fix the cause and run --recover"
  if [[ -f $journal/engine ]]; then
    if ! engine_serves "$candidate" "$sha" yes; then hand_back_engine; fi
  fi
  if [[ $prev == host ]]; then
    drain_active_horizons host
    # The host's on-demand Gateway pool exits after its last request and idle timeout.
    pool_rc=0
    timeout 630 pidwait -fx 'php-fpm: pool orbit-gateway' || pool_rc=$?
    case $pool_rc in 0|1) ;; *) fail 'old Gateway PHP requests still draining' ;; esac
    if pgrep -fx 'php-fpm: pool orbit-gateway' >/dev/null; then fail 'old Gateway PHP requests still draining'; fi
    while IFS= read -r unit; do
      [[ -z $unit ]] || systemctl disable -- "$unit" </dev/null
    done < "$journal/horizons"
  elif [[ $running == true ]]; then
    drain_http "$prev" </dev/null &
    http_pid=$!
    (drain_active_horizons "$prev") || drain_failed=1
    wait "$http_pid" || drain_failed=1
    [[ $drain_failed == 0 ]] || fail 'former Gateway is still draining'
    # A rollback starts old with its units as they are. Only the selected live consumes jobs or runs the scheduler.
    # systemd exits 1 when no unit file matches a pattern. List every enabled service, let a failed listing
    # stop the phase, and filter here, so a replay after the units were disabled finds an empty match.
    listing=$(enter "$prev" systemctl list-unit-files --state=enabled --type=service,timer --plain --no-legend </dev/null)
    enabled=$(awk '$1 ~ /^((orbit-process-[0-9]+-(horizon|schedule-work)|orbit-gateway-(horizon|engine|schedule))\.service|orbit-gateway-scheduler\.timer)$/ {print $1}' <<< "$listing")
    printf '%s\n' "$enabled" | sort -u - "$journal/horizons" | while IFS= read -r unit; do
      [[ -z $unit ]] || enter "$prev" systemctl disable -- "$unit" </dev/null >&2
    done
    # The former live may be kept for rollback only now: none of its exclusive units can start with it again.
    touch "$journal/quiet"
    sync -f "$journal"
  fi
  # The quiesce phase ends here; the workflow's bounded wait follows before retire.
  if [[ $mode == quiesce ]]; then
    if [[ $running == true ]]; then printf '%s\n' "$prev"; fi
    return 0
  fi
  if [[ $running == true ]]; then response_gate "$prev"; fi
  if [[ $exists != '{}' ]]; then
    # Stop, never freeze: a stopped release holds no memory or swap until a rollback starts it.
    ctl retire gateway "${previous_sha:0:12}" "$operation" >&2
    rm -f -- "$waits/$prev"
  fi
  # Only a verified live deletes what it replaces and rebuilds preparation. An unverified live keeps the earlier
  # releases, at most two beside it, until a later public check or a rollback frees the slot. Either way preparation
  # is owed until confirm_settled sees it rebuilt.
  install -d -m 0700 "$journal"
  printf '%s %s\n' "$operation" "$sha" > "$journal/prep-owed"
  sync -f "$journal"
  for each in "${parked_releases[@]}"; do
    [[ $each != "$old" ]] || continue
    # The takeover's former releases have no engine unit, and an unquiet former live may start its units: neither stays.
    unquiet=false
    if [[ $each == "$previous_sha" ]] && [[ ! -f $journal/quiet ]]; then unquiet=true; fi
    if [[ $verified != true ]] && [[ $takeover == false ]] && [[ $unquiet == false ]]; then
      [[ -z $kept ]] || fail 'more than two stopped Gateway releases would remain'
      kept=$each
      continue
    fi
    record=$(record_of "gateway-${each:0:12}")
    parked "$record" "$each" || fail "stopped release ${each:0:12} is not parked"
    ctl remove gateway "${each:0:12}" >&2
    ctl forget gateway "${each:0:12}" >&2
  done
  touch "$journal/host-retired"
  if [[ $verified == true ]]; then known="$known $sha"; fi
  if [[ -f $journal/engine ]]; then engine_moved=true; fi
  set_inventory "$sha" "$old" "$known" "$kept"
  # Preparation is rebuilt from the verified live after every switch: seed replaces one cloned from another release.
  if [[ $verified == true ]]; then
    ctl seed gateway "$id" "$operation" >&2
    confirm_settled
  fi
  cp "$journal/operation" "$journal/last-operation"
  sync -f "$journal"
  clear_switch
  [[ $service_failed == false ]] || fail 'Gateway selected; a background service needs a corrective deployment'
  [[ $verified == true ]] || fail 'Gateway selected but its public check failed; it keeps the earlier releases until then. With a retained old release: roll back to old, or restore HTTP and run --recover (a corrective build stops at the same failing public check). After a first engine takeover, which keeps no release: build a corrective descendant commit, which may build while HTTP still fails, or restore HTTP and run --recover'
}

case "$action" in
  build)
    force=$1 manifest=$2 rollback=${3:-false}
    if [[ $rollback == true ]]; then
      # Rollback selects the stopped old with its sealed build and web assets. It builds nothing.
      rollback_target || fail 'the selected release is not the retained Gateway release'
      gateway_slot rollback
      # A missing old was just forgotten.
      rollback_target || fail "the selected rollback release is gone; the stopped old is now $(field '.old // "none"')"
      # Record the intent before old starts. Until the switch is journaled, --recover parks old again.
      install -d -m 0700 "$journal"
      printf '%s %s\n' "$operation" "$sha" > "$journal/rollback.next"
      sync -f "$journal"
      mv -fT "$journal/rollback.next" "$journal/rollback"
      sync -f "$journal"
      ctl resume gateway "$id" "$operation" >&2
      # The switch admits only a candidate of this operation.
      "${incus_cli[@]}" config set "$candidate" user.orbit.release.operation="$operation"
      grants "$candidate"
      exit
    fi
    [[ $force != true ]] || fail "Gateway releases require a descendant of live"
    gateway_slot
    # A retry after promotion finds this build's candidate in the preparation slot. It never served: return it first.
    record=$(record_of "$candidate")
    if [[ $record != '{}' ]] && ! retained && ! rollback_target; then
      ctl demote gateway "$operation" "$sha" >&2
    fi
    # Preparation can be missing after a forgotten old freed its slot, or a seed can have stopped half way.
    # seed refuses a fourth container and repeats an unfinished cleanup before anything wakes the preparer.
    record=$(record_of "$prep")
    if [[ -f $inventory ]] && { [[ $record == '{}' ]] ||
        [[ -n $("${incus_cli[@]}" config get "$prep" user.orbit.release.seeded-from) &&
           $("${incus_cli[@]}" config get "$prep" user.orbit.release.seed-ready) != true ]]; }; then
      ctl seed gateway "$(field '.live' | cut -c1-12)" "$operation" >&2
    fi
    if retained; then
      fail 'selected Gateway already serves; reconcile its exact revision or deploy a corrective commit'
    fi
    if [[ ${ORBIT_GATEWAY_INITIAL_MOVE:-0} == 1 && ! -f $inventory ]]; then
      current=$(cat "$root/orbit/REVISION")
      [[ $sha == "$current" ]] || fail 'the move must use the currently serving commit'
    else
      current=$(field '.live')
    fi
    git -c safe.directory="$mirror" -C "$mirror" merge-base --is-ancestor "$current" "$sha" || fail "$sha does not descend from live"
    if [[ -f $inventory ]]; then
      ctl capacity gateway --live="${current:0:12}" >&2
    else
      ctl capacity gateway --host-gateway >&2
    fi
    pinned_runtime=$(release_runtime)
    ctl wake gateway "$operation" >&2
    python3 <(src swamp/ansible/files/gateway-release-guest.py) --runtime "$operation" "$pinned_runtime" >&2
    bash <(src swamp/scripts/gateway-release-checkout.sh) "$mirror" "$sha" "$checkout" \
      "${incus_cli[@]}" exec "$prep" -- runuser -u orbit --
    # The static PHP reads this for its cli SAPI only: every artisan process, Composer's scripts first, gets the host CLI's limits;
    # the web keeps the Caddyfile's.
    enter "$prep" install -D -o root -g root -m 0644 "$checkout/swamp/ansible/files/gateway-web/php-cli.ini" /etc/orbit/php/php-cli.ini
    user "$prep" sh -eu -c '
      cd /home/orbit/orbit/apps/gateway
      rm -rf storage
      ln -s /home/orbit/shared/gateway-storage storage
      ln -s /home/orbit/shared/gateway.env .env'
    log=$(mktemp)
    if ! user "$prep" composer --working-dir="$app" install --no-dev --prefer-dist --no-interaction --no-progress >"$log" 2>&1; then
      tail -c 4000 "$log" >&2
      rm -f -- "$log"
      fail "Composer install failed for apps/gateway"
    fi
    rm -f -- "$log"
    user "$prep" composer --working-dir="$app" check-platform-reqs --no-dev >&2
    user "$prep" mkdir -p "$checkout/apps/agent/delivery"
    printf '%s' "$manifest" | user "$prep" tee "$checkout/apps/agent/delivery/manifest.json" >/dev/null
    enter "$prep" install -d -m 0755 /etc/orbit/gateway-web
    enter "$prep" install -o root -g root -m 0644 "$checkout/swamp/ansible/files/gateway-web/Caddyfile" /etc/orbit/gateway-web/Caddyfile
    enter "$prep" install -o root -g root -m 0644 "$checkout/swamp/ansible/files/gateway-web/orbit-gateway-web.service" /etc/systemd/system/orbit-gateway-web.service
    # Installed, never enabled here: retire starts the engine and the scheduler timer in the candidate only after their
    # owner stopped them. The scheduler's run starts only from its timer.
    for unit in "$engine" "${scheduler[@]}"; do
      enter "$prep" install -o root -g root -m 0644 "$checkout/swamp/ansible/files/gateway-web/$unit" "/etc/systemd/system/$unit"
    done
    enter "$prep" bash "$checkout/swamp/ansible/files/gateway-web/orbit-gateway-rust-install" \
      "$checkout/swamp/ansible/files/gateway-web" "$rust_service_account"
    # Prefix drop-ins reach the web, Horizon, schedule and Gateway Process units, also the Process units added later.
    for dropin in orbit-gateway-.service.d orbit-process-.service.d; do
      enter "$prep" install -D -o root -g root -m 0644 "$checkout/swamp/ansible/files/gateway-web/orbit-fleet-proxy.conf" "/etc/systemd/system/$dropin/50-orbit-fleet-proxy.conf"
    done
    enter "$prep" systemctl daemon-reload
    user "$prep" rm -f -- "$root/.gateway-env-digest"
    cache_config "$prep" >/dev/null
    rust_release_policy "$prep" >/dev/null || fail 'Rust Gateway configuration check failed during prepare'
    /usr/local/libexec/orbit-gateway-unit apply-preparation "$operation" >&2
    grants "$prep"
    ;;
  web)
    # The archive header/token stays on stdin. Retained releases already hold their verified web build.
    if retained || rollback_target; then exit 0; fi
    [[ $1 =~ ^[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+$ ]] || fail 'invalid release repository'
    printf 'https://github.com/%s\n' "$1" | user "$prep" tee "$checkout/GATEWAY_ORIGIN" >/dev/null
    enter "$prep" install -d -m 0750 -o orbit -g orbit /home/orbit/web </dev/null
    # Run the same bounded extraction and digest validation used by host releases.
    enter "$prep" env ORBIT_GATEWAY_WEB_GROUP=orbit ORBIT_GATEWAY_INSTALL_RUST=1 ORBIT_GATEWAY_WEB_ARCHIVE_STDIN="${ORBIT_GATEWAY_WEB_ARCHIVE_STDIN:-0}" bash "$checkout/swamp/scripts/gateway-release-web.sh" "$id" "$@"
    enter "$prep" test -x /usr/local/libexec/orbit-gateway-rust
    user "$prep" ln -sfnT "releases/$id" /home/orbit/web/current
    # Sealed clones have independent web trees. Only the newly checked web build
    # belongs in the preparation snapshot; never traverse a symlink or a shared mount.
    user "$prep" find /home/orbit/web/releases -xdev -regextype posix-extended -mindepth 1 -maxdepth 1 \
      '!' -name "$id" '!' -name ".$id.digest" \
      -regex '.*/([a-f0-9]{12}|\.[a-f0-9]{12}\.(partial|digest))' -exec rm -rf -- '{}' +
    ;;
  clone)
    # The preparer itself becomes the candidate: no clone, so the Gateway never holds a fourth container.
    digest=$1
    if retained || rollback_target; then fail "cannot promote over a retained Gateway release"; fi
    gateway_slot
    record=$(record_of "$candidate")
    if [[ $record == '{}' ]]; then
      # A retry can find this exact build already parked. Never execute guest code in a sealed preparer twice.
      if [[ $("${incus_cli[@]}" config get "$prep" user.orbit.release.operation) != "$operation" ]]; then fail 'preparer operation changed'; fi
      if [[ $("${incus_cli[@]}" config get "$prep" user.orbit.release.parked-seal) != "$operation/$sha/$digest" ]]; then
        # Publish REVISION only after code, configuration and the checked web build all exist.
        user "$prep" test -s /home/orbit/web/current/index.html
        printf '%s\n' "$sha" | user "$prep" tee "$checkout/REVISION.next" >/dev/null
        user "$prep" mv -T "$checkout/REVISION.next" "$checkout/REVISION"
        "${incus_cli[@]}" config set "$prep" user.orbit.release.commit="$sha" user.orbit.release.artifact="$digest" user.orbit.release.parked-seal="$operation/$sha/$digest"
      fi
    fi
    ctl promote gateway "$operation" "$sha" "$digest" >&2
    src swamp/scripts/gateway-release-seal.sh | enter "$candidate" /bin/sh -se
    ;;
  snapshot)
    # Older workflow definitions still dispatch this phase during the transition.
    exit 0
    ;;
  migrate)
    # A rollback runs old's code on the current schema. Migrations are expand-only, so it never migrates.
    if retained || rollback_target; then echo migrate-exit=0; exit; fi
    set +e
    output=$(artisan "$candidate" migrate --force --isolated=1 --no-interaction 2>&1)
    result=$?
    set -e
    printf '%s\n' "$output" | tail -c 1500
    printf 'migrate-exit=%s\n' "$result"
    ;;
  wait-idle)
    artisan "$candidate" gateway:release:wait-idle --no-interaction "$@"
    ;;
  swamp-credentials)
    # The guest sees the shared env only as a read-only projection. The candidate mints (or resumes) and verifies each due token,
    # this host installs it as orbit and publishes it to the guest, and the candidate then caches it and checks every live token.
    for kind in read run; do
      artisan "$candidate" gateway:swamp-credentials --mint-for-host="$kind" --no-interaction \
        | runuser -u orbit -- python3 -I -c "$(src swamp/scripts/gateway-swamp-token-install.py)" "$kind"
    done
    /usr/local/libexec/orbit-gateway-environment refresh
    artisan "$candidate" gateway:swamp-credentials --release --no-interaction
    ;;
  swamp-credentials-revoke)
    [[ $(field '.live') == "$sha" ]] || fail 'candidate is no longer live'
    artisan "$candidate" gateway:swamp-credentials --revoke --no-interaction
    ;;
  ready)
    address=$(ctl address gateway "$id")
    proxy=$(ip -4 -j addr show orbitgw0 | jq -er '.[0].addr_info[] | select(.scope == "global").local')
    [[ $proxy != *$'\n'* ]] || fail 'Gateway bridge has several IPv4 addresses'
    enter "$candidate" install -d -m 0755 /etc/orbit/gateway-web
    previous_bind=$(enter "$candidate" cat /etc/orbit/gateway-web/runtime.env 2>/dev/null || :)
    printf 'GATEWAY_BIND_ADDRESS=%s\nGATEWAY_TRUSTED_PROXY=%s\n' "$address" "$proxy" |
      enter "$candidate" tee /etc/orbit/gateway-web/runtime.env >/dev/null
    bind_changed=false
    if [[ $previous_bind != "$(enter "$candidate" cat /etc/orbit/gateway-web/runtime.env)" ]]; then bind_changed=true; fi
    verify_candidate "$bind_changed"
    ;;
  switch)
    expected=$1
    if [[ -f $journal/operation ]]; then
      fence_admissions
      publish_forward
      cat "$journal/generations"
      exit
    fi
    previous=''
    if [[ -f $inventory ]]; then previous=$(field '.live | select(test("^[0-9a-f]{40}$"))'); fi
    [[ ${previous:0:12} == "$expected" ]] || fail 'live changed after admission'
    generations=$(artisan "$candidate" gateway:release:cleanup --no-interaction | jq -ce .generations)
    if [[ $previous != "$sha" ]]; then
      /usr/local/libexec/orbit-gateway-unit apply-candidate "$operation" "$sha" >&2
      verify_candidate false
      install -d -m 0700 "$journal"
      prev=host
      if [[ $previous ]]; then
        prev=gateway-${previous:0:12}
        cp -- "$inventory" "$journal/inventory"
      else
        [[ ${ORBIT_GATEWAY_INITIAL_MOVE:-0} == 1 ]] || fail 'missing live container inventory'
        rm -f -- "$journal/inventory"
      fi
      printf '%s\n' "$prev" > "$journal/machine"
      # The engine's owner: the former live once a handover moved it there, else the host. A candidate without the unit
      # is refused here, while it is still private and the serving release is untouched. The engine then moves with the
      # other exclusive background units; only a host consumer an earlier release left needs its own stop.
      rm -f -- "$journal/engine" "$journal/host-background" "$journal/quiet" "$journal/scheduler-takeover"
      # The former owner's schedule:work units, by what they run: they only stop, and only they go back in a hand-back.
      schedule_work_units "$prev" > "$journal/schedule-work-owner" || fail "cannot list the units on $prev"
      # The takeover from schedule:work deletes the releases from before the timer: only a timer confirmed absent and a
      # schedule:work owner found make one. Any other timer state is a fault to repair; the switch changes nothing.
      if [[ $prev != host ]]; then
        timer_state=$(enter "$prev" systemctl show -p LoadState --value -- "${scheduler[0]}" </dev/null) ||
          fail "cannot read the scheduler timer of $prev"
        case $timer_state in
          loaded) ;;
          not-found)
            # An installed, disabled and stopped schedule:work unit is no owner: a timer release keeps one.
            owner=false
            while IFS= read -r unit; do
              [[ -n $unit ]] || continue
              unit_state=$(enter "$prev" systemctl show -p ActiveState -p UnitFileState -- "$unit" </dev/null) ||
                fail "cannot read $unit on $prev"
              case $unit_state in *ActiveState=active*|*ActiveState=activating*|*ActiveState=reloading*|*UnitFileState=enabled*) owner=true ;; esac
            done < "$journal/schedule-work-owner"
            [[ $owner == true ]] || fail "$prev has neither the scheduler timer nor a running or enabled schedule:work unit"
            touch "$journal/scheduler-takeover" ;;
          *) fail "the scheduler timer of $prev is $timer_state; repair it before a release" ;;
        esac
      fi
      bus=$(bus_state "$candidate") || fail 'cannot read whether the Gateway runs the machine bus'
      if [[ $bus == yes ]]; then
        [[ $(enter "$candidate" systemctl show -p LoadState --value -- "$engine" </dev/null) == loaded ]] ||
          fail 'the candidate has no engine unit; the serving release keeps its consumer'
        if [[ $prev != host ]] && engine_in_container; then echo "$prev"; else echo host; fi > "$journal/engine"
        if [[ $prev != host ]] && grep -qxF host "$journal/engine"; then echo "$engine" > "$journal/host-background"; fi
      fi
      {
        remember_background "$prev"
        if [[ -f $journal/retry-background ]]; then cat "$journal/retry-background"; fi
        if [[ $bus == yes ]]; then echo "$engine"; fi
        # The scheduler runs in live, always.
        echo "${scheduler[0]}"
      } | sort -u > "$journal/background"
      printf '%s\n' "${2:-}" > "$journal/horizon"
      active_horizons "$prev" > "$journal/horizons"
      printf '%s\n' "$generations" > "$journal/generations"
      if grep -qxF orbit-agent-view.service "$journal/background"; then enter "$candidate" systemctl start orbit-agent-view.service; fi
      enter "$candidate" systemctl enable orbit-gateway-web.service "${rust_units[@]}"
      # Set autostart after committing to forward recovery; a failed private build must stay disposable.
      # No on-disk or live traffic selection changes until the database has durably
      # rejected new admissions for all builders declared obsolete by this candidate.
      record_switch
      fence_admissions
      publish_forward
    fi
    printf '%s\n' "$generations"
    ;;
  public-ready)
    check_release "$sha"
    mark_verified "$sha"
    ;;
  settle)
    # Without an open handover: once live passes its public check, free the slot an unverified live kept.
    [[ ! -e $journal/operation && $(field '.live') == "$sha" ]] || fail 'finish the Gateway handover first'
    settle_all
    ;;
  recover)
    ctl resume gateway "$id" "$operation" >&2
    fence_admissions
    publish_forward
    finish_forward
    ;;
  start-horizon)
    [[ $(field '.live') == "$sha" ]] || fail 'candidate is no longer live'
    start_horizons "$candidate" "$1"
    ;;
  cleanup)
    [[ $(field '.live') == "$sha" ]] || fail 'candidate is no longer live'
    artisan "$candidate" gateway:release:cleanup --no-interaction "$1"
    ;;
  cleanup-versions)
    [[ ! -f $journal/operation && $(field '.live') == "$sha" ]] || fail 'finish the Gateway handover before checking cleanup'
    # Only the handover that retire recorded last speaks for live. A replayed receipt of an earlier tenure of the same
    # commit would record this tenure's stopped releases against the wrong release.
    [[ $(cat "$journal/last-operation" 2>/dev/null) == "$operation" ]] || fail 'the cleanup check belongs to an earlier handover'
    rc=0
    artisan "$candidate" operations:check-cleanup --json --release-operation="$operation" || rc=$?
    case $rc in 0|75) ;; *) exit "$rc" ;; esac
    ;;
  quiesce) finish_forward quiesce ;;
  retire) finish_forward ;;
  prune|prune-pending) : ;;
  *) fail "unknown phase $action" ;;
esac
