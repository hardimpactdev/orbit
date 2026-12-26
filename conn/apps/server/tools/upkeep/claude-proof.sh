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

if [[ ${1-} == --help ]]; then
  exec /usr/bin/env -i HOME=/nonexistent PATH=/bin /opt/orbit-runtime/bin/node "$server/tools/upkeep/claude-proof.mjs" --help
fi

stage=$(/usr/bin/mktemp -d /tmp/conn-claude-proof-stage.XXXXXXXX)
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

fetch_from_observations() {
  local parsed_file=$stage/observations.tsv
  local conn_server_bin=$1
  shift
  [[ -f $conn_server_bin && ! -L $conn_server_bin ]] || { echo "Expected regular Conn Server binary" >&2; exit 2; }
  /usr/bin/env -i HOME=/nonexistent PATH=/bin /opt/orbit-runtime/bin/node \
    "$server/tools/upkeep/claude-proof.mjs" --parse-observations "$@" > "$parsed_file"

  local downloads=$stage/downloads
  /usr/bin/mkdir "$downloads"
  declare -A downloaded=()
  local -a parsed_args=(./conn-server)
  local role ver integrity url dest
  while IFS=$'\t' read -r role ver integrity url; do
    [[ -n $role && -n $ver && -n $integrity && -n $url ]] || { echo "Malformed observation entry" >&2; exit 2; }
    dest="$downloads/$role.tgz"
    if [[ -n ${downloaded[$url]-} ]]; then
      /usr/bin/install -m 600 -- "${downloaded[$url]}" "$input/$role.tgz"
    else
      /usr/bin/env -i HOME=/nonexistent PATH=/usr/bin:/bin "${curl_proxy_env[@]}" \
        /usr/bin/curl -qfsSL --retry 2 --max-time 180 "$url" -o "$dest"
      downloaded[$url]=$dest
      /usr/bin/install -m 600 -- "$dest" "$input/$role.tgz"
    fi
    parsed_args+=("$ver" "$integrity" "$role.tgz")
  done < "$parsed_file"
  [[ ${#parsed_args[@]} == 13 ]] || { echo "Expected 4 observation entries" >&2; exit 2; }
  /usr/bin/install -m 700 -- "$conn_server_bin" "$input/conn-server"
  args=("${parsed_args[@]}")
}

mode=()
args=()
if [[ ${1-} == --self-test && $# == 1 ]]; then
  mode=(--self-test)
elif [[ ${1-} == --from-state && $# == 3 ]]; then
  [[ -f $2 && ! -L $2 ]] || { echo "Expected regular provider-releases state file" >&2; exit 2; }
  /usr/bin/install -m 600 -- "$2" "$stage/state.json"
  fetch_from_observations "$3" --state "$stage/state.json"
elif [[ ${1-} == --from-rerun && $# == 4 ]]; then
  [[ -r $2 && -r $3 ]] || { echo "Expected readable rerun JSON inputs" >&2; exit 2; }
  /bin/cat -- "$2" > "$stage/rerun-cli.json"
  /bin/cat -- "$3" > "$stage/rerun-sdk.json"
  fetch_from_observations "$4" --rerun "$stage/rerun-cli.json" "$stage/rerun-sdk.json"
elif [[ ${1-} == --model && ${3-} == --efforts && ${5-} == --default-effort && $# == 13 ]]; then
  for file in "$7" "${10}" "${13}"; do
    [[ -f $file && ! -L $file ]] || { echo "Expected regular input files" >&2; exit 2; }
  done
  /usr/bin/install -m 700 -- "$7" "$input/conn-server"
  /usr/bin/install -m 600 -- "${10}" "$input/cli.tgz"
  /usr/bin/install -m 600 -- "${13}" "$input/sdk.tgz"
  mode=(--model "$2" "$4" "$6")
  args=(./conn-server "$8" "$9" cli.tgz "${11}" "${12}" sdk.tgz)
elif [[ $# == 13 ]]; then
  for file in "$1" "$4" "$7" "${10}" "${13}"; do
    [[ -f $file && ! -L $file ]] || { echo "Expected regular input files" >&2; exit 2; }
  done
  /usr/bin/install -m 700 -- "$1" "$input/conn-server"
  /usr/bin/install -m 600 -- "$4" "$input/cli-control.tgz"
  /usr/bin/install -m 600 -- "$7" "$input/cli-candidate.tgz"
  /usr/bin/install -m 600 -- "${10}" "$input/sdk-control.tgz"
  /usr/bin/install -m 600 -- "${13}" "$input/sdk-candidate.tgz"
  args=(
    ./conn-server
    "$2" "$3" cli-control.tgz
    "$5" "$6" cli-candidate.tgz
    "$8" "$9" sdk-control.tgz
    "${11}" "${12}" sdk-candidate.tgz
  )
else
  echo "See tools/upkeep/claude-proof.sh --help" >&2
  exit 2
fi

cd "$server"
/usr/bin/cp --parents --no-dereference \
  tools/upkeep/claude-proof.mjs \
  tools/model-catalog.mjs \
  tools/project-id.mjs \
  tools/sealed-env.mjs \
  crates/conn-mcp/tools/mcp-client.mjs \
  helpers/sdk-host/index.mjs \
  helpers/sdk-host/drivers/claude.mjs \
  helpers/sdk-host/package.json \
  helpers/sdk-host/.npmrc \
  "$input"

# No input paths or archive bytes reach a privileged extractor. The only host
# mounts in the new root are the null, zero and random devices. PID 1 owns the proof.
setup='
  /usr/sbin/ip link set lo up
  /usr/bin/mount -t tmpfs -o size=6G,nosuid,nodev,mode=755 tmpfs /mnt
  cd /mnt
  umask 022
  /usr/bin/mkdir bin lib64 dev proc tmp
  /usr/bin/chown 60001:60001 tmp
  /usr/bin/cp -L /usr/bin/{setpriv,tar,gzip,git,ps,cat,touch,sleep,env} bin/
  /usr/bin/cp -L /bin/bash bin/bash
  /usr/bin/cp -L /usr/bin/dash bin/sh
  /usr/bin/cp -L /opt/orbit-runtime/bin/node bin/node
  /usr/bin/cp -L /lib64/ld-linux-x86-64.so.2 lib64/
  /usr/bin/mkdir -p lib/x86_64-linux-gnu
  libs=(libacl.so.1 libcap-ng.so.0 libc.so.6 libdl.so.2 libgcc_s.so.1 libm.so.6
        libpcre2-8.so.0 libproc2.so.0 libpthread.so.0 librt.so.1 libselinux.so.1
        libstdc++.so.6 libsystemd.so.0 libtinfo.so.6 libz.so.1)
  for lib in "${libs[@]}"; do
    /usr/bin/cp -L "/usr/lib/x86_64-linux-gnu/$lib" lib/x86_64-linux-gnu/
  done
  for device in null urandom zero; do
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
  exec /bin/node tools/upkeep/claude-proof.mjs "$@" </dev/null
'
status=0
/usr/bin/tar -C "$input" -cf - . |
  /usr/bin/sudo -n /usr/bin/unshare --mount --propagation private --net --ipc --uts --pid --fork --kill-child \
    /usr/bin/env -i HOME=/nonexistent PATH=/bin PROOF_CANARY="$stage/canary" \
    /bin/bash --noprofile --norc -euc "$setup" setup "$inside" proof "${mode[@]}" "${args[@]}" || status=$?
[[ $(<"$stage/canary") == outside ]] || { echo "External canary changed" >&2; exit 2; }
case $status in
  0) exit 0 ;;
  10) exit 1 ;; # Matrix completed with one or more integration/assertion failures.
  *) exit 2 ;;
esac
