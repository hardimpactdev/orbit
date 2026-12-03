#!/usr/bin/env bash
set -Eeuo pipefail
trap 'printf "task-guard launch line %s\n" "$LINENO" >&2' ERR
umask 077
base=$1 owner=$2 bundle=$3 group=$4
readlink /proc/self/ns/pid | runuser -u orbit -- tee "$base/namespace" >/dev/null
mount --make-rprivate /
mount -t tmpfs -o mode=0755 task-guard-run /run
mount -t tmpfs -o mode=1777 task-guard-tmp /tmp
mount --bind "$group" /sys/fs/cgroup
mkdir "$base/overlay"
for path in etc var; do
    mkdir -p "$base/overlay/$path/work"
    install -d -o root -g root -m "$(stat -c %a "/$path")" "$base/overlay/$path/upper"
    mount -t overlay "task-guard-$path" -o "lowerdir=/$path,upperdir=$base/overlay/$path/upper,workdir=$base/overlay/$path/work" "/$path"
done
install -d -m 0755 /run/sshd /etc/orbit/swamp-role-worker /etc/orbit/agent /etc/orbit/executor /var/lib/orbit/executor
mount -t tmpfs -o mode=0755 task-guard-router-config /etc/orbit/executor
mount -t tmpfs -o mode=0755 task-guard-router-journal /var/lib/orbit/executor
install -d -m 0755 -o orbit -g orbit /run/orbit
install -o orbit -g orbit -m 0600 "$base/id" /etc/orbit/swamp-role-worker/ssh-identity
mount --bind "$base/ssh" /home/orbit/.ssh
mount -t tmpfs -o mode=0700,uid="$(id -u orbit)",gid="$(id -g orbit)" task-guard-home /home/orbit/.orbit
printf '127.0.0.1 localhost\n10.44.0.1 gateway.orbit\n127.0.0.4 swamp.orbit\n' >"$base/hosts"
chmod 0644 "$base/hosts"
mount --bind "$base/hosts" /etc/hosts

ip link set lo up
ip netns add witness
ip link add orbit type veth peer name witness0
ip link set witness0 netns witness
ip address add 10.44.0.3/24 dev orbit
ip link set orbit up
ip netns exec witness ip link set lo up
ip netns exec witness ip address add 10.44.0.1/24 dev witness0
ip netns exec witness ip address add 10.44.0.130/24 dev witness0
ip netns exec witness ip link set witness0 up
ip netns exec witness sysctl -qw net.ipv4.ip_unprivileged_port_start=0
ip netns exec witness readlink /proc/self/ns/net | runuser -u orbit -- tee "$base/witness-namespace" >/dev/null

cat >"$base/sshd.conf" <<SSHD
ListenAddress 10.44.0.3
Port 22
HostKey $base/host
PidFile /run/sshd/task-guard.pid
AuthorizedKeysFile $base/id.pub
UsePAM yes
PasswordAuthentication no
KbdInteractiveAuthentication no
Subsystem sftp internal-sftp
LogLevel ERROR
PermitRootLogin no
AllowUsers orbit
SSHD

cat >/etc/systemd/system/task-guard-fixture.target <<'TARGET'
[Unit]
Description=Disposable AI Router task guard proof
DefaultDependencies=no
Wants=task-guard-fixture.service
TARGET
budget=515
if [[ -f $bundle/forwarder-agent-node.sh ]]; then budget=1020; fi
cat >/etc/systemd/system/task-guard-fixture.service <<UNIT
[Unit]
Description=Disposable AI Router task guard runtime
DefaultDependencies=no
[Service]
Type=oneshot
ExecStart=/bin/bash $bundle/runtime.sh $base $owner $bundle
TimeoutStartSec=$budget
StandardOutput=append:$base/runtime.log
StandardError=inherit
UNIT

export container=lxc
exec /usr/lib/systemd/systemd --system --unit=task-guard-fixture.target --log-target=console --log-level=warning
