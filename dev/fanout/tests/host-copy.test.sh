#!/usr/bin/env bash
# Tests of orbit-host-copy.sh's outer and inner rebind:
#   - rebind_outer handles both distinct host bridges (Beast -> Shark) and identical host bridges (Beast -> Sabre)
#   - rebind_inner converges the inner nodes after the rebind and egress check before snapshotting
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
check "inner steps in order" "$steps" "gateway_proxy_ensure inner_retake_base wait_fleet gateway_github_check tooling_push "
check "converge is the last inner step" "$(grep '^on_fanout' <<<"$calls" | tail -n 1)" \
  "on_fanout tooling_push orbit-base && fleet_converge orbit-base"
exit "$fail"
