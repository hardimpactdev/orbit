#!/bin/bash -p
# Stage as the caller. Only fixed system tools run with privileges.
set -euo pipefail
# Preserve proxy settings only for unprivileged caller-side archive fetches.
curl_proxy_env=()
for var in HTTP_PROXY HTTPS_PROXY NO_PROXY http_proxy https_proxy no_proxy; do
  if [[ -n ${!var-} ]]; then
    curl_proxy_env+=("$var=${!var}")
  fi
done
export PATH=/usr/bin:/bin
unset TAR_OPTIONS GZIP
umask 077
trap 'echo "Proof launcher failed" >&2; exit 2' ERR
(( EUID != 0 )) || { echo "Run the launcher as an ordinary user" >&2; exit 2; }
server=$(cd -- "${BASH_SOURCE[0]%/*}/../.." && pwd -P)

mode=()
state_file=""
cache_dir=""
while (( $# > 0 )); do
  case $1 in
    --help)
      exec /usr/bin/env -i HOME=/nonexistent PATH=/bin /opt/orbit-runtime/bin/node "$server/tools/upkeep/codex-proof.mjs" --help
      ;;
    --self-test|--object-options|--catalog|--release-check)
      (( ${#mode[@]} == 0 )) || { echo "Specify at most one proof mode" >&2; exit 2; }
      mode=("$1")
      shift
      ;;
    --model)
      (( ${#mode[@]} == 0 )) || { echo "Specify at most one proof mode" >&2; exit 2; }
      [[ $# == 10 && $3 == --efforts && $5 == --default-effort ]] ||
        { echo "See tools/upkeep/codex-proof.sh --help for --model" >&2; exit 2; }
      mode=(--model "$2" "$4" "$6")
      shift 6
      ;;
    --from-state)
      (( $# >= 2 )) || { echo "Missing state file after --from-state" >&2; exit 2; }
      state_file=$2
      shift 2
      ;;
    --cache-dir)
      (( $# >= 2 )) || { echo "Missing directory after --cache-dir" >&2; exit 2; }
      cache_dir=$2
      shift 2
      ;;
    --)
      shift
      break
      ;;
    -*)
      echo "Unknown option: $1 (see tools/upkeep/codex-proof.sh --help)" >&2
      exit 2
      ;;
    *)
      break
      ;;
  esac
done

stage=$(/usr/bin/mktemp -d /tmp/conn-proof-stage.XXXXXXXX)
cleanup_stage() {
  local result=$?
  # cp --parents can leave read-only directories even on failure. Skip links.
  /usr/bin/find -P "$stage" -type d ! -perm -0700 -exec /usr/bin/chmod u+rwx -- {} \; || :
  /usr/bin/rm -rf -- "$stage" || :
  exit "$result"
}
trap cleanup_stage EXIT
printf 'outside\n' > "$stage/canary"
input=$stage/input
/usr/bin/mkdir "$input"

stage_release() {
  local label=$1 version=$2 expected_sha=$3 url=$4 archive actual_sha
  if [[ -n $cache_dir ]]; then
    local cached="$cache_dir/$version.tar.gz"
    if [[ -e $cached || -L $cached ]]; then
      [[ -f $cached && ! -L $cached ]] || { echo "Expected a regular cached archive for codex $version" >&2; exit 2; }
      read -r actual_sha _ < <(/usr/bin/sha256sum -- "$cached")
      if [[ $actual_sha != "$expected_sha" ]]; then
        echo "Cached archive SHA-256 mismatch for codex $version" >&2
        exit 2
      fi
      /usr/bin/install -m 600 -- "$cached" "$input/$label.tar.gz"
      return
    fi
  fi
  archive="$stage/$label.tar.gz"
  /usr/bin/env -i HOME=/nonexistent PATH=/usr/bin:/bin "${curl_proxy_env[@]}" \
    /usr/bin/curl -qfsSL --retry 2 --max-time 150 "$url" -o "$archive"
  read -r actual_sha _ < <(/usr/bin/sha256sum -- "$archive")
  if [[ $actual_sha != "$expected_sha" ]]; then
    echo "Downloaded archive SHA-256 mismatch for codex $version" >&2
    exit 2
  fi
  /usr/bin/install -m 600 -- "$archive" "$input/$label.tar.gz"
}

if [[ ${mode[0]-} == --self-test && $# == 0 && -z $state_file && -z $cache_dir ]]; then
  args=()
elif [[ ${mode[0]-} == --model && -z $state_file && -z $cache_dir && $# == 4 ]]; then
  for file in "$1" "$4"; do
    [[ -f $file && ! -L $file ]] || { echo "Expected regular input files" >&2; exit 2; }
  done
  /usr/bin/install -m 700 -- "$1" "$input/conn-server"
  /usr/bin/install -m 600 -- "$4" "$input/pinned.tar.gz"
  args=(./conn-server "$2" "$3" pinned.tar.gz)
elif [[ ${mode[0]-} != --self-test && ${mode[0]-} != --model && -n $state_file && $# == 1 ]]; then
  [[ -f $state_file && ! -L $state_file ]] || { echo "Expected a regular state file" >&2; exit 2; }
  [[ -f $1 && ! -L $1 ]] || { echo "Expected a regular Conn Server binary" >&2; exit 2; }
  if [[ -n $cache_dir ]]; then
    [[ -d $cache_dir && ! -L $cache_dir ]] || { echo "Expected a real cache directory" >&2; exit 2; }
  fi
  state_line=$(
    /usr/bin/env -i HOME=/nonexistent PATH=/bin /opt/orbit-runtime/bin/node \
      "$server/tools/upkeep/codex-proof.mjs" --read-state "$state_file"
  )
  IFS=$'\t' read -r ctrl_ver ctrl_sha ctrl_url cand_ver cand_sha cand_url <<< "$state_line"
  /usr/bin/install -m 700 -- "$1" "$input/conn-server"
  stage_release control "$ctrl_ver" "$ctrl_sha" "$ctrl_url"
  stage_release candidate "$cand_ver" "$cand_sha" "$cand_url"
  args=(./conn-server "$ctrl_ver" "$ctrl_sha" control.tar.gz "$cand_ver" "$cand_sha" candidate.tar.gz)
elif [[ ${mode[0]-} != --self-test && ${mode[0]-} != --model && -z $state_file && -z $cache_dir && $# == 7 ]]; then
  for file in "$1" "$4" "$7"; do
    [[ -f $file && ! -L $file ]] || { echo "Expected regular input files" >&2; exit 2; }
  done
  /usr/bin/install -m 700 -- "$1" "$input/conn-server"
  /usr/bin/install -m 600 -- "$4" "$input/control.tar.gz"
  /usr/bin/install -m 600 -- "$7" "$input/candidate.tar.gz"
  args=(./conn-server "$2" "$3" control.tar.gz "$5" "$6" candidate.tar.gz)
else
  echo "See tools/upkeep/codex-proof.sh --help" >&2
  exit 2
fi
cd "$server"
/usr/bin/cp --parents --no-dereference tools/upkeep/codex-proof.mjs tools/model-catalog.mjs tools/sealed-env.mjs crates/conn-mcp/tools/mcp-client.mjs "$input"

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
  10) exit 1 ;; # Both releases ran and a proof assertion failed.
  *) exit 2 ;;
esac
