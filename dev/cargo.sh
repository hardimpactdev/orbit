#!/usr/bin/env bash
# Run cargo under the host's shared cargo slots, so builds queue instead of overloading the host.
#
#   dev/cargo.sh test -p orbit-agent <filter>
#   dev/cargo.sh clippy -p orbit-agent --tests -- -D warnings
#
# At most MIG_CARGO_SLOTS (default 3 on >=12-core hosts, else 2) cargo runs at once per host, shared with dev/fanout
# (dev/fanout/fanout-slots.sh). Each run gets cores / MIG_CARGO_SLOTS jobs (CARGO_BUILD_JOBS), so builds stay parallel
# without overloading the host. Every agent on Beast and Shark runs compiling cargo commands through this script.
#
# Disk & build speed hygiene:
#   - Refuses CARGO_TARGET_DIR inside a tmpfs /tmp (prevents RAM/swap exhaustion).
#   - Maps builds inside ~/orbit-builds/<task> to ~/cargo-target/<task> when CARGO_TARGET_DIR is unset.
#   - Enables sccache (if installed), CARGO_INCREMENTAL=0, and line-tables-only debuginfo for faster dev/test links.
#   - Runs dev/fanout/fanout-prune.sh --quiet before starting and refuses if free disk < 20 GiB.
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
  [ "$arg" = "--" ] && [ "$prev" != "--target-dir" ] && break
  if [ "$prev" = "--target-dir" ]; then
    check_not_tmpfs "$arg"
  elif [[ "$arg" == --target-dir=* ]]; then
    check_not_tmpfs "${arg#--target-dir=}"
  fi
  prev=$arg
done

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
if [ -z "${RUSTC_WRAPPER:-}" ]; then
  sccache_bin=$(command -v sccache 2>/dev/null || true)
  [ -n "$sccache_bin" ] || { [ -x "${HOME:-}/.local/bin/sccache" ] && sccache_bin="$HOME/.local/bin/sccache"; }
  [ -n "$sccache_bin" ] || { [ -x "${real_home:-}/.local/bin/sccache" ] && sccache_bin="$real_home/.local/bin/sccache"; }
  if [ -n "$sccache_bin" ]; then
    export RUSTC_WRAPPER="$sccache_bin"
    export SCCACHE_DIR="${SCCACHE_DIR:-$real_home/.cache/sccache}"
    export SCCACHE_CACHE_SIZE="${SCCACHE_CACHE_SIZE:-30G}"
  fi
fi

# Opportunistically prune stale build targets on Linux build hosts before checking disk headroom.
if [ "$(uname -s)" = "Linux" ] && [ -x "$here/fanout/fanout-prune.sh" ]; then
  "$here/fanout/fanout-prune.sh" --quiet || true
fi

# Refuse starting a build if the target filesystem is critically low on disk space.
disk_floor_gb="${MIG_CARGO_MIN_DISK_GB:-20}"
if [ "$disk_floor_gb" -gt 0 ] 2>/dev/null && command -v python3 >/dev/null 2>&1; then
  check_path="${CARGO_TARGET_DIR:-$PWD}"
  while [ ! -e "$check_path" ] && [ "$check_path" != "/" ]; do
    check_path=$(dirname "$check_path")
  done
  avail_gb=$(python3 -I -c 'import os, sys; st = os.statvfs(sys.argv[1]); print(int(st.f_bavail * st.f_frsize // (1024 ** 3)))' "$check_path" 2>/dev/null || echo "")
  if [ -n "$avail_gb" ] && [ "$avail_gb" -lt "$disk_floor_gb" ]; then
    echo "dev/cargo.sh: refusing build — only ${avail_gb}G free on $check_path (floor ${disk_floor_gb}G); run dev/fanout/fanout-prune.sh" >&2
    exit 11
  fi
fi

cores=$(nproc 2>/dev/null || sysctl -n hw.ncpu)
export CARGO_BUILD_JOBS="${CARGO_BUILD_JOBS:-$(( cores / MIG_CARGO_SLOTS > 0 ? cores / MIG_CARGO_SLOTS : 1 ))}"
mig_slot_acquire "cargo $* ($(basename "$PWD"))"
status=0
cargo "$@" || status=$?
mig_slot_release
exit "$status"
