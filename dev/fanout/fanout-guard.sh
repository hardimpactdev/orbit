#!/usr/bin/env bash
# The capacity guard of a migration host (Recall migration-host-capacity-rules-v4; the clone cap itself is enforced by omega-clone.sh create): prints `ok` or `pause` with the reason.
# Copied from orbit-omega-panel-old scripts/migration-guard.sh (the migration weekend), logic unchanged. The round baseline
# (~/.migration-round-baseline.json) is the weekend's: one guard per host for both tool sets.
#
#   dev/fanout/fanout-guard.sh shark              # ok shark: ...   or   pause shark: <reasons>
#   dev/fanout/fanout-guard.sh --baseline shark   # record the round's swap baseline now
#
# A proof pauses when any of these holds on the host:
#   - available memory below the host floor: Beast 30 GB, Shark 12 GB, Sabre 4 GB (MIGRATION_GUARD_FLOOR_GB overrides);
#   - swap use grown by more than 2 GB since the round's baseline (MIGRATION_GUARD_SWAP_GROWTH_GB);
#   - the 5-minute load above 2x the core count (MIGRATION_GUARD_LOAD_FACTOR);
#   - free disk on $HOME below the host floor: Beast 40 GB, Shark 40 GB, Sabre 10 GB (MIGRATION_GUARD_DISK_FLOOR_GB, 0 disables);
#   - /tmp tmpfs usage above 60% (MIGRATION_GUARD_TMP_MAX_PCT, 0 disables).
# GB here is GiB, as `free -g` shows. The baseline lives on the host at ~/.migration-round-baseline.json; the first check
# without one records it. The host is read over ssh, or directly when it is this machine.
#
# Exit codes: 0 ok, 1 pause, 2 unreachable or a usage error. dev/fanout/fanout-proof.sh, fanout-build.sh and omega-clone.sh refuse on pause.

set -euo pipefail
PROG=$(basename "$0")

usage() { sed -n '2,19p' "$0" | sed 's/^# \{0,1\}//'; }
die() { echo "$PROG: $*" >&2; exit 2; }
HERE=$(cd "$(dirname "$0")" && pwd)
# shellcheck source=dev/fanout/fanout-common.sh
FANOUT_HOSTS_ONLY=1 . "$HERE/fanout-common.sh"

# shellcheck disable=SC2016
GUARD_PY='
import datetime, json, os, sys
host, mode, floor, growth, factor = sys.argv[1], sys.argv[2], sys.argv[3], float(sys.argv[4]), float(sys.argv[5])
proc = sys.argv[6] if len(sys.argv) > 6 and sys.argv[6] else "/proc"   # a test reads a fake /proc
disk_floor_arg = sys.argv[8] if len(sys.argv) > 8 else ""
tmp_max_pct = float(sys.argv[9]) if len(sys.argv) > 9 and sys.argv[9] else 60.0
disk_avail_override = sys.argv[10] if len(sys.argv) > 10 else ""
tmp_pct_override = sys.argv[11] if len(sys.argv) > 11 else ""
floors = {"beast": 30.0, "shark": 12.0, "sabre": 4.0}
disk_floors = {"beast": 40.0, "shark": 40.0, "sabre": 10.0}
if floor:
    floor = float(floor)
elif host in floors:
    floor = floors[host]
else:
    print("pause " + host + ": no memory floor for this host; set MIGRATION_GUARD_FLOOR_GB"); sys.exit(1)
disk_floor = float(disk_floor_arg) if disk_floor_arg != "" else disk_floors.get(host, 20.0)
m = {}
for line in open(proc + "/meminfo"):
    k, v = line.split(":", 1)
    m[k] = int(v.split()[0]) * 1024
G = 2 ** 30
avail = m["MemAvailable"] / G
swap = (m["SwapTotal"] - m["SwapFree"]) / G
load5 = float(open(proc + "/loadavg").read().split()[1])
cores = int(sys.argv[7]) if len(sys.argv) > 7 and sys.argv[7] else len(os.sched_getaffinity(0)) if hasattr(os, "sched_getaffinity") else os.cpu_count()
if disk_avail_override != "":
    disk_avail = float(disk_avail_override)
else:
    st = os.statvfs(os.path.expanduser("~"))
    disk_avail = (st.f_bavail * st.f_frsize) / G
tmp_pct = None
if tmp_pct_override != "":
    tmp_pct = float(tmp_pct_override)
