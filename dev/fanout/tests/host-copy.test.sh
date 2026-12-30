#!/usr/bin/env bash
# Tests of orbit-host-copy.sh's outer and inner rebind:
#   - rebind_outer handles both distinct host bridges (Beast -> Shark) and identical host bridges (Beast -> Sabre)
#   - rebind_inner converges the inner nodes after the rebind and egress check before snapshotting
#   - --runtime relays a runtime with its message bus and that bus's unit, or one from before the bus without either
#   bash dev/fanout/tests/host-copy.test.sh
set -uo pipefail
HERE=$(cd "$(dirname "$0")/.." && pwd)
fail=0
check() { if [ "$2" = "$3" ]; then echo "ok   $1"; else echo "FAIL $1: got '$2', want '$3'"; fail=1; fi; }

fn_outer=$(sed -n '/^rebind_outer() {$/,/^}$/p' "$HERE/orbit-host-copy.sh")
check "rebind_outer found" "$([ -n "$fn_outer" ] && echo yes)" yes
same_bridge=$(
  say() { :; }
  die() { echo "die $*"; }
  inc_on() { echo "inc_on $*"; }
  inner_proxy_dnat() { echo "inner_proxy_dnat"; }
  HOST=sabre NAME=orbit-base BEAST_BRIDGE=10.253.2.1 bridge_ip=10.253.2.1 REBIND_FILES="/etc/apt/apt.conf.d/90orbit-egress"
  eval "$fn_outer"
  rebind_outer
)
check "rebind_outer skips sed when Beast and Sabre share bridge IP" "$(grep -c 'rebind ' <<<"$same_bridge")" 0
check "rebind_outer still runs inner_proxy_dnat on shared bridge IP" "$(grep -c '^inner_proxy_dnat$' <<<"$same_bridge")" 1

fn=$(sed -n '/^rebind_inner() {$/,/^}$/p' "$HERE/orbit-host-copy.sh")
check "rebind_inner found" "$([ -n "$fn" ] && echo yes)" yes
calls=$(
  # Stubs for the helpers rebind_inner calls; each records its call.
  say() { :; }
  die() { echo "die $*"; }
  inc_on() { echo "inc_on $*"; }
  on_fanout() { echo "on_fanout $*"; }
  start_destination_base() { echo "start"; }
  HOST=shark NAME=orbit-base BEAST_BRIDGE=10.253.2.1 INNER_PROXY=10.232.2.1 INNER_GUESTS="gateway app-dev app-prod"
  INNER_REBIND=true bridge_ip=10.253.0.1
  eval "$fn"
  rebind_inner
)
steps=$(sed -n 's/^on_fanout \([a-z_]*\) .*/\1/p' <<<"$calls" | tr '\n' ' ')
check "no die" "$(grep -c '^die' <<<"$calls")" 0
check "inner steps in order" "$steps" "hub_proxy_ensure inner_stop_guests wait_fleet hub_github_check tooling_push "
check "converge is the last inner step" "$(grep '^on_fanout' <<<"$calls" | tail -n 1)" \
  "on_fanout tooling_push orbit-base && fleet_converge orbit-base"
check "the inner guests stop before the container" \
  "$(grep -oE 'inner_stop_guests|inc_on shark stop' <<<"$calls" | paste -sd' ')" "inner_stop_guests inc_on shark stop"

# A guest stop that fails aborts the rebind before the container's stop, forced or not. inner_stop_guests is the real one, over
# a fake incus that runs `exec` commands here; the other steps on the host are only logged.
stub=$(mktemp -d); trap 'rm -rf "$stub"' EXIT
cat >"$stub/incus" <<'S'
#!/usr/bin/env bash
[ "$1" != --project ] || shift 2
case "$1" in
  exec) while [ "$1" != -- ]; do shift; done; shift; exec "$@" ;;
  list) [ "$FAKE_FAILS" != list ] || exit 1; echo app-dev,RUNNING ;;
  stop) [ "$FAKE_FAILS" != stop ] || exit 1 ;;
