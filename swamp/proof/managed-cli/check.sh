#!/bin/bash -p
# Isolated check for the 3 Swamp managed CLI verification cases.
# Stages verified archives on the host, then runs all unpacking, binary execution,
# loopback stubbing, Swamp runner assertions, and negative controls inside a
# no-privilege private root (uid/gid 60001, NoNewPrivs, zero caps) and loopback-only netns.
set -euo pipefail
export PATH=/usr/bin:/bin
unset TAR_OPTIONS GZIP
umask 077

(( EUID != 0 )) || { echo "Run this check as an ordinary user, not root" >&2; exit 2; }
repo=$(cd -- "${BASH_SOURCE[0]%/*}/../../.." && pwd -P)

usage() {
  cat <<'USAGE'
Usage:
  swamp/proof/managed-cli/check.sh [options]

Options:
  --self-test              Run isolated offline fixtures and mutation checks.
  --platform TARGET        linux-x64 (default) or darwin-arm64 (layout only).
  --cache-dir DIR          Read-only local cache of pinned packages named
                           claude-code-<ver>.tgz, codex-<ver>.tar.gz, agy-<ver>.tar.gz, grok-<ver>.
  --claude-archive FILE    Local Claude Code tarball.
  --codex-archive FILE     Local Codex package tarball.
  --agy-archive FILE       Local Antigravity tarball.
  --grok-archive FILE      Local Grok Unified standalone executable.
  --help                   Show this help.

All four inputs are required outside self-test. No packages are downloaded.
Exit codes:
  0  All selected checks passed.
  1  A proof assertion, command timeout/hang, or negative control failed.
  2  Setup, SHA-256, isolated-runtime timeout, or isolation error.
USAGE
}

self_test=0
platform=linux-x64
cache_dir=""
declare -A archives=()

while (( $# > 0 )); do
  case $1 in
    --help|-h) usage; exit 0 ;;
    --self-test) self_test=1; shift ;;
    --cache-dir|--platform|--claude-archive|--codex-archive|--agy-archive|--grok-archive)
      [[ -n ${2:-} ]] || { echo "Missing option value" >&2; exit 2; }
      case $1 in
        --cache-dir) cache_dir=$2 ;;
        --platform) platform=$2 ;;
        --claude-archive) archives[claude-code]=$2 ;;
        *) key=${1#--}; archives[${key%-archive}]=$2 ;;
      esac
      shift 2
      ;;
    *) echo "Unknown option (see --help)" >&2; exit 2 ;;
  esac
done
case $platform in
  linux-x64|darwin-arm64) ;;
  *) echo "Unsupported platform" >&2; exit 2 ;;
esac

