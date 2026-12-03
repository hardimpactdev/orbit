#!/usr/bin/env bash
# The outer process owns the cgroup so cleanup survives namespace exit.
set -euo pipefail
bundle=$1 base=$2 owner=$3
parent=$(sed -n 's/^0:://p' /proc/self/cgroup)
group="/sys/fs/cgroup${parent%/}/${base##*/}"
mkdir "$group"
printf '%s\n' "$group" | runuser -u orbit -- tee "$base/cgroup" >/dev/null
cleanup() {
    local status=$?
    trap - EXIT
    printf 1 >"$group/cgroup.kill"
    find "$group" -depth -type d -exec rmdir {} +
    test ! -e "$group"
    exit "$status"
}
trap cleanup EXIT
trap 'exit 143' TERM
trap 'exit 130' INT
for node in 2 3 4; do mkdir "$group/member-$node"; done
bash -c '
    echo $$ >"$1/cgroup.procs"
    export FLEET_CGROUP=$1
    shift
    exec unshare --net --mount --pid --fork --mount-proc --kill-child "$@"
' _ "$group" bash "$bundle/fleet.sh" "$bundle" "$base" "$owner"