else:
    mounts_path = proc + "/mounts"
    if os.path.exists(mounts_path):
        try:
            for line in open(mounts_path):
                parts = line.split()
                if len(parts) >= 3 and parts[1] == "/tmp" and parts[2] == "tmpfs":
                    tst = os.statvfs("/tmp")
                    if tst.f_blocks > 0:
                        tmp_pct = (tst.f_blocks - tst.f_bavail) * 100.0 / tst.f_blocks
                    break
        except OSError:
            pass
path = os.path.expanduser("~/.migration-round-baseline.json")
now = datetime.datetime.now(datetime.timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")
base, note = None, ""
if mode != "baseline":
    try:
        base = json.load(open(path))
    except (OSError, ValueError):
        base = None
if base is None:
    base = {"swap_used_gb": round(swap, 2), "recorded": now}
    tmp = path + ".next"
    json.dump(base, open(tmp, "w")); os.replace(tmp, path)
    note = "; swap baseline recorded now"
grown = swap - float(base["swap_used_gb"])
reasons = []
if avail < floor:
    reasons.append("available memory %.1fG below the %gG floor" % (avail, floor))
if grown > growth:
    reasons.append("swap grew %.1fG since the baseline of %s (limit %gG)" % (grown, base["recorded"], growth))
if load5 > factor * cores:
    reasons.append("5-minute load %.1f above %g x %d cores" % (load5, factor, cores))
if disk_floor > 0 and disk_avail < disk_floor:
    reasons.append("free disk %.1fG below the %gG floor" % (disk_avail, disk_floor))
if tmp_pct is not None and tmp_max_pct > 0 and tmp_pct > tmp_max_pct:
    reasons.append("/tmp tmpfs %.0f%% full (limit %g%%)" % (tmp_pct, tmp_max_pct))
facts = "avail %.1fG (floor %gG), swap %.1fG (%+.1fG since %s, limit +%gG), load5 %.1f (limit %g), disk %.1fG free (floor %gG)" % (
    avail, floor, swap, grown, base["recorded"], growth, load5, factor * cores, disk_avail, disk_floor)
if tmp_pct is not None:
    facts += ", /tmp %.0f%% (limit %g%%)" % (tmp_pct, tmp_max_pct)
if reasons:
    print("pause " + host + ": " + "; ".join(reasons) + " [" + facts + "]")
    sys.exit(1)
print("ok " + host + ": " + facts + note)
'

MODE=check
HOST=""
while [ $# -gt 0 ]; do
  case "$1" in
    -h | --help) usage; exit 0 ;;
    --baseline) MODE=baseline ;;
    -*) die "unknown option $1 (see --help)" ;;
    *) [ -z "$HOST" ] || die "one host at a time"; HOST=$1 ;;
  esac
  shift
done
[ -n "$HOST" ] || { usage >&2; exit 2; }
[[ "$HOST" =~ ^[A-Za-z0-9][A-Za-z0-9.-]*$ ]] || die "bad host '$HOST'"

args=("$HOST" "$MODE" "${MIGRATION_GUARD_FLOOR_GB:-}" "${MIGRATION_GUARD_SWAP_GROWTH_GB:-2}" "${MIGRATION_GUARD_LOAD_FACTOR:-2}" "${MIGRATION_GUARD_PROC:-}" "${MIGRATION_GUARD_CORES:-}" "${MIGRATION_GUARD_DISK_FLOOR_GB:-}" "${MIGRATION_GUARD_TMP_MAX_PCT:-60}" "${MIGRATION_GUARD_DISK_AVAIL_GB:-}" "${MIGRATION_GUARD_TMP_PCT:-}")
# The host's name (beast, shark, sabre) picks the floor; a remote host is read over ssh to its LAN address.
if [ "${MIGRATION_GUARD_LOCAL:-0}" = 1 ] || fanout_is_here "$HOST"; then
  exec python3 -I -c "$GUARD_PY" "${args[@]}"
fi
lan=$(fanout_lan_route "$HOST") || { printf 'pause %s: unreachable over the LAN\n' "$HOST"; exit 2; }
set +e
inner=$(printf '%q ' python3 -I -c "$GUARD_PY" "${args[@]}")
out=$(ssh -o BatchMode=yes -o ConnectTimeout=10 "$lan" "$(printf '%q ' bash -c "$inner")" 2>&1)
rc=$?
set -e
case "$rc" in
  0 | 1) printf '%s\n' "$out"; exit "$rc" ;;
  *) printf 'pause %s: unreachable (ssh exit %s: %s)\n' "$HOST" "$rc" "$(printf '%s' "$out" | tail -1)"; exit 2 ;;
esac
