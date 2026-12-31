#!/usr/bin/env bash
# Run cargo under the host's shared cargo slots, so builds queue instead of overloading the host.
#
#   dev/cargo.sh test -p orbit-agent <filter>
#   dev/cargo.sh test --locked -p orbit-agent --bin orbit-agent -- --list
#   dev/cargo.sh test --locked -p orbit-hub --bin orbit-hub -- --list
#   dev/cargo.sh clippy -p orbit-agent --tests -- -D warnings
#   dev/cargo.sh run --locked -p orbit-hub-openapi -- --check
#   set -o pipefail; dev/cargo.sh test --locked -p orbit-agent <filter> 2>&1 | tee build.log
#
# Shared name filters across libraries and binary-only crates such as orbit-hub need --lib --bins.
#   dev/cargo.sh test --locked -p orbit-hub -p orbit-hub-core --lib --bins -- dashboard insights
# For different filters per package, Linux task instances include cargo-nextest.
#   dev/cargo.sh nextest run --locked --test-threads 4 -p orbit-hub -p orbit-ext-tasks -E '(package(orbit-hub) & test(insights)) | (package(orbit-ext-tasks) & test(deploy_tests))'
# Confirm each intended filter matched at least one test. Reuse the existing CARGO_TARGET_DIR
# to avoid a cold build, and run only one Cargo build at a time in this checkout.
#
# At most MIG_CARGO_SLOTS (default 3 on >=12-core hosts, else 2) cargo runs at once per host, shared with dev/fanout
# (dev/fanout/fanout-slots.sh). Each run uses CARGO_BUILD_JOBS (default cores / MIG_CARGO_SLOTS), so builds stay parallel
# without overloading the host. Every agent on Beast and Shark runs compiling cargo commands through this script.
#
# Disk & build speed hygiene:
#   - Refuses CARGO_TARGET_DIR inside a tmpfs /tmp (prevents RAM/swap exhaustion).
#   - Maps builds inside ~/orbit-builds/<task> to ~/cargo-target/<task> when CARGO_TARGET_DIR is unset.
#   - Enables sccache (if installed; in an Orbit Instance only with the node's cache, SCCACHE_WEBDAV_ENDPOINT),
#     CARGO_INCREMENTAL=0, and line-tables-only debuginfo for faster dev/test links.
#   - Runs dev/fanout/fanout-prune.sh --quiet before starting and refuses (exit 11) if free disk < 20 GiB. Below that
#     floor it first reclaims disposable, git-ignored build caches inside the repository (MIG_CARGO_WORKSPACE_ROOT,
#     default this checkout): target/hub-negative, target/conn-hub-api, target/conn-root, the release folders
#     (kept for a release build) and the debug/incremental folders (unused under CARGO_INCREMENTAL=0), stopping at
#     the floor. MIG_CARGO_WORKSPACE_PRUNE=0 turns this off. Every build holds a shared per-checkout lock
#     ($MIG_SLOT_DIR/workspace-<sha256 of the checkout>.lock) while cargo runs; pruning needs it exclusively and
#     skips the checkout while another build there holds it.
set -euo pipefail
here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)

# Resolve the login user's real home before sourcing slots so workers with an isolated temp HOME still share
# cargo slots, toolchain, registry, sccache binary/cache, and ~/orbit-builds -> ~/cargo-target mapping.
real_home="${HOME:-}"
if command -v getent >/dev/null 2>&1; then
  passwd_home=$(getent passwd "$(id -u)" 2>/dev/null | awk -F: 'NR==1 {print $6}' || true)
  [ -n "$passwd_home" ] && real_home="$passwd_home"
fi
export MIG_REAL_HOME="${MIG_REAL_HOME:-$real_home}"

