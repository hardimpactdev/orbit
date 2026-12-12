# shellcheck shell=bash
# Copied from the migration weekend's scripts/mig-slots.sh. The slot folder is the weekend's, so fan-out and migration builds share
# the host's 2 cargo slots.
# The per-host cargo semaphore: at most MIG_CARGO_SLOTS (default 3 on >=12-core hosts, else 2) cargo builds or tests
# at once on a host, as flock slots in $MIG_SLOT_DIR (default /var/lib/orbit-migration/cargo-slots, else
# ~/.cache/mig-cargo-slots). Sourced by dev/cargo.sh, dev/fanout/fanout-build.sh and dev/fanout/fanout-common.sh
# (the runtime build). A slot is held by an open file descriptor: it goes when the holder exits, however it exits.
#
#   mig_slot_acquire <label>   waits for a free slot (printing who holds them), sets MIG_SLOT_FD and MIG_SLOT
#   mig_slot_release           closes it
#   mig_guard_or_refuse <host> exits 11 with the guard's reason when dev/fanout/fanout-guard.sh says pause

if [ -z "${MIG_CARGO_SLOTS:-}" ]; then
  _mig_cores=$(nproc 2>/dev/null || sysctl -n hw.ncpu 2>/dev/null || echo 4)
  if [ "$_mig_cores" -ge 12 ] 2>/dev/null; then MIG_CARGO_SLOTS=3; else MIG_CARGO_SLOTS=2; fi
  unset _mig_cores
fi
if [ -z "${MIG_SLOT_DIR:-}" ]; then
  _mig_slot_home="${MIG_REAL_HOME:-${HOME:-}}"
  if [ -d /var/lib/orbit-migration ] && [ -w /var/lib/orbit-migration ]; then MIG_SLOT_DIR=/var/lib/orbit-migration/cargo-slots
  else MIG_SLOT_DIR="$_mig_slot_home/.cache/mig-cargo-slots"; fi
  unset _mig_slot_home
fi
# Sourcing again (the fixture check inside a held release build) must keep the held slot, or the holder waits for a second
# slot while holding the first: two such holders deadlock the host's two slots.
MIG_SLOT_FD="${MIG_SLOT_FD:-}"
MIG_SLOT="${MIG_SLOT:-}"
MIG_SLOT_DEPTH="${MIG_SLOT_DEPTH:-0}"
MIG_SLOTS_HERE=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)

mig_slot_holders() {
  local i
  for ((i = 1; i <= MIG_CARGO_SLOTS; i++)); do
    [ -s "$MIG_SLOT_DIR/slot-$i" ] && printf '  slot %d: %s\n' "$i" "$(head -1 "$MIG_SLOT_DIR/slot-$i")"
  done
  return 0
}

# Re-entrant: a holder that asks again (nested_rust_install, then its fixture check) keeps its one slot; it goes at the
# outermost release.
mig_slot_acquire() { # mig_slot_acquire <label>
  local label=$1 i fd waited=0 started=$SECONDS
  if [ -n "$MIG_SLOT_FD" ]; then MIG_SLOT_DEPTH=$((MIG_SLOT_DEPTH + 1)); return 0; fi
  mkdir -p "$MIG_SLOT_DIR"
  while :; do
    for ((i = 1; i <= MIG_CARGO_SLOTS; i++)); do
      exec {fd}>>"$MIG_SLOT_DIR/slot-$i"
      if flock -n "$fd"; then
        MIG_SLOT_FD=$fd MIG_SLOT=$i MIG_SLOT_DEPTH=1
        printf '%s pid %s since %s\n' "$label" "$$" "$(date -u +%Y-%m-%dT%H:%M:%SZ)" >"$MIG_SLOT_DIR/slot-$i"
        [ "$waited" = 0 ] || echo "[cargo-slot] got slot $i after $((SECONDS - started))s" >&2
        return 0
      fi
      exec {fd}>&-
    done
    if [ "$waited" = 0 ]; then
      echo "[cargo-slot] all $MIG_CARGO_SLOTS cargo slots on $(hostname -s 2>/dev/null || hostname) are busy; waiting:" >&2
      mig_slot_holders >&2
    fi
    waited=1
    sleep 5
  done
}

mig_slot_release() {
  [ -n "$MIG_SLOT_FD" ] || return 0
  MIG_SLOT_DEPTH=$((MIG_SLOT_DEPTH - 1))
  [ "$MIG_SLOT_DEPTH" -le 0 ] || return 0
  : >"$MIG_SLOT_DIR/slot-$MIG_SLOT"
  exec {MIG_SLOT_FD}>&-
  MIG_SLOT_FD="" MIG_SLOT=""
}

mig_guard_or_refuse() { # mig_guard_or_refuse <host>
  local out rc started=$SECONDS reported=0
  [ "${MIG_GUARD:-1}" = 0 ] && return 0
  while :; do
    rc=0
    out=$("$MIG_SLOTS_HERE/fanout-guard.sh" "$1" 2>&1) || rc=$?
    case "$rc" in
      0) echo "[guard] $out" >&2; return 0 ;;
      1)
        if [ "${MIG_WAIT_GUARD:-0}" != 1 ] || ((SECONDS - started >= 1800)); then
          echo "REFUSED: $out" >&2
          echo "No build starts while the host is paused. Wait until dev/fanout/fanout-guard.sh $1 says ok." >&2
          exit 11
        fi
        if [ "$reported" = 0 ]; then
          echo "[guard] $out; waiting up to 30 minutes" >&2
          reported=1
        fi
        sleep 30
        ;;
      *) echo "REFUSED: the guard cannot read $1: $out" >&2; exit 2 ;;
    esac
  done
}

# Waiting for admission never holds a cargo slot. If load changes while waiting for a slot, release it and wait again.
mig_slot_acquire_guarded() { # mig_slot_acquire_guarded <host> <label>
  local host=$1 label=$2
  while :; do
    mig_guard_or_refuse "$host"
    mig_slot_acquire "$label"
    if [ "${MIG_GUARD:-1}" = 0 ] || "$MIG_SLOTS_HERE/fanout-guard.sh" "$host" >/dev/null 2>&1; then return 0; fi
    mig_slot_release
  done
}
