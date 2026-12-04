#!/usr/bin/env bash
set -Eeuo pipefail
trap 'printf "model-forwarder fixture: agent-node-line-%s\n" "$LINENO" >&2' ERR
umask 077
mode=$1 base=$2 owner=$3 bundle=$4
[[ $base =~ ^/home/orbit/task-guard-[A-Za-z0-9]{8}/legs/(stock-php|rust)$ ]]
[[ $owner == stock-php || $owner == rust ]]
[[ $bundle == "${base%/legs/*}/bundle" ]]
[[ -f $base/namespace && -f $base/host && -f $base/id.pub ]]

case "$mode" in
    start)
        # Run before the router starts its network services. The same LAN still
        # reaches the router through the interface its stock UFW rules name.
        [[ $(readlink /proc/self/ns/pid) == "$(<"$base/namespace")" ]]
        ip link set orbit down
        ip address del 10.44.0.3/24 dev orbit
        ip link set orbit name witness-port
        ip link add orbit type bridge
        if [[ -w /proc/sys/net/bridge/bridge-nf-call-iptables ]]; then
            sysctl -qw net.bridge.bridge-nf-call-iptables=0
        fi
        ip link set witness-port master orbit up
        ip address add 10.44.0.3/24 dev orbit
        ip link set orbit up
        ip netns add forwarder
        ip link add forwarder-port type veth peer name orbit netns forwarder
        ip link set forwarder-port master orbit up
        ip netns exec forwarder ip address add 10.44.0.4/24 dev orbit
        ip netns exec forwarder ip link set orbit up
        ip netns exec forwarder ip link set lo up
        ip netns exec forwarder ip link add witnessbr type bridge
        ip netns exec forwarder ip address add 10.77.0.1/24 dev witnessbr
        ip netns exec forwarder ip link set witnessbr up
        ip netns exec forwarder sysctl -qw net.ipv4.ip_forward=1
        ip netns exec forwarder readlink /proc/self/ns/net | runuser -u orbit -- tee "$base/forwarder-network" >/dev/null

        # Put the second systemd under the same disposable outer fixture, in
        # its own delegated cgroup subtree and private mount namespace.
        parent=$(sed -n 's/^0:://p' /proc/self/cgroup)
        group="/sys/fs/cgroup${parent%/}/forwarder-node"
        mkdir "$group"
        # Enter only the network namespace. The ip netns exec mount overlay
        # replaces /sys and hides the disposable cgroup subtree.
        nsenter --net=/run/netns/forwarder -- bash -ec '
            if [[ ! -w $1/cgroup.procs ]]; then
                printf "model-forwarder fixture: agent-cgroup-unavailable\n" >&2
                exit 1
            fi
            echo $$ >"$1/cgroup.procs"
            exec unshare --pid --mount --cgroup --fork --mount-proc --kill-child \
                bash "$4/forwarder-agent-node.sh" namespace "$2" "$3" "$4" "$1"
        ' _ "$group" "$base" "$owner" "$bundle" >"$base/forwarder-systemd.log" 2>&1 &
        launcher=$!
        for attempt in {1..120}; do
            if [[ -f $base/forwarder.ready && -r /proc/$launcher/task/$launcher/children ]]; then
                read -r leader _ <"/proc/$launcher/task/$launcher/children" || true
                if [[ ${leader:-} =~ ^[1-9][0-9]*$ && -r /proc/$leader/ns/pid ]]; then
                    printf '%s\n' "$leader" >"$base/forwarder.leader"
                    readlink "/proc/$leader/ns/pid" | runuser -u orbit -- tee "$base/forwarder-namespace" >/dev/null
                    exit 0
                fi
            fi
            kill -0 "$launcher"
            sleep .25
        done
        exit 1
        ;;
    namespace)
        group=$5
        [[ $(readlink /proc/self/ns/pid) != "$(<"$base/namespace")" ]]
        [[ $(readlink /proc/self/ns/net) == "$(<"$base/forwarder-network")" ]]
        mount --make-rprivate /
        mount -t tmpfs -o mode=0755 forwarder-run /run
        mount -t tmpfs -o mode=1777 forwarder-tmp /tmp
        mount --bind "$group" /sys/fs/cgroup
        mkdir "$base/forwarder-overlay"
        for path in etc var; do
            mkdir -p "$base/forwarder-overlay/$path/work"
            install -d -o root -g root -m "$(stat -c %a "/$path")" "$base/forwarder-overlay/$path/upper"
            mount -t overlay "forwarder-$path" \
                -o "lowerdir=/$path,upperdir=$base/forwarder-overlay/$path/upper,workdir=$base/forwarder-overlay/$path/work" "/$path"
        done
        # SSH and sudo PAM load the fleet egress proxy. The stock curl checks use
        # disposable private destinations and must reach this Node's own bridge.
        sed -i '/^[[:space:]]*\(no_proxy\|NO_PROXY\)[[:space:]]*=/d' /etc/environment
        local_networks='localhost,127.0.0.1,10.44.0.0/24,10.77.0.0/24,169.254.0.0/16'
        printf 'no_proxy=%s\nNO_PROXY=%s\n' "$local_networks" "$local_networks" >>/etc/environment
        install -d -m 0755 /run/sshd /etc/orbit/agent /etc/orbit/executor /var/lib/orbit/executor
        install -d -m 0755 -o orbit -g orbit /run/orbit
        mount -t tmpfs -o mode=0755 forwarder-executor-config /etc/orbit/executor
        mount -t tmpfs -o mode=0755 forwarder-executor-journal /var/lib/orbit/executor
        cat >/etc/systemd/system/model-forwarder-fixture.target <<'TARGET'
