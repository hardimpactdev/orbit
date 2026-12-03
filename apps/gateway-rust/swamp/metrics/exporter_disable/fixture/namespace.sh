#!/usr/bin/env bash
set -Eeuo pipefail
trap 'printf "metrics launch line %s\n" "$LINENO" >&2' ERR
umask 077
base=$1 owner=$2 bundle=$3 group=$4
readlink /proc/self/ns/pid | runuser -u orbit -- tee "$base/namespace" >/dev/null
mount --make-rprivate /
mount -t tmpfs -o mode=0755 metrics-run /run
mount -t tmpfs -o mode=1777 metrics-tmp /tmp
mount --bind "$group" /sys/fs/cgroup
mkdir "$base/overlay"
for path in etc usr var; do
    mkdir -p "$base/overlay/$path/work"
    install -d -o root -g root -m "$(stat -c %a "/$path")" "$base/overlay/$path/upper"
    mount -t overlay "metrics-$path" -o "lowerdir=/$path,upperdir=$base/overlay/$path/upper,workdir=$base/overlay/$path/work" "/$path"
done
install -d -m 0755 /run/php /etc/orbit/swamp-role-worker /etc/orbit/agent /etc/orbit/executor /var/lib/orbit/executor
install -d -m 0755 -o orbit -g orbit /run/orbit
install -o orbit -g orbit -m 0600 "$base/id" /etc/orbit/swamp-role-worker/ssh-identity
mount --bind "$base/ssh" /home/orbit/.ssh
ip link set lo up
sysctl -qw net.ipv4.ip_unprivileged_port_start=0
printf '127.0.0.1 localhost\n10.44.0.1 gateway.orbit\n127.0.0.4 swamp.orbit\n127.0.0.7 reverb.orbit\n' >"$base/hosts"
chmod 0644 "$base/hosts"
mount --bind "$base/hosts" /etc/hosts
python3 - <<'PYTHON'
from pathlib import Path

environment = Path("/etc/environment")
local = ("10.44.0.1", "gateway.orbit", "swamp.orbit", "reverb.orbit", "127.0.0.7")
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

cat >/etc/systemd/system/metrics-fixture.target <<'TARGET'
[Unit]
Description=Disposable Metrics exporter disable proof
DefaultDependencies=no
Wants=metrics-fixture.service
TARGET
cat >/etc/systemd/system/metrics-fixture.service <<UNIT
[Unit]
Description=Disposable Metrics exporter disable runtime
DefaultDependencies=no
[Service]
Type=oneshot
ExecStart=/bin/bash $bundle/runtime.sh $base $owner $bundle
TimeoutStartSec=210
StandardOutput=append:$base/runtime.log
StandardError=inherit
UNIT
exec /sbin/init --unit=metrics-fixture.target --log-target=null
