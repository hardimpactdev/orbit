#!/bin/bash -p
# Control-versus-candidate check of an AI Router (CLIProxyAPI) release, or of proposed models on
# the approved release, against stand-in vendor services. Verifies the archives on the host, then runs the routers, the stand-ins and every
# request inside a no-privilege private root (uid/gid 60001, NoNewPrivs, zero caps) and a
# loopback-only network namespace. No vendor account, real key or download is used.
set -euo pipefail
export PATH=/usr/bin:/bin
unset TAR_OPTIONS GZIP
umask 077

(( EUID != 0 )) || { echo "Run this check as an ordinary user, not root" >&2; exit 2; }
repo=$(cd -- "${BASH_SOURCE[0]%/*}/../../.." && pwd -P)

usage() {
  cat <<'USAGE'
Usage:
  tools/provider-proofs/ai-router-release/check.sh --control-archive FILE \
    [--candidate-version VERSION --candidate-sha256 HEX --candidate-archive FILE] \
    [--model PROVIDER=MODEL_ID[:LEVEL,LEVEL...]]...

The control is approved.ai-router in crates/core-yaml/core.yaml; its archive must match that
SHA-256. The candidate SHA-256 is the release's checksums.txt entry for
CLIProxyAPI_<version>_linux_amd64.tar.gz. Without a candidate release, the approved router is
checked again with the proposed models.

Both sides check the approved models in core.yaml. Each --model adds a proposed one to the
candidate side only, with the effort levels its vendor documents. PROVIDER is claude, codex,
antigravity or grok. No file changes. Give a candidate release, a --model, or both.

Exit codes:
  0  Both sides passed every check.
  1  The candidate side failed where the control passed, or did not start (a finding).
  2  Setup, digest, isolation, or a control failure (the harness or a stand-in is suspect).
USAGE
}

declare -A opt=()
models=()
while (( $# > 0 )); do
  case $1 in
    --help|-h) usage; exit 0 ;;
    --control-archive|--candidate-version|--candidate-sha256|--candidate-archive)
      [[ -n ${2:-} ]] || { echo "Missing value for $1" >&2; exit 2; }
      opt[${1#--}]=$2
      shift 2
      ;;
    --model)
      [[ -n ${2:-} ]] || { echo "Missing value for $1" >&2; exit 2; }
      models+=(--model "$2")
      shift 2
      ;;
    *) echo "Unknown option (see --help)" >&2; exit 2 ;;
  esac
done
[[ -n ${opt[control-archive]:-} ]] || { echo "Missing --control-archive (see --help)" >&2; exit 2; }
given=0
for name in candidate-version candidate-sha256 candidate-archive; do
  [[ -z ${opt[$name]:-} ]] || given=$((given + 1))
