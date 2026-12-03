#!/usr/bin/env bash
# Run only under the disposable Gateway's PID and network namespaces.
# The Gateway owns the bridge. Each other member has its own network namespace.
set -euo pipefail

ip link set lo up
ip link add orbit type bridge
ip address add 10.77.0.1/24 dev orbit
ip link set orbit up

for node in 2 3 4; do
    unshare --net bash -c 'printf "%s\n" "$$" >"$1"; exec sleep infinity' _ "$1/node-$node.pid" &
    for _ in {1..50}; do
        [[ -s $1/node-$node.pid ]] && break
        sleep .1
    done
    read -r pid <"$1/node-$node.pid"
    ip link add "member$node" type veth peer name orbit netns "$pid"
    ip link set "member$node" master orbit
    ip link set "member$node" up
    nsenter -t "$pid" -n ip link set lo up
    nsenter -t "$pid" -n ip addr add "10.77.0.$node/24" dev orbit
    nsenter -t "$pid" -n ip link set orbit up
    timeout 6 bash -c 'until ping -c1 -W1 "$1" >/dev/null; do sleep .2; done' _ "10.77.0.$node"
    nsenter -t "$pid" -n timeout 6 bash -c 'until ping -c1 -W1 10.77.0.1 >/dev/null; do sleep .2; done'
done
