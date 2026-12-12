#!/usr/bin/env bash
# Run one command under the host's cargo semaphore (dev/fanout/fanout-slots.sh: at most 2 cargo builds or tests per host) and
# capacity guard: refuses with exit 11 on pause, waits for a slot, runs, frees the slot.
# Copied from the migration weekend's scripts/mig-slot-run.sh.
#
#   dev/fanout/fanout-slot-run.sh "<label>" -- <command> [args...]
#
# Exit: the command's, 11 paused, 2 usage.
set -euo pipefail
HERE=$(cd "$(dirname "$0")" && pwd)
[ $# -ge 3 ] && [ "$2" = -- ] || { echo "usage: $(basename "$0") <label> -- <command> [args...]" >&2; exit 2; }
label=$1; shift 2
# shellcheck source=dev/fanout/fanout-slots.sh
. "$HERE/fanout-slots.sh"
# shellcheck source=dev/fanout/fanout-common.sh
FANOUT_HOSTS_ONLY=1 . "$HERE/fanout-common.sh"
host=$(fanout_self)
[ -n "$host" ] || { echo "$(basename "$0"): this machine is not a fan-out host (beast, shark, sabre)" >&2; exit 2; }
mig_guard_or_refuse "$host"
mig_slot_acquire "$label"
trap mig_slot_release EXIT
mig_guard_or_refuse "$host"
echo "[cargo-slot] slot $MIG_SLOT of $MIG_CARGO_SLOTS on $host: $label" >&2
set +e
"$@"
rc=$?
set -e
exit "$rc"