done
(( given == 0 || given == 3 )) || { echo "Give all three candidate options or none (see --help)" >&2; exit 2; }
(( given == 3 || ${#models[@]} )) || { echo "Give a candidate release, a --model, or both (see --help)" >&2; exit 2; }
if (( given )); then
  [[ ${opt[candidate-version]} =~ ^(0|[1-9][0-9]*)(\.(0|[1-9][0-9]*)){2}$ ]] || { echo "Invalid candidate version" >&2; exit 2; }
  [[ ${opt[candidate-sha256]} =~ ^[0-9a-f]{64}$ ]] || { echo "Invalid candidate SHA-256" >&2; exit 2; }
fi

abs() { [[ $1 == /* ]] && printf '%s\n' "$1" || printf '%s/%s\n' "$PWD" "$1"; }
control_src=$(abs "${opt[control-archive]}")
sides=(control)
candidate_args=()
if (( given )); then
  candidate_src=$(abs "${opt[candidate-archive]}")
  sides+=(candidate)
  candidate_args=(--candidate-archive /tmp/work/archives/candidate.tar.gz
    --candidate-version "${opt[candidate-version]}" --candidate-sha256 "${opt[candidate-sha256]}")
fi

cd "$repo"
control=$(/usr/bin/python3 -I tools/provider-proofs/ai-router-release/check.py print-control crates/core-yaml/core.yaml) || exit 2
IFS=$'\t' read -r control_version control_sha _ <<< "$control"
[[ ${opt[candidate-version]:-} != "$control_version" ]] ||
  { echo "The candidate is the approved version; leave it out to check models on it" >&2; exit 2; }

stage=$(/usr/bin/mktemp -d /tmp/orbit-ai-router-release.XXXXXXXX)
trap '/usr/bin/rm -rf -- "$stage"' EXIT
input="$stage/input"
/usr/bin/mkdir -p "$input/archives"
/usr/bin/cp --parents --no-dereference crates/core-yaml/core.yaml tools/provider-proofs/ai-router-release/check.py "$input" ||
  { echo "CHECK ERROR stage=stage-inputs reason=copy-failed" >&2; exit 2; }

for side in "${sides[@]}"; do
  if [[ $side == control ]]; then src=$control_src sha=$control_sha; else src=$candidate_src sha=${opt[candidate-sha256]}; fi
  [[ -f $src && ! -L $src ]] || { echo "CHECK ERROR stage=stage-archive reason=$side-not-a-regular-file" >&2; exit 2; }
  /usr/bin/install -m 600 -- "$src" "$input/archives/$side.tar.gz" ||
    { echo "CHECK ERROR stage=stage-archive reason=$side-install-failed" >&2; exit 2; }
  read -r actual _ < <(/usr/bin/sha256sum -- "$input/archives/$side.tar.gz")
  [[ $actual == "$sha" ]] || { echo "CHECK ERROR stage=verify-sha256 reason=$side-digest-mismatch" >&2; exit 2; }
done

setup='
  /usr/sbin/ip link set lo up
  /usr/bin/mount -t tmpfs -o size=2G,nosuid,nodev,mode=755 tmpfs /mnt
  cd /mnt
  umask 022
  /usr/bin/mkdir -p bin usr/bin usr/lib lib64 dev proc etc tmp/work
  /usr/bin/ln -s usr/lib lib
  printf "127.0.0.1 localhost\n" > etc/hosts
  printf "root:x:0:0:root:/root:/bin/sh\nproof:x:60001:60001:proof:/tmp/work:/bin/sh\n" > etc/passwd
  printf "root:x:0:\nproof:x:60001:\n" > etc/group
  /usr/bin/chown -R 60001:60001 tmp
  /usr/bin/cp -L /usr/bin/{dash,setpriv,tar,env} bin/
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
  /usr/bin/mount -t proc -o ro,nosuid,nodev,subset=pid proc proc
  exec /usr/bin/chroot /mnt /bin/setpriv --no-new-privs --reuid=60001 --regid=60001 \
    --clear-groups --bounding-set=-all --inh-caps=-all --ambient-caps=-all /bin/sh -ec "$@"
'
inside='
  cd /tmp/work
  /bin/tar -xf - --no-same-owner
  exec /usr/bin/python3 -I /tmp/work/tools/provider-proofs/ai-router-release/check.py run \
    --core-yaml /tmp/work/crates/core-yaml/core.yaml --work /tmp/work/run \
    --control-archive /tmp/work/archives/control.tar.gz "$@" </dev/null
'

status=0
/usr/bin/tar -C "$input" -cf - . |
  /usr/bin/sudo -n /usr/bin/timeout --kill-after=10 600 \
    /usr/bin/unshare --mount --propagation private --net --ipc --uts --pid --fork --kill-child \
    /usr/bin/env -i HOME=/nonexistent PATH=/usr/bin:/bin \
    /bin/bash --noprofile --norc -euc "$setup" setup "$inside" check \
    "${candidate_args[@]}" "${models[@]}" || status=$?

case $status in
  0) exit 0 ;;
  10) exit 1 ;;
  2) exit 2 ;;
  124) echo "CHECK ERROR stage=isolated-runtime reason=timeout" >&2; exit 2 ;;
  *) echo "CHECK ERROR stage=isolated-runtime reason=exit-$status" >&2; exit 2 ;;
esac