# Refuse putting Rust target dirs on a RAM-backed tmpfs /tmp. This runs before the plain-cargo fallback below, so a
# Linux host without build slots keeps the guard; it uses only Bash 3.2 syntax, and where no /proc/mounts exists,
# such as macOS, it finds no tmpfs and lets the build run.
is_tmp_tmpfs() {
  local mounts="${MIG_PROC_MOUNTS:-/proc/mounts}"
  [ -r "$mounts" ] && awk '$2 == "/tmp" && $3 == "tmpfs" {found=1} END {exit !found}' "$mounts"
}
check_not_tmpfs() {
  case "${1:-}" in
    /tmp | /tmp/*)
      if is_tmp_tmpfs; then
        echo "dev/cargo.sh: refusing target dir '$1' because /tmp is a RAM-backed tmpfs; use ~/cargo-target/<task> instead" >&2
        exit 2
      fi
      ;;
  esac
}
check_not_tmpfs "${CARGO_TARGET_DIR:-}"
# Arguments after the first `--` belong to the program cargo runs, not to cargo, so the scan stops there.
prev=""
for arg in "$@"; do
  [ "$arg" = "--" ] && break
  if [ "$prev" = "--target-dir" ]; then
    check_not_tmpfs "$arg"
  elif [[ "$arg" == --target-dir=* ]]; then
    check_not_tmpfs "${arg#--target-dir=}"
  fi
  prev=$arg
done

# From the checkout root, resolve packages exclusive to contracts/ with that
# workspace's lockfile and pinned toolchain. Leave explicit workspace choices,
# mixed selections and packages already in Orbit's dependency graph alone.
selects_contracts_only() {
  case "${1:-}" in
    build | check | clippy | fmt | run | test | tree) ;;
    *) return 1 ;;
  esac
  local selected=0 package
  while [ "$#" -gt 0 ]; do
    case "$1" in
      --) break ;;
      --manifest-path | --manifest-path=* | --workspace | --all) return 1 ;;
      -p | --package) shift; package=${1:-} ;;
      --package=* | -p=*) package=${1#*=} ;;
      -p?*) package=${1#-p} ;;
      *) shift; continue ;;
    esac
    case "$package" in
      orbit-hub-openapi | orbit-target-notices | screen-transport) selected=1 ;;
      *) return 1 ;;
    esac
    shift
  done
  [ "$selected" = 1 ]
}
if [ "$PWD" = "${here%/dev}" ] && selects_contracts_only "$@"; then
  cd "$PWD/contracts"
fi

# Avoid SQLite's process-wide allocation counter lock. GCC looks for ld.mold, including
# in its own search directories, so prefer the pinned sibling when both share a bin folder.
# Scope mold to the native Linux GNU target when global RUSTFLAGS is unset so musl and other
# cross-target builds stay unaffected and raw cargo shares the exact same build fingerprint.
if [ "$(uname -s)" = Linux ]; then
  # Match Server's rust_checks. Elsewhere in Conn let Cargo apply conn/.cargo/config.toml.
  case "$PWD/" in
    "${here%/dev}/conn/apps/server/"*)
      for flag in -DSQLITE_WITHOUT_ZONEMALLOC -DSQLITE_DEFAULT_MEMSTATUS=0; do
        case " ${LIBSQLITE3_FLAGS:-} " in
          *" $flag "*) ;;
          *) export LIBSQLITE3_FLAGS="${LIBSQLITE3_FLAGS:+$LIBSQLITE3_FLAGS }$flag" ;;
        esac
      done
      ;;
    "${here%/dev}/conn/"*) ;;
    *)
      case " ${LIBSQLITE3_FLAGS:-} " in
        *" -DSQLITE_DEFAULT_MEMSTATUS=0 "*) ;;
        *) export LIBSQLITE3_FLAGS="${LIBSQLITE3_FLAGS:+$LIBSQLITE3_FLAGS }-DSQLITE_DEFAULT_MEMSTATUS=0" ;;
      esac
      ;;
  esac
  if mold=$(command -v mold) && ld_mold=$(command -v ld.mold); then
    mold_flags="-C link-arg=-fuse-ld=mold"
    if [ "${mold%/*}" = "${ld_mold%/*}" ]; then
      mold_flags+=" -C link-arg=-B${mold%/*}"
    fi
    if [ -n "${RUSTFLAGS:-}" ]; then
      case " $RUSTFLAGS " in
        *"-fuse-ld="*) ;;
        *) export RUSTFLAGS="$RUSTFLAGS $mold_flags" ;;
      esac
    else
      target_rustflags_var=""
      case "$(uname -m)" in
        x86_64) target_rustflags_var="CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS" ;;
        aarch64 | arm64) target_rustflags_var="CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_RUSTFLAGS" ;;
      esac
      if [ -n "$target_rustflags_var" ]; then
        existing="${!target_rustflags_var:-}"
        case " $existing " in
          *"-fuse-ld="*) ;;
          *) export "$target_rustflags_var=${existing:+$existing }$mold_flags" ;;
        esac
      else
        export RUSTFLAGS="$mold_flags"
      fi
    fi
  fi
fi

# The build slots need Linux, flock and bash 4.1 or later (`exec {fd}>>`). Elsewhere, such as macOS with bash 3.2,
# run plain cargo before sourcing them.
if [ "$(uname -s)" != Linux ] || ! command -v flock >/dev/null 2>&1 ||
  [ "$((BASH_VERSINFO[0] * 100 + BASH_VERSINFO[1]))" -lt 401 ]; then
  echo "dev/cargo.sh: no build slots here (needs Linux, flock and bash 4.1+); running plain cargo" >&2
  exec cargo "$@"
fi
# shellcheck source=dev/fanout/fanout-slots.sh
. "$here/fanout/fanout-slots.sh"

if [ -n "$real_home" ]; then
  [ -d "$real_home/.cargo" ] && export CARGO_HOME="${CARGO_HOME:-$real_home/.cargo}"
  [ -d "$real_home/.rustup" ] && export RUSTUP_HOME="${RUSTUP_HOME:-$real_home/.rustup}"
  if [ -d "$real_home/.cargo/bin" ]; then
    export PATH="$real_home/.cargo/bin:${PATH:-}"
  fi
fi

# Non-compiling commands like `cargo fmt` and `cargo metadata` need neither a build slot nor sccache.
case "${1:-}" in
  fmt | metadata)
    exec cargo "$@"
    ;;
esac

# When invoked inside ~/orbit-builds/<task> without an explicit target dir, route into ~/cargo-target/<task>.
if [ -z "${CARGO_TARGET_DIR:-}" ]; then
  for base_home in "${HOME:-}" "$real_home"; do
    [ -n "$base_home" ] || continue
    case "${PWD%/}" in
      "${base_home%/}/orbit-builds/"*)
        rel=${PWD#"${base_home%/}/orbit-builds/"}
        task=${rel%%/*}
        if [ -n "$task" ]; then
          export CARGO_TARGET_DIR="${MIG_CARGO_TARGET_ROOT:-$base_home/cargo-target}/$task"
          break
        fi
        ;;
    esac
  done
fi

export CARGO_INCREMENTAL="${CARGO_INCREMENTAL:-0}"
export CARGO_PROFILE_DEV_DEBUG="${CARGO_PROFILE_DEV_DEBUG:-line-tables-only}"
export CARGO_PROFILE_TEST_DEBUG="${CARGO_PROFILE_TEST_DEBUG:-line-tables-only}"
# An Orbit Instance holds /etc/orbit/instance and finds the runtime folder's sccache on its PATH. Without the node's cache
# (a node that serves none yet) a cache of its own would only fill the container's disk, so there it builds without one.
if [ -z "${RUSTC_WRAPPER:-}" ] &&
  { [ -n "${SCCACHE_WEBDAV_ENDPOINT:-}" ] || [ ! -e "${MIG_INSTANCE_FILE:-/etc/orbit/instance}" ]; }; then
  sccache_bin=$(command -v sccache 2>/dev/null || true)
  [ -n "$sccache_bin" ] || { [ -x "${HOME:-}/.local/bin/sccache" ] && sccache_bin="$HOME/.local/bin/sccache"; }
  [ -n "$sccache_bin" ] || { [ -x "${real_home:-}/.local/bin/sccache" ] && sccache_bin="$real_home/.local/bin/sccache"; }
  if [ -n "$sccache_bin" ]; then
    export RUSTC_WRAPPER="$sccache_bin"
    # The node's cache has its own folder and limit.
    if [ -z "${SCCACHE_WEBDAV_ENDPOINT:-}" ]; then
      export SCCACHE_DIR="${SCCACHE_DIR:-$real_home/.cache/sccache}"
      export SCCACHE_CACHE_SIZE="${SCCACHE_CACHE_SIZE:-30G}"
    fi
  fi
fi

# Opportunistically prune stale build targets on Linux build hosts before checking disk headroom.
if [ "$(uname -s)" = "Linux" ] && [ -x "$here/fanout/fanout-prune.sh" ]; then
  "$here/fanout/fanout-prune.sh" --quiet || true
fi

disk_avail_gb() {
  python3 -I -c 'import os, sys; st = os.statvfs(sys.argv[1]); print(int(st.f_bavail * st.f_frsize // (1024 ** 3)))' "$1" 2>/dev/null || echo ""
}

# Below the disk floor, delete the repository's disposable Cargo build caches, most disposable first, until the floor
# is met again: fanout-prune.sh only looks outside the checkout. Arguments: the folder to measure, the floor in GiB and
# this run's cargo arguments. Best effort; it never fails the run.
reclaim_workspace_caches() {
  local check_path=$1 floor=$2 release_build=0 value_of="" subcommand="" arg
  shift 2
  # Target folders this build names: they are never pruned. Arguments after the first `--` belong to the program.
  local -a target_dirs=()
  [ -n "${CARGO_TARGET_DIR:-}" ] && target_dirs+=("$CARGO_TARGET_DIR")
  [ -n "${CARGO_BUILD_TARGET_DIR:-}" ] && target_dirs+=("$CARGO_BUILD_TARGET_DIR")
  # A release build keeps release/: --release, a release or release-* profile, or the bench profile (`cargo bench`
  # or --profile bench), which writes into release/. The subcommand is the first word that is neither a +toolchain,
  # an option nor an option's value.
  for arg in "$@"; do
    [ "$arg" = "--" ] && break
    if [ -n "$value_of" ]; then
      case "$value_of" in
        --target-dir) target_dirs+=("$arg") ;;
        --profile) case "$arg" in release | release-* | bench) release_build=1 ;; esac ;;
      esac
      value_of=""
      continue
    fi
    case "$arg" in
      --target-dir | --profile | --color | --config | -C | -Z | --manifest-path | --lockfile-path | --explain | \
        -p | --package | --exclude | --bin | --example | --test | --bench | -F | --features | --target | -j | \
        --jobs | --message-format)
        value_of=$arg ;;
      --target-dir=*) target_dirs+=("${arg#--target-dir=}") ;;
      --profile=release | --profile=release-* | --profile=bench | -r | --release) release_build=1 ;;
      +* | -*) ;;
      *) [ -n "$subcommand" ] || subcommand=$arg ;;
    esac
  done
  [ "$subcommand" = bench ] && release_build=1
  python3 -I - "$workspace_root" "$check_path" "$floor" "$release_build" "$PWD" \
    ${target_dirs[@]+"${target_dirs[@]}"} <<'PY' || true
import os
import shutil
import subprocess
import sys

root, check_path, floor, release_build, cwd, *targets = sys.argv[1:]
floor = int(floor)
if not os.path.isabs(root):
    sys.exit(0)
TARGETS = ("target", "conn/apps/server/target", "conn/target", "contracts/target")
candidates = ["target/hub-negative", "target/conn-hub-api", "target/conn-root"]
if release_build != "1":
    candidates += [t + "/release" for t in TARGETS]
candidates += [t + "/debug/incremental" for t in TARGETS]


def avail_gb():
    try:
        st = os.statvfs(check_path)
    except OSError:
        return None
    return st.f_bavail * st.f_frsize // 1024 ** 3


def within(child, parent):
    """`child` is `parent` or below it (both real paths)."""
    return child == parent or child.startswith(parent.rstrip("/") + "/")


def live_paths():
    """Real paths of every readable process's cwd and open files, as fanout-prune.sh's safety rule reads them."""
    paths = set()
    for pid in os.listdir("/proc") if os.path.isdir("/proc") else ():
        if not pid.isdigit():
            continue
        try:
            paths.add(os.path.realpath(os.readlink(f"/proc/{pid}/cwd")))
        except OSError:
            pass
        try:
            fds = os.listdir(f"/proc/{pid}/fd")
        except OSError:
            continue
        for fd in fds:
            try:
                target = os.readlink(f"/proc/{pid}/fd/{fd}")
            except OSError:
                continue
            if target.startswith("/"):
                paths.add(os.path.realpath(target))
    return paths


GIT_ENV = {k: v for k, v in os.environ.items() if not k.startswith("GIT_")}


def git_disposable(real_root, rel):
    """Git ignores `rel` and tracks nothing under it. Any doubt (no git, not a repository) keeps it."""
    try:
        tracked = subprocess.run(["git", "-C", real_root, "ls-files", "-z", "--", rel],
                                 capture_output=True, env=GIT_ENV, timeout=60)
        if tracked.returncode != 0 or tracked.stdout:
            return False
        ignored = subprocess.run(["git", "-C", real_root, "check-ignore", "-q", "--", rel],
                                 capture_output=True, env=GIT_ENV, timeout=60)
        return ignored.returncode == 0
    except (OSError, subprocess.SubprocessError):
        return False


real_root = os.path.realpath(root)
real_cwd = os.path.realpath(cwd)
real_targets = [os.path.realpath(t) for t in targets if t]
try:
    check_dev = os.stat(check_path).st_dev
except OSError:
    sys.exit(0)
pruned = []
for rel in candidates:
    free = avail_gb()
    if free is None or free >= floor:
        break
    path = os.path.join(real_root, rel)
    try:
        # No symlink anywhere on the way: the path must already be its own real path, strictly inside the root.
        if os.path.islink(path) or not os.path.isdir(path) or os.path.realpath(path) != path:
            continue
        if not path.startswith(real_root.rstrip("/") + "/"):
            continue
        # Never the folder this build runs in or a folder above it, nor a target folder this build names.
        if within(real_cwd, path) or any(within(t, path) or within(path, t) for t in real_targets):
            continue
        # Deleting on another filesystem frees nothing where the build writes.
        if os.stat(path).st_dev != check_dev:
            continue
        if not git_disposable(real_root, rel):
            continue
        # Read again before every deletion: a process may have started in the folder since the last one.
        if any(within(p, path) for p in live_paths()):
            continue
        shutil.rmtree(path, ignore_errors=True)
    except OSError:
        continue
    pruned.append(rel if not os.path.lexists(path) else rel + " (partly)")
if pruned:
    free = avail_gb()
    print(f"dev/cargo.sh: below the {floor}G disk floor, pruned disposable build caches in {real_root}: "
          f"{', '.join(pruned)}; now {'?' if free is None else free}G free on {check_path}", file=sys.stderr)
PY
}

# The checkout this script belongs to (or MIG_CARGO_WORKSPACE_ROOT) and its lock, kept outside the checkout. Builds hold
# it shared while cargo runs; pruning the checkout's caches takes it exclusively, without waiting.
workspace_root=$(cd "${MIG_CARGO_WORKSPACE_ROOT:-$here/..}" 2>/dev/null && pwd -P || true)
workspace_lock=""
if [ -n "$workspace_root" ] && mkdir -p "$MIG_SLOT_DIR" 2>/dev/null; then
  workspace_lock="$MIG_SLOT_DIR/workspace-$(printf '%s' "$workspace_root" | sha256sum | cut -c1-64).lock"
fi

# Refuse starting a build if the target filesystem is critically low on disk space.
disk_floor_gb="${MIG_CARGO_MIN_DISK_GB:-20}"
if [ "$disk_floor_gb" -gt 0 ] 2>/dev/null && command -v python3 >/dev/null 2>&1; then
  check_path="${CARGO_TARGET_DIR:-$PWD}"
  while [ ! -e "$check_path" ] && [ "$check_path" != "/" ]; do
    check_path=$(dirname "$check_path")
  done
  avail_gb=$(disk_avail_gb "$check_path")
  if [ -n "$avail_gb" ] && [ "$avail_gb" -lt "$disk_floor_gb" ] && [ "${MIG_CARGO_WORKSPACE_PRUNE:-1}" != 0 ]; then
    if [ -n "$workspace_lock" ]; then
      # A subshell: a lock file that cannot be opened skips pruning instead of ending the run.
      (
        if flock -n -x 9; then
          reclaim_workspace_caches "$check_path" "$disk_floor_gb" "$@"
        else
          echo "dev/cargo.sh: another build in $workspace_root is running; not pruning its build caches" >&2
        fi
      ) 9>>"$workspace_lock" || true
    fi
    avail_gb=$(disk_avail_gb "$check_path")
  fi
  if [ -n "$avail_gb" ] && [ "$avail_gb" -lt "$disk_floor_gb" ]; then
    echo "dev/cargo.sh: refusing build — only ${avail_gb}G free on $check_path (floor ${disk_floor_gb}G); run dev/fanout/fanout-prune.sh" >&2
    exit 11
  fi
fi

cores=$(nproc 2>/dev/null || sysctl -n hw.ncpu)
export CARGO_BUILD_JOBS="${CARGO_BUILD_JOBS:-$(( cores / MIG_CARGO_SLOTS > 0 ? cores / MIG_CARGO_SLOTS : 1 ))}"
mig_slot_acquire "cargo $* ($(basename "$PWD"))"
workspace_lock_fd=""
if [ -n "$workspace_lock" ] && { exec {workspace_lock_fd}>>"$workspace_lock"; } 2>/dev/null; then
  flock -s "$workspace_lock_fd" || true
fi
status=0
if [ -n "$workspace_lock_fd" ]; then
  # Cargo does not inherit the lock: a daemon it starts (sccache's server) must not hold it after the build.
  cargo "$@" {workspace_lock_fd}>&- || status=$?
  exec {workspace_lock_fd}>&-
else
  cargo "$@" || status=$?
fi
mig_slot_release
exit "$status"
