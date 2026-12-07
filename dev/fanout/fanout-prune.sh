#!/usr/bin/env bash
# Prune stale Rust build artifacts on a build host (Shark / Beast) so disk and /tmp tmpfs cannot fill up.
#
#   dev/fanout/fanout-prune.sh              # prune stale targets and build mirrors under budget
#   dev/fanout/fanout-prune.sh --dry-run    # show what would be pruned without deleting
#   dev/fanout/fanout-prune.sh --quiet      # print only if something was pruned or failed
#
# What it cleans (never deletes active or recently modified build directories):
#   1. $MIG_CARGO_TARGET_ROOT/* (default ~/cargo-target/*):
#        - deletes unused entries older than --max-age-hours (default 6h),
#        - then evicts oldest unused entries (LRU) until total size <= --max-target-gb (default 60G).
#   2. $MIG_OMEGA_BUILDS_ROOT (default ~/omega-builds):
#        - deletes stale *-target and */target dirs older than --max-age-hours (or LRU to keep <= --max-builds-gb, default 20G),
#        - deletes stale synced build dirs older than --sync-age-hours (default 24h), never touching bin/.
#   3. $MIG_TMP_ROOT/*-target (default /tmp/*-target):
#        - deletes dead Cargo target directories owned by the current user on tmpfs /tmp.
#
# Safety:
#   - Holds a non-blocking flock so concurrent calls exit cleanly without racing.
#   - Skips any directory referenced by a running process's cwd or open fds (/proc/*/cwd, /proc/*/fd/*),
#     or named in an active cargo slot file, or touched within --min-age-min (default 30 min; 60 min if cargo/rustc runs).
#   - When free space on $HOME drops below MIG_PRUNE_EMERGENCY_FREE_GB (default 60G), stale targets older than
#     --min-age-min are eligible immediately (still respecting active-process and min-age guards).

set -euo pipefail
PROG=$(basename "$0")

usage() { sed -n '2,23p' "$0" | sed 's/^# \{0,1\}//'; }
die() { echo "$PROG: $*" >&2; exit 2; }

DRY_RUN=0
QUIET=0
MAX_TARGET_GB="${MIG_PRUNE_MAX_TARGET_GB:-60}"
MAX_BUILDS_GB="${MIG_PRUNE_MAX_BUILDS_GB:-20}"
MAX_AGE_HOURS="${MIG_PRUNE_MAX_AGE_HOURS:-6}"
SYNC_AGE_HOURS="${MIG_PRUNE_SYNC_AGE_HOURS:-24}"
MIN_AGE_MIN="${MIG_PRUNE_MIN_AGE_MIN:-30}"
EMERGENCY_FREE_GB="${MIG_PRUNE_EMERGENCY_FREE_GB:-60}"

while [ $# -gt 0 ]; do
  case "$1" in
    -h | --help) usage; exit 0 ;;
    --dry-run) DRY_RUN=1 ;;
    --quiet) QUIET=1 ;;
    --max-target-gb) MAX_TARGET_GB=$2; shift ;;
    --max-builds-gb) MAX_BUILDS_GB=$2; shift ;;
    --max-age-hours) MAX_AGE_HOURS=$2; shift ;;
    --sync-age-hours) SYNC_AGE_HOURS=$2; shift ;;
    --min-age-min) MIN_AGE_MIN=$2; shift ;;
    --emergency-free-gb) EMERGENCY_FREE_GB=$2; shift ;;
    *) die "unknown option $1 (see --help)" ;;
  esac
  shift
done

LOCK_FILE="${MIG_PRUNE_LOCK:-$HOME/.cache/fanout-prune.lock}"
mkdir -p "$(dirname "$LOCK_FILE")" 2>/dev/null || true

exec python3 -I - \
  "$DRY_RUN" "$QUIET" "$MAX_TARGET_GB" "$MAX_BUILDS_GB" "$MAX_AGE_HOURS" "$SYNC_AGE_HOURS" "$MIN_AGE_MIN" "$EMERGENCY_FREE_GB" "$LOCK_FILE" \
  "${MIG_CARGO_TARGET_ROOT:-$HOME/cargo-target}" \
  "${MIG_OMEGA_BUILDS_ROOT:-$HOME/omega-builds}" \
  "${MIG_TMP_ROOT:-/tmp}" \
  "${MIG_SLOT_DIR:-}" <<'PY'
import fcntl
import os
import shutil
import sys
import time

(
    dry_run_s,
    quiet_s,
    max_target_gb_s,
    max_builds_gb_s,
    max_age_h_s,
    sync_age_h_s,
    min_age_m_s,
    emergency_gb_s,
    lock_file,
    target_root,
    builds_root,
    tmp_root,
    slot_dir,
) = sys.argv[1:14]

dry_run = dry_run_s == "1"
quiet = quiet_s == "1"
G = 1024 ** 3
max_target_bytes = int(float(max_target_gb_s) * G)
max_builds_bytes = int(float(max_builds_gb_s) * G)
max_age_sec = float(max_age_h_s) * 3600.0
sync_age_sec = float(sync_age_h_s) * 3600.0
min_age_sec = float(min_age_m_s) * 60.0
emergency_free_bytes = float(emergency_gb_s) * G

