#!/usr/bin/env bash
# Run one proof in an Orbit fan-out clone, in the foreground, from the Mac (or the clone's host).
#
#   dev/fanout/fanout-proof.sh --host beast orbit-beast-1 proof-mcp -- python3 swamp/proof/runner/runner.py job mcp:tools
#   dev/fanout/fanout-proof.sh --host beast orbit-beast-1 node-bootstrap -- cargo test --locked -p orbit-gateway node_add_bootstraps_over_ssh
#   dev/fanout/fanout-proof.sh --host shark --reset orbit-shark-1 gateway-api -- cargo test --locked -p orbit-gateway
#
# Contract: the host guard first (exit 11 on pause), a stale-runtime refusal (exit 10), the running-binary attestation
# (exit 10 stale, 12 unobservable), the command as agent in /srv/workspace with its output streamed here, a record copied to
# this machine, and the command's exit code.
#
# Stale runtime: the inner fleet runs /srv/orbit-runtime/current. The proof refuses (exit 10) when that runtime was built from a
# commit whose Rust inputs (crates, Cargo.toml, Cargo.lock, rust-toolchain.toml) differ from the clone's HEAD. Fix it with
# orbit-clone.sh runtime <clone> (Sabre: relay one with orbit-host-copy.sh --runtime).
# --reset restores the inner guests to their base snapshots first (orbit-clone.sh reset), for a proof that needs a clean fleet.
# Running binaries: a matching VERSION or `current` symlink does not prove what runs. After any reset and immediately before
# the command, fanout-fleet.py attest hashes /proc/<MainPID>/exe of orbit-gateway.service and each inner node's
# orbit-agent.service against the staged builds. A stale running binary refuses (exit 10, even with --allow-stale, which only
# covers the runtime's commit); MainPID 0, an unreadable exe or no evidence at all is an infrastructure failure (exit 12),
# never a product result.
# A cargo command in the proof holds one of the host's cargo slots (fanout-slot-run.sh).
#
# Record: <out>/<clone>/<UTC time>-<label>.log (the output) and .json (clone, host, HEAD, runtime, command, exit, seconds,
# attestation: the running-binary evidence).
# Exit codes: the command's, 2 usage or connection error, 10 stale runtime or stale running binary, 11 the host guard says
# pause, 12 running-binary evidence unobservable (infrastructure failure).

set -euo pipefail
PROG=$(basename "$0")
HERE=$(cd "$(dirname "$0")" && pwd)
HOST="${FANOUT_X_HOST:-beast}"
PROJECT="${FANOUT_PROJECT:-orbit-instances-nested}"
OUT="${FANOUT_PROOF_DIR:-$HOME/orbit-proofs}"
RESET=0
ALLOW_STALE=0

usage() { sed -n '2,26p' "$0" | sed 's/^# \{0,1\}//'; cat <<EOF

Usage: $PROG [--host <host>] [--reset] [--allow-stale] [--out <dir>] <clone> <label> -- <command> [args...]
EOF
}
die() { printf '%s: error: %s\n' "$PROG" "$*" >&2; exit 2; }
say() { printf '[%s] %s\n' "$PROG" "$*" >&2; }

ARGS=()
while [ $# -gt 0 ]; do
  case "$1" in
    -h | --help) usage; exit 0 ;;
    --host) HOST=$2; shift ;;
    --reset) RESET=1 ;;
    --allow-stale) ALLOW_STALE=1 ;;
    --out) OUT=$2; shift ;;
    --project) PROJECT=$2; shift ;;
    --) shift; break ;;
    -*) die "unknown option $1 (see --help)" ;;
    *) ARGS+=("$1") ;;
  esac
  shift