esac
S
chmod +x "$stub/incus"
rebind_with() { # rebind_with <list|stop|none>: rebind_inner with that inner step failing; prints its calls and exit code
  (
    set -e
    export FAKE_FAILS=$1
    say() { :; }
    die() { echo "die $*"; exit 1; }
    inc_on() { echo "inc_on $*"; case "$*" in *"stop orbit-base --timeout"*) return 1 ;; esac; }
    on_fanout() {
      echo "on_fanout $*"
      case "$1" in inner_stop_guests*) PATH="$stub:$PATH" FANOUT_HOST=shark bash -c ". '$HERE/fanout-common.sh' && $1" 2>/dev/null ;; esac
    }
    start_destination_base() { echo "start"; }
    HOST=shark NAME=orbit-base BEAST_BRIDGE=10.253.2.1 INNER_PROXY=10.232.2.1 INNER_GUESTS=app-dev INNER_REBIND=true bridge_ip=10.253.0.1
    eval "$fn"
    rebind_inner
  )
  echo "exit $?"
}
calls=$(rebind_with none)
check "with the guests stopped, a missed clean stop is forced" "$(grep -c '^inc_on shark stop orbit-base --force$' <<<"$calls") $(tail -n 1 <<<"$calls")" "1 exit 0"
# --runtime between two clones of this host. `incus exec` runs here, over a folder per clone, and the last step is only logged.
relay=$stub/relay
mkdir -p "$relay"
cat >"$relay/incus" <<'S'
#!/usr/bin/env bash
case "$1" in
  config) echo orbit-base; exit 0 ;;
  exec) box=$RELAY/$4; shift 5 ;;
  *) exit 1 ;;
esac
[ "$1" != runuser ] || shift 4
argv=(); for arg; do argv+=("${arg//\/srv\//$box/srv/}"); done
exec "${argv[@]}"
S
printf '#!/bin/sh\necho head\n' >"$relay/git"
printf '#!/bin/sh\necho "2: eth0 inet 192.168.6.20/24"\n' >"$relay/ip"
chmod +x "$relay"/{incus,git,ip}
relay_runtime() { # relay_runtime <files of the source's runtime...>: the destination's target/release after the relay
  rm -rf "$relay/src" "$relay/dst" "$relay/home"
  mkdir -p "$relay"/src/srv/{orbit-runtime/current/{bin,units},orbit-agent/current/bin} "$relay/dst/srv/workspace/target/release" "$relay/home/orbit-fanout"
  echo commit=head >"$relay/src/srv/orbit-runtime/current/VERSION"
  echo agent >"$relay/src/srv/orbit-agent/current/bin/orbit-agent"
  for file; do echo "relayed ${file##*/}" >"$relay/src/srv/orbit-runtime/current/$file"; done
  # What an earlier build left in the destination is of another commit.
  for file in orbit-hub orbit-bus orbit-bus.service; do echo stale >"$relay/dst/srv/workspace/target/release/$file"; done
  cat >"$relay/home/orbit-fanout/fanout-common.sh" <<'S'
for fn in tooling_push runtime_publish wait_fleet hub_ca_trust fleet_join fleet_converge; do eval "$fn() { echo \"$fn \$*\" >>\"\$RELAY/steps\"; }"; done
S
  : >"$relay/steps"
  HOME="$relay/home" RELAY="$relay" PATH="$relay:$PATH" bash "$HERE/orbit-host-copy.sh" --runtime beast:src beast:dst >"$relay/out" 2>&1 || { cat "$relay/out"; return 1; }
  (cd "$relay/dst/srv/workspace/target/release" && for file in *; do echo "$file: $(cat "$file")"; done)
}
check "a relay brings the bus and its unit" "$(relay_runtime bin/orbit-hub bin/orbit-bus units/orbit-bus.service)" \
  "orbit-agent: agent"$'\n'"orbit-bus: relayed orbit-bus"$'\n'"orbit-bus.service: relayed orbit-bus.service"$'\n'"orbit-hub: relayed orbit-hub"
check "a relay publishes in the steps of a local build" "$(paste -sd' ' "$relay/steps")" \
  "tooling_push dst runtime_publish dst wait_fleet dst 120 hub_ca_trust dst fleet_join dst fleet_converge dst"
check "a relay from before the bus leaves no bus of another build" "$(relay_runtime bin/orbit-hub)" \
  "orbit-agent: agent"$'\n'"orbit-hub: relayed orbit-hub"

for step in list stop; do
  calls=$(rebind_with "$step")
  check "a failed guest $step aborts the rebind" "$(tail -n 1 <<<"$calls")" "exit 1"
  check "a failed guest $step leaves the container running" "$(grep -cE '^inc_on shark stop|^start$' <<<"$calls")" 0
done
exit "$fail"
