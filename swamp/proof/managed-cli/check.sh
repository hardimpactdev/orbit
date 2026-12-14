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
  --self-test              Verify chroot/netns isolation and archive safety without downloading archives.
  --cache-dir DIR          Read-only cache directory checked for claude-code-<ver>.tgz and codex-<ver>.tar.gz
                           before downloading; SHA-256 is still verified against crates/core-yaml/core.yaml.
  --claude-archive FILE    Use a local Claude Code tarball (SHA-256 verified against core.yaml).
  --codex-archive FILE     Use a local Codex tarball (SHA-256 verified against core.yaml).
  --help                   Show this help.

Exit codes:
  0  All checks and negative controls passed.
  1  A proof assertion, command timeout/hang, or negative control failed.
  2  Setup, download, SHA-256, isolated-runtime timeout, or isolation error.
USAGE
}

self_test=0
cache_dir=""
claude_archive=""
codex_archive=""

while (( $# > 0 )); do
  case $1 in
    --help|-h)
      usage
      exit 0
      ;;
    --self-test)
      self_test=1
      shift
      ;;
    --cache-dir)
      (( $# >= 2 )) || { echo "Missing directory after --cache-dir" >&2; exit 2; }
      cache_dir=$2
      shift 2
      ;;
    --claude-archive)
      (( $# >= 2 )) || { echo "Missing file after --claude-archive" >&2; exit 2; }
      claude_archive=$2
      shift 2
      ;;
    --codex-archive)
      (( $# >= 2 )) || { echo "Missing file after --codex-archive" >&2; exit 2; }
      codex_archive=$2
      shift 2
      ;;
    *)
      echo "Unknown option: $1 (see --help)" >&2
      exit 2
      ;;
  esac
done

abs_caller_path() {
  local p=$1
  if [[ $p == /* ]]; then
    printf '%s\n' "$p"
  else
    printf '%s/%s\n' "$PWD" "$p"
  fi
}

[[ -z $cache_dir ]] || cache_dir=$(abs_caller_path "$cache_dir")
[[ -z $claude_archive ]] || claude_archive=$(abs_caller_path "$claude_archive")
[[ -z $codex_archive ]] || codex_archive=$(abs_caller_path "$codex_archive")

stage=$(/usr/bin/mktemp -d /tmp/orbit-managed-cli-proof.XXXXXXXX)
trap '/usr/bin/rm -rf -- "$stage"' EXIT
printf 'outside\n' > "$stage/canary"
input="$stage/input"
/usr/bin/mkdir -p "$input"

verify_and_stage_archive() {
  local label=$1 version=$2 expected_sha=$3 url=$4 explicit_file=$5 cache_name=$6 dest=$7
  local src="" actual_sha=""
  if [[ -n $explicit_file ]]; then
    [[ -f $explicit_file && ! -L $explicit_file ]] || { echo "Expected regular file for $label: $explicit_file" >&2; exit 2; }
    src=$explicit_file
  elif [[ -n $cache_dir ]]; then
    [[ -d $cache_dir && ! -L $cache_dir ]] || { echo "Expected real directory for --cache-dir: $cache_dir" >&2; exit 2; }
    if [[ -e "$cache_dir/$cache_name" || -L "$cache_dir/$cache_name" ]]; then
      [[ -f "$cache_dir/$cache_name" && ! -L "$cache_dir/$cache_name" ]] || {
        echo "Expected regular cached archive: $cache_dir/$cache_name" >&2
        exit 2
      }
      src="$cache_dir/$cache_name"
    fi
  fi

  if [[ -z $src ]]; then
    src="$stage/$cache_name"
    local curl_rc=0
    /usr/bin/curl -qfsSL --retry 2 --max-time 180 "$url" -o "$src" || curl_rc=$?
    if (( curl_rc != 0 )); then
      echo "CHECK ERROR stage=download reason=${label}-curl-exit-${curl_rc}" >&2
      exit 2
    fi
  fi

  read -r actual_sha _ < <(/usr/bin/sha256sum -- "$src")
  if [[ $actual_sha != "$expected_sha" ]]; then
    echo "CHECK ERROR stage=verify-sha256 reason=${label}-digest-mismatch" >&2
    exit 2
  fi
  /usr/bin/install -m 600 -- "$src" "$dest" || {
    echo "CHECK ERROR stage=stage-archive reason=${label}-install-failed" >&2
    exit 2
  }
}

cd "$repo"
/usr/bin/cp --parents --no-dereference \
  crates/core-yaml/core.yaml \
  swamp/proof/batches.yaml \
  swamp/proof/ai-router/setup.cases.yaml \
  swamp/proof/instance/create.cases.yaml \
  swamp/proof/runner/fleet.py \
  swamp/proof/runner/registry.py \
  swamp/proof/runner/spec.py \
  swamp/proof/runner/steps.py \
  swamp/proof/runner/step_ops/*.py \
  swamp/proof/managed-cli/check.py \
  "$input" || { echo "CHECK ERROR stage=stage-inputs reason=copy-failed" >&2; exit 2; }

inner_args=()
if (( self_test == 1 )); then
  inner_args=(--self-test)
else
  pins_rc=0
  pins_tsv=$(/usr/bin/python3 "$repo/swamp/proof/managed-cli/check.py" --print-pins "$repo/crates/core-yaml/core.yaml") || pins_rc=$?
  if (( pins_rc != 0 )); then
    echo "CHECK ERROR stage=load-pins reason=print-pins-exit-${pins_rc}" >&2
    exit 2
  fi
  claude_ver="" claude_sha="" claude_url=""
  codex_ver="" codex_sha="" codex_url=""
  while IFS=$'\t' read -r name ver sha url; do
    case $name in
      claude-code) claude_ver=$ver claude_sha=$sha claude_url=$url ;;
      codex) codex_ver=$ver codex_sha=$sha codex_url=$url ;;
    esac
  done <<< "$pins_tsv"
  [[ -n $claude_ver && -n $codex_ver ]] || { echo "Failed to read pins from crates/core-yaml/core.yaml" >&2; exit 2; }

  verify_and_stage_archive "claude-code" "$claude_ver" "$claude_sha" "$claude_url" \
    "$claude_archive" "claude-code-${claude_ver}.tgz" "$input/claude.tgz"
  verify_and_stage_archive "codex" "$codex_ver" "$codex_sha" "$codex_url" \
    "$codex_archive" "codex-${codex_ver}.tar.gz" "$input/codex.tar.gz"

  inner_args=(
    --repo /tmp/work
    --runtime-root /opt/orbit-runtime
    --codex-config /etc/codex/config.toml
    --claude-archive /tmp/work/claude.tgz
    --codex-archive /tmp/work/codex.tar.gz
  )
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
  /usr/bin/cp -L /usr/bin/{dash,setpriv,tar,gzip,readlink,stat,dirname,grep,head,env,cat} bin/
  /usr/bin/cp -L /usr/bin/python3 usr/bin/python3
  /usr/bin/ln -s dash bin/sh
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
