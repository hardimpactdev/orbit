#!/usr/bin/env bash
set -euo pipefail
umask 077
bundle=$1 base=$2 owner=$3
mark() { runuser -u orbit -- tee "$base/checkpoint" <<<"$1" >/dev/null; }
readlink /proc/self/ns/pid | runuser -u orbit -- tee "$base/namespace" >/dev/null
mount --make-rprivate /
mount -t tmpfs -o mode=1777 tmpfs /tmp
sysctl -qw net.ipv4.ip_unprivileged_port_start=0
mark private-network
bash "$bundle/network.sh" /tmp
runuser -u orbit -- ssh-keygen -q -t ed25519 -N '' -f "$base/id"
mark member-runtime
# Each member has a distinct sshd, system manager, filesystem state and network.
for node in 2 3 4; do
    read -r pid <"/tmp/node-$node.pid"
    mkdir "/tmp/node-$node"
    bash -c '
        echo $$ >"$FLEET_CGROUP/member-$1/cgroup.procs"
        exec nsenter -t "$2" -n unshare --mount --pid --cgroup --fork --mount-proc --kill-child \
            bash "$3/member.sh" "$4" "$1" "$3"
    ' _ "$node" "$pid" "$bundle" "$base" >"$base/node-$node.log" 2>&1 &
done
for node in 2 3 4; do
    timeout 30 bash -c 'until [[ -f /tmp/node-$1/ready ]]; do sleep .2; done' _ "$node"
done
mark gateway-runtime
exec bash "$bundle/gateway.sh" "$bundle" "$base" "$owner"
