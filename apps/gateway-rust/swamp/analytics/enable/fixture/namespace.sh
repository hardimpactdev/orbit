#!/usr/bin/env bash
set -Eeuo pipefail
trap 'printf "analytics launch line %s\n" "$LINENO" >&2' ERR
umask 077
base=$1 owner=$2 bundle=$3 group=$4
readlink /proc/self/ns/pid | runuser -u orbit -- tee "$base/namespace" >/dev/null
mount --make-rprivate /
mount -t tmpfs -o mode=0755 analytics-run /run
mount -t tmpfs -o mode=1777 analytics-tmp /tmp
mount -t tmpfs -o mode=0755 analytics-data /data
mount -t tmpfs -o mode=1777 analytics-shm /dev/shm
install -d -m 0755 /data/caddy /data/caddy/orbit /dev/shm/orbit
install -d -o caddy -g caddy -m 0755 /data/caddy/orbit/hibernation
install -d -o orbit -g orbit -m 0755 /dev/shm/orbit/hibernation
mount --bind "$group" /sys/fs/cgroup
mkdir "$base/overlay"
for path in etc usr var; do
    mkdir -p "$base/overlay/$path/work"
    install -d -o root -g root -m "$(stat -c %a "/$path")" "$base/overlay/$path/upper"
    mount -t overlay "analytics-$path" -o "lowerdir=/$path,upperdir=$base/overlay/$path/upper,workdir=$base/overlay/$path/work" "/$path"
done
mount -t tmpfs -o mode=0755 analytics-trust /etc/ssl/certs
install -d -m 0755 /run/sshd /run/php /etc/orbit/swamp-role-worker /etc/orbit/agent /etc/orbit/executor /var/lib/orbit/executor
install -d -m 0755 -o orbit -g orbit /run/orbit
install -o orbit -g orbit -m 0600 "$base/id" /etc/orbit/swamp-role-worker/ssh-identity
mount --bind "$base/ssh" /home/orbit/.ssh
ip link set lo up
sysctl -qw net.ipv4.ip_unprivileged_port_start=0
printf '127.0.0.1 localhost\n10.44.0.1 gateway.orbit analytics.orbit shop.fixture.test analytics.shop.fixture.test\n127.0.0.4 swamp.orbit\n127.0.0.7 reverb.orbit\n' >"$base/hosts"
chmod 0644 "$base/hosts"
mount --bind "$base/hosts" /etc/hosts
# PAM gives stock SSH commands the host proxy configuration. These private
# addresses exist only inside this namespace and must reach its local listeners.
python3 - <<'PYTHON'
from pathlib import Path

environment = Path("/etc/environment")
local = ("10.44.0.1", "gateway.orbit", "analytics.orbit", "swamp.orbit", "analytics.shop.fixture.test")
names = {"NO_PROXY", "no_proxy"}
seen = set()
updated = []
for line in environment.read_text().splitlines():
    name, separator, value = line.partition("=")
    if not separator or name.strip() not in names:
        updated.append(line)
        continue
    name = name.strip()
    seen.add(name)
    hosts = (host.strip() for host in value.strip().strip("\"'").split(","))
    merged = dict.fromkeys((*filter(None, hosts), *local))
    updated.append(f'{name}="{",".join(merged)}"')
for name in sorted(names - seen):
    updated.append(f'{name}="{",".join(local)}"')
environment.write_text("\n".join(updated) + "\n")
PYTHON

install -o root -g root -m 0755 "$bundle/docker/docker" /usr/bin/docker
install -o root -g root -m 0755 "$bundle/agent" /usr/local/bin/orbit-agent
mount -t tmpfs -o mode=0700,uid="$(id -u orbit)",gid="$(id -g orbit)" analytics-home /home/orbit/.orbit

cat >"$base/sshd.conf" <<SSHD
ListenAddress 10.44.0.1
Port 22
HostKey $base/host
PidFile /run/sshd/analytics.pid
AuthorizedKeysFile $base/id.pub
UsePAM yes
PasswordAuthentication no
KbdInteractiveAuthentication no
Subsystem sftp internal-sftp
LogLevel ERROR
PermitRootLogin no
AllowUsers orbit
SSHD

cat >/etc/systemd/system/analytics-fixture.target <<'TARGET'
[Unit]
Description=Disposable Analytics enable proof
DefaultDependencies=no
Wants=analytics-fixture.service
TARGET
cat >/etc/systemd/system/analytics-fixture.service <<UNIT
[Unit]
Description=Disposable Analytics enable runtime
DefaultDependencies=no
[Service]
Type=oneshot
ExecStart=/bin/bash $bundle/runtime.sh $base $owner $bundle
TimeoutStartSec=515
StandardOutput=append:$base/runtime.log
StandardError=inherit
UNIT

export container=lxc
exec /usr/lib/systemd/systemd --system --unit=analytics-fixture.target --log-target=console --log-level=warning