abs_caller_path() {
  local p=$1
  if [[ $p == /* ]]; then
    printf '%s\n' "$p"
  else
    printf '%s/%s\n' "$PWD" "$p"
  fi
}

[[ -z $cache_dir ]] || cache_dir=$(abs_caller_path "$cache_dir")
for name in "${!archives[@]}"; do
  archives[$name]=$(abs_caller_path "${archives[$name]}")
done

stage=$(/usr/bin/mktemp -d /tmp/orbit-managed-cli-proof.XXXXXXXX)
trap '/usr/bin/rm -rf -- "$stage"' EXIT
printf 'outside\n' > "$stage/canary"
input="$stage/input"
/usr/bin/mkdir -p "$input"

cd "$repo"
/usr/bin/cp --parents --no-dereference \
  crates/core-yaml/core.yaml \
  swamp/proof/batches.yaml \
  swamp/proof/ai-router/setup.cases.yaml \
  swamp/proof/instance/php_bridge_http_fixture.py \
  swamp/proof/instance/create.cases.yaml \
  swamp/proof/runner/fleet.py \
  swamp/proof/runner/registry.py \
  swamp/proof/runner/spec.py \
  swamp/proof/runner/steps.py \
  swamp/proof/runner/step_ops/*.py \
  swamp/proof/managed-cli/{check,test_check}.py \
  "$input" || { echo "CHECK ERROR stage=stage-inputs reason=copy-failed" >&2; exit 2; }

inner_args=()
if (( self_test == 1 )); then
  if [[ -n $cache_dir ]] || (( ${#archives[@]} )); then
    echo "Run --self-test separately from package checks" >&2
    exit 2
  fi
  inner_args=(--self-test)
else
  pins_tsv=$(/usr/bin/python3 swamp/proof/managed-cli/check.py --platform "$platform" --print-pins crates/core-yaml/core.yaml) || exit 2
  inner_args=(--platform "$platform")
  while IFS=$'\t' read -r name ver sha; do
    case $name in
      claude-code) cache_name="claude-code-$ver.tgz" ;;
      codex|agy) cache_name="$name-$ver.tar.gz" ;;
      grok) cache_name="grok-$ver" ;;
      *) exit 2 ;;
    esac
    src=${archives[$name]:-}
    if [[ -z $src && -d $cache_dir && ! -L $cache_dir ]]; then
      src="$cache_dir/$cache_name"
    fi
    [[ -f $src && ! -L $src ]] || { echo "Missing regular local input for $name" >&2; exit 2; }
    /usr/bin/install -m 600 -- "$src" "$input/$name" 2>/dev/null || {
      echo "CHECK ERROR stage=stage-archive reason=$name-install-failed" >&2
      exit 2
    }
    read -r actual _ < <(/usr/bin/sha256sum -- "$input/$name")
    [[ $actual == "$sha" ]] || { echo "CHECK ERROR stage=verify-sha256 reason=$name-digest-mismatch" >&2; exit 2; }
  done <<< "$pins_tsv"
fi

setup='
  /usr/sbin/ip link set lo up
  /usr/bin/mount -t tmpfs -o size=3G,nosuid,nodev,mode=755 tmpfs /mnt
  cd /mnt
  umask 022
  /usr/bin/mkdir -p bin usr/bin usr/lib lib64 dev proc tmp/work opt/orbit-runtime etc/codex home/agent
  /usr/bin/ln -s usr/lib lib
  printf "127.0.0.1 localhost\n" > etc/hosts
  printf "root:x:0:0:root:/root:/bin/sh\nproof:x:60001:60001:proof:/home/agent:/bin/sh\n" > etc/passwd
  printf "root:x:0:\nproof:x:60001:\n" > etc/group
  /usr/bin/chown -R 60001:60001 tmp opt/orbit-runtime etc/codex home/agent
  /usr/bin/cp -L /usr/bin/{dash,setpriv,tar,gzip,readlink,stat,dirname,grep,head,env,cat,sleep} bin/
  /usr/bin/cp -L /usr/bin/python3 usr/bin/python3
  /usr/bin/ln -s dash bin/sh
  /usr/bin/ln -s /bin/env usr/bin/env
  /usr/bin/cp -L /lib64/ld-linux-x86-64.so.2 lib64/
  for src in /usr/lib/x86_64-linux-gnu /usr/lib/python3 /usr/lib/python3.*; do
    [ -d "$src" ] || continue
    d="${src#/usr/lib/}"
    /usr/bin/mkdir -p "usr/lib/$d"
    /usr/bin/mount --bind "$src" "usr/lib/$d"
    /usr/bin/mount -o remount,ro,bind,nosuid,nodev "usr/lib/$d"
  done
  for device in null urandom; do
    : > "dev/$device"
    /usr/bin/mount --bind "/dev/$device" "dev/$device"
  done
  /usr/bin/mount -t proc -o ro,nosuid,nodev,noexec,subset=pid proc proc
  exec /usr/bin/chroot /mnt /bin/setpriv --no-new-privs --reuid=60001 --regid=60001 \
    --clear-groups --bounding-set=-all --inh-caps=-all --ambient-caps=-all /bin/sh -ec "$@"
'
inside='
  cd /tmp/work
  /bin/tar -xf - --no-same-owner
  exec /usr/bin/python3 /tmp/work/swamp/proof/managed-cli/check.py "$@" </dev/null
'

isolated_timeout_secs=300
status=0
/usr/bin/tar -C "$input" -cf - . |
  /usr/bin/sudo -n /usr/bin/timeout --kill-after=10 "$isolated_timeout_secs" \
    /usr/bin/unshare --mount --propagation private --net --ipc --uts --pid --fork --kill-child \
    /usr/bin/env -i HOME=/nonexistent PATH=/usr/bin:/bin PROOF_CANARY="$stage/canary" \
    /bin/bash --noprofile --norc -euc "$setup" setup "$inside" check "${inner_args[@]}" || status=$?

[[ $(<"$stage/canary") == outside ]] || { echo "CHECK ERROR stage=isolation reason=external-canary-changed" >&2; exit 2; }
case $status in
  0) exit 0 ;;
  10) exit 1 ;;
  2) exit 2 ;;
  124)
    echo "CHECK ERROR stage=isolated-runtime reason=timeout" >&2
    exit 2
    ;;
  *)
    if (( status > 128 )); then
      echo "CHECK ERROR stage=isolated-runtime reason=signal-$((status - 128))" >&2
    else
      echo "CHECK ERROR stage=isolated-runtime reason=exit-$status" >&2
    fi
    exit 2
    ;;
esac
