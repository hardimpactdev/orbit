#!/usr/bin/env bash
# Tests of fanout-proof.sh's running-binary attestation (attest_running): a proof runs only when every running Hub and
# Orbit Agent executes its staged binary; a stale running binary refuses (exit 10) and unobservable evidence (MainPID 0, no
# answer, an empty or failed attestation) is an infrastructure failure (exit 12), never a pass.
#   bash dev/fanout/tests/proof.test.sh
set -uo pipefail
HERE=$(cd "$(dirname "$0")/.." && pwd)
fail=0
check() { if [ "$2" = "$3" ]; then echo "ok   $1"; else echo "FAIL $1: got '$2', want '$3'"; fail=1; fi; }

fn=$(sed -n '/^attest_running() {$/,/^}$/p' "$HERE/fanout-proof.sh")
check "attest_running found" "$([ -n "$fn" ] && echo yes)" yes
check "the record keeps the attestation" "$(grep -c 'r\["attestation"\]=json.loads' "$HERE/fanout-proof.sh")" 1

OK_JSON='{"failure": null, "ok": true, "processes": [{"guest": "gateway", "unit": "orbit-hub.service", "status": "ok", "running_sha256": "aaaa"}]}'
STALE_JSON='{"failure": "infrastructure: a running process executes a stale binary", "ok": false, "processes": [{"guest": "app-dev", "status": "stale"}]}'
ZERO_JSON='{"failure": "infrastructure: running-binary evidence unobservable", "ok": false, "processes": [{"guest": "app-dev", "pid": 0, "status": "unobservable"}]}'

# attempt <attest exit> <attest stdout>: runs attest_running with a fake fanout_on_host; prints "<exit>|<ATTESTATION>|<stderr>".
attempt() {
  local err; err=$(mktemp)
  out=$(
    FAKE_RC=$1 FAKE_OUT=$2 HOST=beast CLONE=orbit-beast-1
    fanout_on_host() { echo "$1" >>"$err.calls"; printf '%s' "$FAKE_OUT"; return "$FAKE_RC"; }
    eval "$fn"
    ATTESTATION=
    attest_running 2>"$err"
    printf '%s' "$ATTESTATION"
  )
  printf '%s|%s|%s' "$?" "$out" "$(cat "$err")"
  CALLS=$(cat "$err.calls" 2>/dev/null); rm -f "$err" "$err.calls"
}

r=$(attempt 0 "$OK_JSON")
check "attested processes pass" "${r%%|*}" 0
check "the evidence is kept for the record" "$(cut -d'|' -f2 <<<"$r")" "$OK_JSON"
attempt 0 "$OK_JSON" >/dev/null
check "the clone's fleet is attested" "$CALLS" "fleet_attest orbit-beast-1"

r=$(attempt 10 "$STALE_JSON")
check "a stale running binary refuses with 10" "${r%%|*}" 10
check "the refusal says stale" "$(grep -c 'REFUSED: beast:orbit-beast-1: a running Hub or Orbit Agent executes a stale binary' <<<"$r")" 1
check "a refusal keeps no evidence" "$(cut -d'|' -f2 <<<"$r")" ""

r=$(attempt 12 "$ZERO_JSON")
check "MainPID 0 is an infrastructure failure (12)" "${r%%|*}" 12
check "MainPID 0 is reported as infrastructure" "$(grep -c 'INFRASTRUCTURE FAILURE' <<<"$r")" 1
check "MainPID 0 is not a product result" "$(grep -c 'not a product result' <<<"$r")" 1

r=$(attempt 255 "")
check "no answer from the host is an infrastructure failure" "${r%%|*}" 12
r=$(attempt 1 "fanout-fleet: incus: command not found")
check "a failing attestation tool is an infrastructure failure" "${r%%|*}" 12
r=$(attempt 0 "")
check "a pass without evidence is an infrastructure failure" "${r%%|*}" 12
r=$(attempt 0 '{"ok": true, "processes": []}')
check "a pass that attested no process is an infrastructure failure" "${r%%|*}" 12
r=$(attempt 0 '{"ok": false, "processes": [{"guest": "gateway"}]}')
check "exit 0 with ok false is an infrastructure failure" "${r%%|*}" 12

# The whole script on a fake host that is this machine: every call to it is logged, in order.
home=$(mktemp -d); trap 'rm -rf "$home"' EXIT
mkdir -p "$home/bin" "$home/orbit-fanout"
printf '#!/bin/sh\necho "2: eth0    inet 192.168.6.20/24 scope global eth0"\n' >"$home/bin/ip"
printf '#!/bin/sh\necho guard >>"$HOME/calls"; echo ok\n' >"$home/orbit-fanout/fanout-guard.sh"
printf '#!/bin/sh\necho command >>"$HOME/calls"; exit 3\n' >"$home/orbit-fanout/fanout-slot-run.sh"
cat >"$home/orbit-fanout/fanout-common.sh" <<'S'
runtime_stale_reason() { echo stale >>"$HOME/calls"; }
as_agent() { echo head >>"$HOME/calls"; echo 0123456789abcdef; }
runtime_id() { echo runtime >>"$HOME/calls"; echo rid; }
fleet_attest() { echo attest >>"$HOME/calls"; echo "$FAKE_ATTEST"; }
S
chmod +x "$home/bin/ip" "$home"/orbit-fanout/*.sh
proof() { : >"$home/calls"; env PATH="$home/bin:$PATH" HOME="$home" FAKE_ATTEST="$OK_JSON" FANOUT_PROOF_DIR="$home/out" bash "$HERE/fanout-proof.sh" "$@" 2>&1; }
out=$(proof --host beast orbit-beast-1 t -- cargo test); rc=$?
check "the command's exit code comes back" "$rc" 3
check "attestation runs immediately before the command" "$(paste -sd' ' "$home/calls")" "guard stale head runtime attest command"
out=$(proof --host beast --reset orbit-beast-1 t -- cargo test); rc=$?
check "--reset is an unknown option" "$rc:$out" "2:fanout-proof.sh: error: unknown option --reset (see --help)"
check "--reset reaches no host" "$(cat "$home/calls")" ""
exit "$fail"
