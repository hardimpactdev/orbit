#!/usr/bin/env bash
# Tests of omega-host-copy.sh's inner rebind: after the rebind and the egress check, the inner nodes get one full converge, so
# what their Incus holds (the Instance profile's proxy, the Instance image) follows the host before the base is snapshotted.
#   bash dev/fanout/tests/host-copy.test.sh
set -uo pipefail
HERE=$(cd "$(dirname "$0")/.." && pwd)
fail=0
check() { if [ "$2" = "$3" ]; then echo "ok   $1"; else echo "FAIL $1: got '$2', want '$3'"; fail=1; fi; }

fn=$(sed -n '/^rebind_inner() {$/,/^}$/p' "$HERE/omega-host-copy.sh")
check "rebind_inner found" "$([ -n "$fn" ] && echo yes)" yes
calls=$(
  # Stubs for the helpers rebind_inner calls; each records its call.
  say() { :; }
  die() { echo "die $*"; }
  inc_on() { echo "inc_on $*"; }
  on_fanout() { echo "on_fanout $*"; }
  start_destination_base() { echo "start"; }
  HOST=shark NAME=omega-base BEAST_BRIDGE=10.253.0.1 INNER_PROXY=10.232.2.1 INNER_GUESTS="gateway app-dev app-prod"
  INNER_REBIND=true bridge_ip=10.253.4.1
  eval "$fn"
  rebind_inner
)
steps=$(sed -n 's/^on_fanout \([a-z_]*\) .*/\1/p' <<<"$calls" | tr '\n' ' ')
check "no die" "$(grep -c '^die' <<<"$calls")" 0
check "inner steps in order" "$steps" "gateway_proxy_ensure inner_retake_base wait_fleet gateway_github_check tooling_push "
check "converge is the last inner step" "$(grep '^on_fanout' <<<"$calls" | tail -n 1)" \
  "on_fanout tooling_push omega-base && fleet_converge omega-base"
exit "$fail"
