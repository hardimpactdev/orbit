#!/usr/bin/env bash
# Run cargo on a fan-out host under the host's cargo semaphore and capacity guard.
#
#   dev/fanout/fanout-build.sh beast --clone omega-beast-1 -- test --locked -p orbit-gateway
#   dev/fanout/fanout-build.sh beast --clone omega-beast-1 --cwd crates/agent -- build --locked --release
#   dev/fanout/fanout-build.sh shark --cwd ~/work/orbit-omega -- clippy --locked --all-targets
#   dev/fanout/fanout-build.sh shark --sync . --task fix-x -- check --locked -p orbit-agent   # a local checkout, built on Shark
#
# Adapted from orbit-omega-panel-old scripts/mig-build.sh (the migration weekend). Same rules:
# - At most 2 cargo builds or tests run at once per host (flock slots, fanout-slots.sh, shared with the weekend tooling;
#   MIG_CARGO_SLOTS). Others wait.
# - It refuses to start (exit 11) when fanout-guard.sh <host> says pause, checked before and after the wait.
# - Host builds get a per-branch CARGO_TARGET_DIR (~/cargo-target/<branch>) and a shared sccache (~/.cache/sccache).
# - CARGO_BUILD_JOBS defaults to half the host's cores (two builds fill the host once), nice 10, CARGO_INCREMENTAL=0.
# - --clone runs cargo in a fan-out clone as agent, in /srv/workspace or --cwd relative to it, holding a host slot (the clone
#   keeps its own target/). A relative --manifest-path is relative to /srv/workspace too.
# - Sabre never builds (exit 2): relay a runtime with omega-host-copy.sh --runtime.
# Dropped from the weekend: the CI clippy toolchain switch (Omega pins 1.100.1 in rust-toolchain.toml; the hosts' runtime has it).
# - --sync <dir> --task <name> copies a local checkout (without target/) with rsync to ~/omega-builds/<name> on <host> and
#   builds it there under that host's slots and guard. --task defaults to the checkout's branch.
# From the Mac (or another host) it runs itself on <host> over ssh to the host's LAN address (fanout-common.sh), from
# ~/omega-fanout. A route over WireGuard is refused. Exit: cargo's code, 11 paused, 2 usage or connection error.

set -euo pipefail
PROG=$(basename "$0")
HERE=$(cd "$(dirname "$0")" && pwd)

usage() { sed -n '2,23p' "$0" | sed 's/^# \{0,1\}//'; }
die() { echo "$PROG: $*" >&2; exit 2; }
# shellcheck source=dev/fanout/fanout-common.sh
FANOUT_HOSTS_ONLY=1 . "$HERE/fanout-common.sh"

HOST="" CWD="" CLONE="" SYNC="" TASK="" BRANCH="" JOBS="" PROJECT=orbit-instances-nested
while [ $# -gt 0 ]; do
  case "$1" in
    -h | --help) usage; exit 0 ;;
    --cwd) CWD=$2; shift ;;
    --clone) CLONE=$2; shift ;;
    --sync) SYNC=$2; shift ;;
    --task) TASK=$2; shift ;;
    --branch) BRANCH=$2; shift ;;
    --jobs) JOBS=$2; shift ;;
    --project) PROJECT=$2; shift ;;
    --) shift; break ;;
    -*) die "unknown option $1 (see --help)" ;;
    *) [ -z "$HOST" ] || die "unexpected '$1': cargo arguments go after --"; HOST=$1 ;;
  esac
  shift
done
[ -n "$HOST" ] || { usage >&2; die "missing <host>"; }
[ $# -gt 0 ] || die "missing the cargo arguments after --. Example: $PROG $HOST --clone <name> -- build --locked --release"
[[ "$HOST" =~ ^[A-Za-z0-9][A-Za-z0-9.-]*$ ]] || die "bad host '$HOST'"
[ "$HOST" != sabre ] || die "Sabre never builds: build on Beast or Shark and relay the runtime (omega-host-copy.sh --runtime)"
[ -z "$JOBS" ] || [[ "$JOBS" =~ ^[1-9][0-9]*$ ]] || die "--jobs: a whole number"
fanout_lan "$HOST" >/dev/null
[ -z "$SYNC" ] || { [ -z "$CWD" ] && [ -z "$CLONE" ]; } || die "--sync takes neither --cwd nor --clone"
[ -z "$CLONE" ] || [[ "$CLONE" =~ ^[a-z][a-z0-9-]{1,40}[a-z0-9]$ ]] || die "bad clone name '$CLONE'"

if [ -n "$SYNC" ]; then
  [ -d "$SYNC" ] || die "--sync: no directory $SYNC"
  SYNC=$(cd "$SYNC" && pwd)
  if [ -z "$BRANCH" ]; then
    BRANCH=$(git -C "$SYNC" symbolic-ref --short -q HEAD 2>/dev/null) \
      || BRANCH=detached-$(git -C "$SYNC" rev-parse --short HEAD 2>/dev/null || echo none)
  fi
  TASK=${TASK:-$BRANCH}
  TASK=$(printf '%s' "$TASK" | tr -c 'A-Za-z0-9._-' '-' | cut -c1-80)
  CWD="omega-builds/$TASK"
  if fanout_is_here "$HOST"; then
    mkdir -p "$HOME/$CWD"
    rsync -a --delete --exclude /target/ "$SYNC/" "$HOME/$CWD/"
  else
    lan=$(fanout_lan_route "$HOST")
    started=$SECONDS
    fanout_ssh "$HOST" "mkdir -p $(printf '%q' "$CWD")" || die "cannot reach $HOST ($lan)"
    rsync -a --delete --exclude /target/ -e "ssh -o BatchMode=yes -o ConnectTimeout=10" "$SYNC/" "$lan:$CWD/" \
      || die "rsync to $HOST ($lan) failed"
    echo "[$PROG] synced $SYNC to $HOST:~/$CWD over the LAN ($lan) in $((SECONDS - started))s" >&2
  fi
  # shellcheck disable=SC2088 # the tilde expands on the host (fanout-build.sh expands a leading ~ in --cwd)
  CWD="~/$CWD"
fi

if ! fanout_is_here "$HOST"; then
  [ -n "$CWD" ] || [ -n "$CLONE" ] || die "name the checkout on $HOST with --cwd <dir>, or a clone with --clone <name>"
  args=("$HOST")
  [ -z "$CWD" ] || args+=(--cwd "$CWD")
  [ -z "$CLONE" ] || args+=(--clone "$CLONE")
  [ -z "$BRANCH" ] || args+=(--branch "$BRANCH")
  [ -z "$JOBS" ] || args+=(--jobs "$JOBS")
  args+=(--project "$PROJECT" -- "$@")
  # shellcheck disable=SC2088 # the tilde expands on the host
  inner="~/omega-fanout/fanout-build.sh $(printf '%q ' "${args[@]}")"
  fanout_lan_route "$HOST" >/dev/null
  exec ssh -o BatchMode=yes -o ServerAliveInterval=30 -o ConnectTimeout=10 "$(fanout_lan "$HOST")" "bash -c $(printf '%q' "$inner")"
fi

case ":$PATH:" in *":$HOME/.cargo/bin:"*) ;; *) [ -d "$HOME/.cargo/bin" ] && PATH="$HOME/.cargo/bin:$PATH" ;; esac
command -v cargo >/dev/null 2>&1 || [ -n "$CLONE" ] || die "no cargo on $HOST"
# shellcheck source=dev/fanout/fanout-slots.sh
. "$HERE/fanout-slots.sh"
cores=$(nproc 2>/dev/null || getconf _NPROCESSORS_ONLN)
JOBS=${JOBS:-$(( cores / 2 > 0 ? cores / 2 : 1 ))}

