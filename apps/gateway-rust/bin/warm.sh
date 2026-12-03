#!/usr/bin/env bash
# Warm edit loop timings for the laravel-rust app: each command primed on the same target dir, then timed after
# appending a harmless comment to src/main.rs. The file is restored byte-for-byte on exit and its checksum verified.
set -uo pipefail
cd "$(dirname "$0")/.."
. "$HOME/.cargo/env"
F=src/main.rs
SNAP=$(mktemp /tmp/spike/main.rs.XXXXXX); cp -p "$F" "$SNAP"; SUM=$(sha256sum <"$F")
restore() { cp -p "$SNAP" "$F"; [[ $(sha256sum <"$F") == "$SUM" ]] && echo "restored $F (checksum ok)" || echo "RESTORE FAILED"; rm -f "$SNAP"; }
trap restore EXIT
n=0
timed() { # label cargo-args...
    local label=$1; shift
    cargo "$@" >/tmp/spike/lr-warm-prime.log 2>&1 || { echo "$label: prime failed"; return; }
    n=$((n + 1)); printf '\n// warm-loop edit %d\n' "$n" >>"$F"
    local s rc; s=$(date +%s%N)
    cargo "$@" >/tmp/spike/lr-warm-$n.log 2>&1; rc=$?
    local ms=$(( ($(date +%s%N) - s) / 1000000 ))
    if [[ $rc -eq 0 ]]; then
        echo "$label: ${ms} ms $(grep -ho 'test result: ok. [0-9]* passed' /tmp/spike/lr-warm-$n.log | head -1) $(grep -c '^warning' /tmp/spike/lr-warm-$n.log) warnings"
    else
        echo "$label: FAILED rc=$rc"
    fi
}
timed "check (dev)" check
timed "clippy (dev)" clippy
timed "build (dev)" build
timed "build (release)" build --release
timed "test (dev)" test