# Acquire non-blocking lock so concurrent prune invocations do not collide.
lf = open(lock_file, "a+")
try:
    fcntl.flock(lf.fileno(), fcntl.LOCK_EX | fcntl.LOCK_NB)
except BlockingIOError:
    sys.exit(0)

now = time.time()
uid = os.getuid()


def collect_active_info():
    """Return (active_paths_set, active_slot_text, cargo_running)."""
    active_paths = set()
    cargo_running = False
    if os.path.isdir("/proc"):
        for pid in os.listdir("/proc"):
            if not pid.isdigit():
                continue
            pdir = "/proc/" + pid
            try:
                if os.stat(pdir).st_uid != uid:
                    continue
                comm = open(pdir + "/comm", "r", errors="ignore").read().strip()
                if comm in ("cargo", "rustc", "rustdoc", "clippy-driver"):
                    cargo_running = True
                for sub in ("cwd",):
                    try:
                        active_paths.add(os.path.realpath(pdir + "/" + sub))
                    except OSError:
                        pass
                fddir = pdir + "/fd"
                try:
                    for fd in os.listdir(fddir):
                        try:
                            target = os.readlink(fddir + "/" + fd)
                            if target.startswith("/"):
                                active_paths.add(os.path.realpath(target))
                        except OSError:
                            pass
                except OSError:
                    pass
            except OSError:
                continue

    slot_texts = []
    candidate_slot_dirs = [d for d in (slot_dir, "/var/lib/orbit-migration/cargo-slots", os.path.expanduser("~/.cache/mig-cargo-slots")) if d]
    for sdir in candidate_slot_dirs:
        if not os.path.isdir(sdir):
            continue
        try:
            for name in os.listdir(sdir):
                if not name.startswith("slot-"):
                    continue
                sp = os.path.join(sdir, name)
                try:
                    with open(sp, "r", errors="ignore") as f:
                        # Only trust slot contents if the slot lock is actually held.
                        try:
                            fcntl.flock(f.fileno(), fcntl.LOCK_EX | fcntl.LOCK_NB)
                            fcntl.flock(f.fileno(), fcntl.LOCK_UN)
                        except BlockingIOError:
                            txt = f.read().strip()
                            if txt:
                                slot_texts.append(txt)
                except OSError:
                    pass
        except OSError:
            pass
    return active_paths, "\n".join(slot_texts), cargo_running


active_paths, active_slot_text, cargo_running = collect_active_info()
if cargo_running and min_age_sec < 3600.0:
    min_age_sec = 3600.0


def is_in_use(path):
    rp = os.path.realpath(path)
    prefix = rp.rstrip("/") + "/"
    for ap in active_paths:
        if ap == rp or ap.startswith(prefix):
            return True
    base = os.path.basename(rp)
    if base and active_slot_text:
        if rp in active_slot_text or f"({base})" in active_slot_text or f"/{base}" in active_slot_text:
            return True
    return False


def recent_mtime(path):
    """Latest mtime of path and its immediate + profile subdirs (fast heuristic)."""
    best = 0.0
    try:
        best = max(best, os.lstat(path).st_mtime)
    except OSError:
        return best
    try:
        for entry in os.scandir(path):
            try:
                best = max(best, entry.stat(follow_symlinks=False).st_mtime)
            except OSError:
                continue
            if entry.is_dir(follow_symlinks=False) and entry.name in ("debug", "release", "tmp", "target", "x86_64-unknown-linux-musl"):
                try:
                    for sub in os.scandir(entry.path):
                        try:
                            best = max(best, sub.stat(follow_symlinks=False).st_mtime)
                        except OSError:
                            continue
                except OSError:
                    pass
    except OSError:
        pass
    return best


def dir_size_bytes(path):
    total = 0
    stack = [path]
    while stack:
        cur = stack.pop()
        try:
            with os.scandir(cur) as it:
                for entry in it:
                    try:
                        st = entry.stat(follow_symlinks=False)
                        if entry.is_dir(follow_symlinks=False):
                            stack.append(entry.path)
                        else:
                            total += st.st_blocks * 512
                    except OSError:
                        pass
        except OSError:
            pass
    return total


def looks_like_cargo_target(path):
    markers = ("debug", "release", "CACHEDIR.TAG", ".rustc_info.json", "x86_64-unknown-linux-musl", "x86_64-unknown-linux-gnu")
    try:
        entries = os.listdir(path)
    except OSError:
        return False
    if not entries:
        return True
    return any(m in entries for m in markers)


def home_free_bytes():
    st = os.statvfs(os.path.expanduser("~"))
    return st.f_bavail * st.f_frsize


emergency = emergency_free_bytes > 0 and home_free_bytes() < emergency_free_bytes
effective_max_age = min_age_sec if emergency else max(max_age_sec, min_age_sec)

