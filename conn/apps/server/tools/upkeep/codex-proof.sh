#!/bin/bash -p
# Stage as the caller. Only fixed system tools run with privileges.
set -euo pipefail
export PATH=/usr/bin:/bin
unset TAR_OPTIONS GZIP
umask 077
trap 'echo "Proof launcher failed" >&2; exit 2' ERR
(( EUID != 0 )) || { echo "Run the launcher as an ordinary user" >&2; exit 2; }
server=$(cd -- "${BASH_SOURCE[0]%/*}/../.." && pwd -P)

case ${1-} in
  --help) exec /usr/bin/env -i HOME=/nonexistent PATH=/bin /opt/orbit-runtime/bin/node "$server/tools/upkeep/codex-proof.mjs" --help ;;
  --self-test|--object-options) mode=("$1"); shift ;;
  *) mode=() ;;
esac
stage=$(/usr/bin/mktemp -d /tmp/conn-proof-stage.XXXXXXXX)
trap '/usr/bin/rm -rf -- "$stage"' EXIT
printf 'outside\n' > "$stage/canary"
input=$stage/input
/usr/bin/mkdir "$input"

if [[ ${mode[0]-} == --self-test && $# == 0 ]]; then
  args=()
elif [[ ${mode[0]-} != --self-test && $# == 7 ]]; then
  for file in "$1" "$4" "$7"; do
    [[ -f $file && ! -L $file ]] || { echo "Expected regular input files" >&2; exit 2; }
  done
  /usr/bin/install -m 700 -- "$1" "$input/station"
  /usr/bin/install -m 600 -- "$4" "$input/control.tar.gz"
  /usr/bin/install -m 600 -- "$7" "$input/candidate.tar.gz"
  args=(./station "$2" "$3" control.tar.gz "$5" "$6" candidate.tar.gz)
else
  echo "See tools/upkeep/codex-proof.sh --help" >&2
  exit 2
fi
cd "$server"
/usr/bin/cp --parents --no-dereference tools/upkeep/codex-proof.mjs tools/sealed-env.mjs crates/conn-mcp/tools/mcp-client.mjs "$input"

# No input paths or archive bytes reach a privileged extractor. The only host
# mounts in the new root are the null and random devices. PID 1 owns the proof.
setup='
  /usr/sbin/ip link set lo up
  /usr/bin/mount -t tmpfs -o size=4G,nosuid,nodev,mode=755 tmpfs /mnt
  cd /mnt
  umask 022
  /usr/bin/mkdir bin lib64 dev proc tmp
  /usr/bin/chown 60001:60001 tmp
  /usr/bin/cp -L /usr/bin/{setpriv,tar,gzip,git} bin/
  /usr/bin/cp -L /usr/bin/dash bin/sh
  /usr/bin/cp -L /opt/orbit-runtime/bin/node bin/node
  /usr/bin/cp -L /lib64/ld-linux-x86-64.so.2 lib64/
  /usr/bin/mkdir -p lib/x86_64-linux-gnu
  libs=(libacl.so.1 libcap-ng.so.0 libc.so.6 libdl.so.2 libgcc_s.so.1 libm.so.6
        libpcre2-8.so.0 libpthread.so.0 libselinux.so.1 libstdc++.so.6 libz.so.1)
  for lib in "${libs[@]}"; do
    /usr/bin/cp -L "/usr/lib/x86_64-linux-gnu/$lib" lib/x86_64-linux-gnu/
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
  cd /tmp
  /bin/tar -xf - --no-same-owner
  exec /bin/node tools/upkeep/codex-proof.mjs "$@" </dev/null
'
status=0
/usr/bin/tar -C "$input" -cf - . |
  /usr/bin/sudo -n /usr/bin/unshare --mount --propagation private --net --ipc --uts --pid --fork --kill-child \
    /usr/bin/env -i HOME=/nonexistent PATH=/bin PROOF_CANARY="$stage/canary" \
    /bin/bash --noprofile --norc -euc "$setup" setup "$inside" proof "${mode[@]}" "${args[@]}" || status=$?
[[ $(<"$stage/canary") == outside ]] || { echo "External canary changed" >&2; exit 2; }
case $status in
  0) exit 0 ;;
  10) exit 1 ;; # Both releases ran and the effort check failed.
  *) exit 2 ;;
esac
