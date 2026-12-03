#!/usr/bin/env bash
# Caddy and the real host/Route executor live in a disposable target system manager.
set -euo pipefail
D=$1 T=$1/target
source "$D/env.sh"
echo $$ >"$T/pid"
until test -e "$T/go"; do sleep .05; done
ip link set lo up
ip addr add 10.231.0.2/30 dev vt
ip link set vt up

mkdir "$T/fs"
mount -t tmpfs -o mode=0700 tmpfs "$T/fs"
mkdir "$T/fs"/{upper,work,root}
M="$T/fs/root"
mount -t overlay overlay -o "lowerdir=/,upperdir=$T/fs/upper,workdir=$T/fs/work" "$M"
echo "$M" >"$T/root"
mount --rbind /dev "$M/dev"
mount -t tmpfs -o mode=1777 tmpfs "$M/dev/shm"
for dir in run tmp etc/orbit etc/caddy var/lib/orbit var/lib/caddy home/orbit etc/ssl/certs usr/local/share/ca-certificates; do
    mkdir -p "$M/$dir"
    mount -t tmpfs -o mode=0755 tmpfs "$M/$dir"
done
mkdir -p "$M/etc/orbit"/{executor,units} "$M/var/lib/orbit/executor" "$M/srv/route-proof"
mount -t tmpfs -o mode=0755 tmpfs "$M/srv/route-proof"
mkdir "$M/srv/route-proof"/{public,secondary}
mkdir -p "$M/dev/shm/orbit/hibernation" "$M/data/caddy/orbit/hibernation"
touch "$M/dev/shm/orbit/hibernation/app-instance-1.awake"
chown caddy:caddy "$M/data/caddy/orbit/hibernation" "$M/var/lib/caddy"
chown orbit:orbit "$M/home/orbit"
printf 'primary fixture bytes\n' >"$M/srv/route-proof/public/proof.txt"
printf 'secondary fixture bytes\n' >"$M/srv/route-proof/secondary/proof.txt"
chown -R orbit:orbit "$M/srv/route-proof"
install -m755 "$SPIKE_AGENT_BIN" "$M/usr/local/bin/orbit-agent"
install -m644 "$D/keys/gateway.pub" "$M/etc/orbit/executor/gateway.pub"
install -m644 "$D/ca/root.pem" "$M/usr/local/share/ca-certificates/orbit-managed-root-ca.crt"
chroot "$M" /usr/sbin/update-ca-certificates >"$T/trust.log" 2>&1
printf 'host\nroute\n' >"$M/etc/orbit/executor/enabled"
printf '2\n' >"$M/etc/orbit/executor/node"
printf '16\n' >"$M/etc/orbit/executor/restore-threads"
printf '{"url":"nats://10.231.0.1:14222"}\n' >"$M/etc/orbit/executor/nats.json"
printf '{\n    auto_https disable_certs\n}\n' >"$M/etc/caddy/Caddyfile"
chown root:caddy "$M/etc/caddy/Caddyfile"
chmod 0640 "$M/etc/caddy/Caddyfile"
cat >"$M/etc/orbit/units/proof.target" <<'UNIT'
[Unit]
Description=Route target manager
DefaultDependencies=no
UNIT
cat >"$M/etc/orbit/units/caddy.service" <<'UNIT'
[Unit]
Description=Caddy on the Route fixture
DefaultDependencies=no
[Service]
User=caddy
Group=caddy
AmbientCapabilities=CAP_NET_BIND_SERVICE
ExecStart=/usr/bin/caddy run --config /etc/caddy/Caddyfile
ExecReload=/usr/bin/caddy reload --config /etc/caddy/Caddyfile --force
UNIT
scope=/sys/fs/cgroup$(cut -d: -f3 /proc/self/cgroup)
[[ $scope == "/sys/fs/cgroup/system.slice/orbit-$(basename "$D").scope" ]]
mkdir "$scope/node"
(
    echo "$BASHPID" >"$scope/node/cgroup.procs"
    exec unshare --mount --pid --fork --cgroup --kill-child -- bash -ec '
        mount --make-rprivate /
        mount -t proc proc "$1/proc"
        mount -t sysfs -o ro sysfs "$1/sys"
        mount -t cgroup2 cgroup2 "$1/sys/fs/cgroup"
        export container=other SYSTEMD_UNIT_PATH=/etc/orbit/units SYSTEMD_GENERATOR_PATH=/dev/null SYSTEMD_LOG_TARGET=console
        exec chroot "$1" /lib/systemd/systemd --system --unit=proof.target --show-status=no
    ' _ "$M"
) >"$T/manager.log" 2>&1 &
launcher=$!
for _ in {1..100}; do test -S "$M/run/systemd/private" && break; sleep .1; done
pgrep -P "$launcher" -x systemd >"$T/manager.pid"
enter=(nsenter --target "$(cat "$T/manager.pid")" --mount --pid --cgroup --root --wdns=/ --)
"${enter[@]}" systemctl start caddy.service
"${enter[@]}" /usr/local/bin/orbit-agent execute serve >"$T/executor.log" 2>&1 &
touch "$T/ready"
wait
