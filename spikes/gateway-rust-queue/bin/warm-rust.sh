#!/usr/bin/env bash
# Warm edit loop timings for the Rust worker: each command primed on the same target dir, then timed after appending
# a harmless comment to src/job.rs. The file is restored byte-for-byte on exit and its checksum verified.
set -uo pipefail
cd "$(dirname "$0")/.."
. "$HOME/.cargo/env"
SNAP=$(mktemp /tmp/spike/job.rs.XXXXXX); cp -p src/job.rs "$SNAP"; SUM=$(sha256sum <src/job.rs)
restore() { cp -p "$SNAP" src/job.rs; [[ $(sha256sum <src/job.rs) == "$SUM" ]] && echo "restored src/job.rs (checksum ok)" || echo "RESTORE FAILED"; rm -f "$SNAP"; }
trap restore EXIT
n=0
timed() { # label cargo-args...
    local label=$1; shift
    cargo "$@" >/tmp/spike/warm-prime.log 2>&1 || { echo "$label: prime failed"; return; }
    n=$((n + 1)); printf '\n// warm-loop edit %d\n' "$n" >>src/job.rs
    local s rc; s=$(date +%s%N)
    cargo "$@" >/tmp/spike/warm-$n.log 2>&1; rc=$?
    local ms=$(( ($(date +%s%N) - s) / 1000000 ))
    if [[ $rc -eq 0 ]]; then
        echo "$label: ${ms} ms $(grep -ho 'test result: ok. [0-9]* passed' /tmp/spike/warm-$n.log) $(grep -c '^warning' /tmp/spike/warm-$n.log) warnings"
    else
        echo "$label: FAILED rc=$rc"
    fi
}
timed "check (dev)" check
timed "clippy (dev)" clippy
timed "build (dev)" build
timed "build (release)" build --release
timed "test (dev)" test