done
[ "${#ARGS[@]}" -eq 2 ] || { usage >&2; exit 2; }
CLONE=${ARGS[0]} LABEL=${ARGS[1]}
[ $# -gt 0 ] || die "missing the command after --"
[[ "$CLONE" =~ ^[a-z][a-z0-9-]{1,40}[a-z0-9]$ ]] || die "bad clone name '$CLONE'"
[[ "$LABEL" =~ ^[A-Za-z0-9._-]+$ ]] || die "bad label '$LABEL'"

# shellcheck source=dev/fanout/fanout-common.sh
FANOUT_HOSTS_ONLY=1 . "$HERE/fanout-common.sh"
local_host=$(fanout_self)
on_host() { if [ "$HOST" = "$local_host" ]; then bash -c "$1"; else fanout_ssh "$HOST" "bash -c $(printf '%q' "$1")"; fi; }
fanout_on_host() { on_host "cd ~/orbit-fanout && FANOUT_HOST=$HOST bash -c $(printf '%q' ". ./fanout-common.sh && $1")"; }

# 1. The guard.
# shellcheck disable=SC2088 # the tilde expands on the host
if ! guard=$(on_host "~/orbit-fanout/fanout-guard.sh $HOST" 2>&1); then
  echo "REFUSED: $guard" >&2; exit 11
fi
say "$guard"
# 2. The stale runtime.
stale=$(fanout_on_host "runtime_stale_reason $CLONE") || die "cannot read the runtime of $HOST:$CLONE"
if [ -n "$stale" ]; then
  if [ "$ALLOW_STALE" = 1 ]; then say "WARNING (--allow-stale): $stale"
  else echo "REFUSED: $HOST:$CLONE: $stale. Run orbit-clone.sh runtime $CLONE on $HOST (Sabre: orbit-host-copy.sh --runtime)." >&2; exit 10; fi
fi
# 3. A clean inner fleet when asked.
[ "$RESET" = 0 ] || fanout_on_host "inner_reset $CLONE && wait_fleet $CLONE 180" >&2
head=$(fanout_on_host "as_agent $CLONE /srv/workspace git rev-parse HEAD")
runtime=$(fanout_on_host "runtime_id $CLONE")
# 4. The running binaries, after any reset and immediately before the command.
# attest_running: sets ATTESTATION to the evidence JSON, or exits 10 (stale) or 12 (unobservable: infrastructure).
attest_running() {
  local out rc
  set +e
  out=$(fanout_on_host "fleet_attest $CLONE")
  rc=$?
  set -e
  case "$rc" in
    0)
      if ! python3 -c 'import json,sys; e=json.loads(sys.argv[1]); sys.exit(0 if e.get("ok") is True and e.get("processes") else 1)' "$out" 2>/dev/null; then
        echo "INFRASTRUCTURE FAILURE: $HOST:$CLONE: the running-binary attestation passed without evidence: ${out:-no output}" >&2
        exit 12
      fi
      ATTESTATION=$out ;;
    10)
      echo "REFUSED: $HOST:$CLONE: a running Hub or Technician executes a stale binary although the staged build matches." \
        "Restart it (orbit-clone.sh runtime $CLONE, or fanout-fleet agents in the clone). Evidence: $out" >&2
      exit 10 ;;
    *)
      echo "INFRASTRUCTURE FAILURE: $HOST:$CLONE: running-binary evidence unobservable (exit $rc; MainPID 0, an unreadable" \
        "/proc/<pid>/exe or no answer): not a product result. Evidence: ${out:-none}" >&2
      exit 12 ;;
  esac
}
ATTESTATION=
attest_running
say "running binaries attested: $(python3 -c 'import json,sys; print(", ".join(p["guest"] + " " + p["unit"] + " " + p["running_sha256"][:12] for p in json.loads(sys.argv[1])["processes"]))' "$ATTESTATION")"
# 5. The run, under a cargo slot when the command is cargo.
mkdir -p "$OUT/$CLONE"
stamp=$(date -u +%Y%m%dT%H%M%SZ)
log="$OUT/$CLONE/$stamp-$LABEL.log"
x=("$HERE/fanout-x.sh" --host "$HOST" --project "$PROJECT" "$CLONE" -- "$@")
if [ "$1" = cargo ]; then
  # shellcheck disable=SC2016,SC2088 # the tilde expands on the host
  inner="~/orbit-fanout/fanout-slot-run.sh "$(printf '%q ' "proof $CLONE $LABEL" -- incus exec --project "$PROJECT" "$CLONE" -- runuser -u agent -- bash -lc 'cd /srv/workspace && exec "$@"' fanout "$@")
  x=(ssh -o BatchMode=yes "$(fanout_lan_route "$HOST")" "bash -c $(printf '%q' "$inner")")
  [ "$HOST" != "$local_host" ] || x=(bash -c "$inner")
fi
say "proof $LABEL in $HOST:$CLONE at ${head:0:12}, runtime $runtime: $*"
started=$SECONDS
set +e
"${x[@]}" </dev/null 2>&1 | tee "$log"
rc=${PIPESTATUS[0]}
set -e
python3 -c 'import json,sys; r=dict(zip(["clone","host","label","head","runtime","command","exit","seconds","log"], sys.argv[2:])); r["attestation"]=json.loads(sys.argv[1]); print(json.dumps(r, indent=2))' \
  "$ATTESTATION" "$CLONE" "$HOST" "$LABEL" "$head" "$runtime" "$*" "$rc" "$((SECONDS - started))" "$log" >"${log%.log}.json"
say "exit $rc in $((SECONDS - started))s; record ${log%.log}.json"
exit "$rc"