if [ -n "$CLONE" ]; then
  label="clone $CLONE: cargo $*"
else
  CWD=${CWD:-$PWD}
  CWD=${CWD/#\~/$HOME}
  [ -d "$CWD" ] || die "no directory $CWD on $HOST"
  if [ -z "$BRANCH" ]; then
    BRANCH=$(git -C "$CWD" symbolic-ref --short -q HEAD 2>/dev/null) \
      || BRANCH=detached-$(git -C "$CWD" rev-parse --short HEAD 2>/dev/null || echo none)
  fi
  slug=$(printf '%s' "$BRANCH" | tr -c 'A-Za-z0-9._-' '-' | cut -c1-80)
  label="$CWD ($BRANCH): cargo $*"
fi

if [ -x "$HERE/fanout-prune.sh" ]; then
  "$HERE/fanout-prune.sh" --quiet || true
fi

mig_guard_or_refuse "$HOST"
mig_slot_acquire "$label"
trap mig_slot_release EXIT
mig_guard_or_refuse "$HOST"
echo "[$PROG] slot $MIG_SLOT of $MIG_CARGO_SLOTS on $HOST, $JOBS jobs: cargo $*" >&2

set +e
if [ -n "$CLONE" ]; then
  ws=/srv/workspace
  case "${CWD:-}" in /*) dir=$CWD ;; "") dir=$ws ;; *) dir="$ws/$CWD" ;; esac
  echo "[$PROG] in $CLONE:$dir" >&2
  cargo_args=() prev=""
  for a in "$@"; do
    if [ "$prev" = --manifest-path ] && [[ "$a" != /* ]]; then a="$ws/$a"
    elif [[ "$a" == --manifest-path=* ]] && [[ "${a#--manifest-path=}" != /* ]]; then a="--manifest-path=$ws/${a#--manifest-path=}"
    fi
    cargo_args+=("$a") prev=$a
  done
  [ "$prev" != --manifest-path ] || die "--manifest-path needs a path"
  # shellcheck disable=SC2016 # expanded by the clone's bash
  incus exec --project "$PROJECT" --force-noninteractive "$CLONE" -- runuser -u agent -- bash -lc 'cd "$1" || exit 1; shift; exec "$@"' fanout "$dir" \
    env CARGO_BUILD_JOBS="$JOBS" CARGO_INCREMENTAL=0 nice -n 10 cargo "${cargo_args[@]}" </dev/null
else
  target="${MIG_CARGO_TARGET_ROOT:-$HOME/cargo-target}/$slug"
  mkdir -p "$target"
  wrapper=""
  sccache_bin=$(command -v sccache 2>/dev/null || true)
  [ -n "$sccache_bin" ] || { [ -x "$HOME/.local/bin/sccache" ] && sccache_bin=$HOME/.local/bin/sccache; }
  [ -z "$sccache_bin" ] || wrapper=$sccache_bin
  echo "[$PROG] CARGO_TARGET_DIR=$target${wrapper:+, RUSTC_WRAPPER=sccache}" >&2
  (
    cd "$CWD" || exit 2
    export CARGO_TARGET_DIR="$target" CARGO_BUILD_JOBS="$JOBS" CARGO_INCREMENTAL=0
    if [ -n "$wrapper" ]; then
      export RUSTC_WRAPPER="$wrapper" SCCACHE_DIR="${SCCACHE_DIR:-$HOME/.cache/sccache}" SCCACHE_CACHE_SIZE="${SCCACHE_CACHE_SIZE:-30G}"
    fi
    exec nice -n 10 cargo "$@"
  )
fi
rc=$?
set -e
echo "[$PROG] cargo exited $rc" >&2
exit "$rc"