[Unit]
Description=Disposable model forwarder Node
DefaultDependencies=no
Wants=model-forwarder-fixture.service
TARGET
        cat >/etc/systemd/system/model-forwarder-fixture.service <<UNIT
[Unit]
Description=Disposable model forwarder Node runtime
DefaultDependencies=no
[Service]
Type=oneshot
RemainAfterExit=yes
ExecStart=/bin/bash $bundle/forwarder-agent-node.sh runtime $base $owner $bundle
TimeoutStartSec=40
StandardOutput=append:$base/forwarder-runtime.log
StandardError=inherit
UNIT
        export container=lxc
        exec /usr/lib/systemd/systemd --system --unit=model-forwarder-fixture.target --log-target=console --log-level=warning
        ;;
    runtime)
        [[ $(readlink /proc/self/ns/pid) != "$(<"$base/namespace")" ]]
        [[ $(readlink /proc/self/ns/net) == "$(<"$base/forwarder-network")" ]]
        sed 's/ListenAddress 10\.44\.0\.3/ListenAddress 10.44.0.4/' "$base/sshd.conf" >"$base/forwarder-sshd.conf"
        openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -days 1 -subj /CN=fixture-gateway \
            -out /etc/orbit/agent/ca.pem -keyout /run/forwarder-gateway.key >/dev/null 2>&1
        chmod 0644 /etc/orbit/agent/ca.pem
        rm /run/forwarder-gateway.key
        systemctl start systemd-user-sessions.service
        (umask 022; /usr/sbin/sshd -f "$base/forwarder-sshd.conf" -E "$base/forwarder-sshd.log")
        ufw --force reset >/dev/null
        ufw allow in on orbit to 10.44.0.4 port 22 proto tcp >/dev/null
        ufw --force enable >/dev/null
        touch "$base/forwarder.ready"
        ;;
    executor|verify)
        [[ $(readlink /proc/self/ns/pid) == "$(<"$base/namespace")" ]]
        read -r leader <"$base/forwarder.leader"
        [[ $leader =~ ^[1-9][0-9]*$ ]]
        [[ $(readlink "/proc/$leader/ns/pid") == "$(<"$base/forwarder-namespace")" ]]
        [[ $(readlink "/proc/$leader/ns/net") == "$(<"$base/forwarder-network")" ]]
        if [[ $mode == verify ]]; then
            exec nsenter --target "$leader" --pid --mount --net -- bash "$bundle/forwarder-host-check.sh" "${5:-apply}"
        fi
        [[ $owner == rust && -f $base/keys/public ]]
        exec nsenter --target "$leader" --pid --mount --net -- bash -ec '
            printf "3\n" >/etc/orbit/executor/node
            printf "host\nfirewall\n" >/etc/orbit/executor/enabled
            printf "16\n" >/etc/orbit/executor/restore-threads
            install -m 0644 "$1/keys/public" /etc/orbit/executor/gateway.pub
            printf "{\"url\":\"nats://10.44.0.1:14222\"}\n" >/etc/orbit/executor/nats.json
            umask 022
            exec "$2/agent" execute serve
        ' _ "$base" "$bundle"
        ;;
    *) exit 2 ;;
esac