pruned = []
freed_bytes = 0


def remove_entry(path, reason, size_hint=None):
    global freed_bytes
    sz = size_hint if size_hint is not None else dir_size_bytes(path)
    if dry_run:
        pruned.append((path, sz, reason))
        freed_bytes += sz
        return True
    try:
        shutil.rmtree(path)
        pruned.append((path, sz, reason))
        freed_bytes += sz
        return True
    except OSError as e:
        print(f"[fanout-prune] failed to remove {path}: {e}", file=sys.stderr)
        return False


# 1. Prune /tmp/*-target (owned by current user, verified to look like a Cargo target dir)
if os.path.isdir(tmp_root):
    try:
        for entry in os.scandir(tmp_root):
            if not entry.name.endswith("-target") or not entry.is_dir(follow_symlinks=False):
                continue
            try:
                st = entry.stat(follow_symlinks=False)
            except OSError:
                continue
            if st.st_uid != uid:
                continue
            if not looks_like_cargo_target(entry.path):
                continue
            age = now - recent_mtime(entry.path)
            if age < min_age_sec or is_in_use(entry.path):
                continue
            remove_entry(entry.path, "tmpfs target")
    except OSError:
        pass


# 2. Prune ~/cargo-target/* by age, then LRU to stay within max_target_bytes
if os.path.isdir(target_root):
    survivors = []
    try:
        for entry in os.scandir(target_root):
            if not entry.is_dir(follow_symlinks=False):
                continue
            mt = recent_mtime(entry.path)
            age = now - mt
            in_use = age < min_age_sec or is_in_use(entry.path)
            if not in_use and age >= effective_max_age:
                remove_entry(entry.path, f"target age {age/3600:.1f}h")
            else:
                survivors.append((mt, entry.path, in_use, dir_size_bytes(entry.path)))
    except OSError:
        pass
    total_target = sum(x[3] for x in survivors)
    if total_target > max_target_bytes:
        survivors.sort(key=lambda x: x[0])  # oldest first
        for mt, path, in_use, sz in survivors:
            if total_target <= max_target_bytes:
                break
            if in_use:
                continue
            if remove_entry(path, f"target budget >{max_target_gb_s}G", sz):
                total_target -= sz


# 3. Prune ~/omega-builds: targets first (age + budget), then stale synced checkouts
if os.path.isdir(builds_root):
    target_candidates = []
    try:
        for entry in os.scandir(builds_root):
            if entry.name == "bin":
                continue
            if not entry.is_dir(follow_symlinks=False):
                continue
            if entry.name.endswith("-target"):
                mt = recent_mtime(entry.path)
                age = now - mt
                in_use = age < min_age_sec or is_in_use(entry.path)
                if not in_use and age >= effective_max_age:
                    remove_entry(entry.path, f"omega-builds target age {age/3600:.1f}h")
                else:
                    target_candidates.append((mt, entry.path, in_use, dir_size_bytes(entry.path)))
                continue

            mirror_mt = recent_mtime(entry.path)
            mirror_in_use = (now - mirror_mt) < min_age_sec or is_in_use(entry.path)

            # Check embedded target/ inside synced checkout
            sub_target = os.path.join(entry.path, "target")
            if os.path.isdir(sub_target) and not os.path.islink(sub_target):
                mt = recent_mtime(sub_target)
                age = now - mt
                in_use = age < min_age_sec or is_in_use(sub_target) or is_in_use(entry.path)
                if not in_use and age >= effective_max_age:
                    remove_entry(sub_target, f"embedded target age {age/3600:.1f}h")
                else:
                    target_candidates.append((mt, sub_target, in_use, dir_size_bytes(sub_target)))

            # Check stale synced checkout itself
            mirror_age = now - mirror_mt
            if not mirror_in_use and mirror_age >= max(sync_age_sec, min_age_sec):
                remove_entry(entry.path, f"stale build mirror age {mirror_age/3600:.1f}h")
    except OSError:
        pass

    # Enforce budget on remaining omega-builds targets (no double counting)
    total_builds = 0
    try:
        for entry in os.scandir(builds_root):
            if entry.name == "bin" or not entry.is_dir(follow_symlinks=False):
                continue
            total_builds += dir_size_bytes(entry.path)
    except OSError:
        pass
    if total_builds > max_builds_bytes:
        target_candidates.sort(key=lambda x: x[0])
        for mt, path, in_use, sz in target_candidates:
            if total_builds <= max_builds_bytes:
                break
            if in_use or not os.path.exists(path):
                continue
            if remove_entry(path, f"omega-builds budget >{max_builds_gb_s}G", sz):
                total_builds -= sz


if pruned or not quiet:
    verb = "would prune" if dry_run else "pruned"
    free_gb = home_free_bytes() / G
    print(f"[fanout-prune] {verb} {len(pruned)} item(s), {freed_bytes / G:.2f}G (free disk: {free_gb:.1f}G)")
    for path, sz, reason in pruned:
        print(f"  {sz / G:6.2f}G  {path}  ({reason})")
PY
