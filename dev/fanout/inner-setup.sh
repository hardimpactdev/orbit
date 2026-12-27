#!/usr/bin/env bash
# The inner fleet of a base: the containers gateway, app-dev and app-prod on network oe-nested (dev/fanout/README.md).
# Runs as root in the base (orbit-base.sh installs it as /root/inner-setup.sh). Idempotent: it skips a container that
# exists, so to recreate a guest delete it (and its pool volume) first. The app nodes are fresh Ubuntu 26.04 servers
# with root login by key: node:add (fanout-fleet.py join) does the rest.
#
#   inner-setup.sh          create the missing guests and bootstrap gateway services
#   inner-setup.sh limits   set every existing guest's CPU, memory and swap limits to the table below (orbit-base.sh refresh)
set -euo pipefail

# The guests: name, address, CPUs, memory, swap, kind. app-prod holds a production Instance's release containers, each
# limited to 8 GiB. Orbit's capacity check admits a deploy beside a running live release only with 2 x 8 GiB (preparation
# and candidate) + 8 GiB (what live may still grow to) + 1 GiB available, so app-prod gets 28 GiB: 25 GiB for the check
# and room for its own services. Limits are ceilings, not reservations: an idle clone holds a few GiB.
GUESTS="gateway 10.232.2.11 2 4GiB 4GiB gw
app-dev 10.232.2.12 2 5GiB 5GiB app
app-prod 10.232.2.13 2 28GiB 5GiB app"
# A for loop, not `while read`: incus reads standard input.
mapfile -t ROWS <<<"$GUESTS"

if [ "${1:-}" = limits ]; then
  for row in "${ROWS[@]}"; do
    read -r n _ cpu mem swap _ <<<"$row"
    incus info "$n" >/dev/null 2>&1 || { echo "inner-setup: no guest $n" >&2; exit 1; }
    for kv in limits.cpu=$cpu limits.memory=$mem limits.memory.swap=$swap; do
      [ "$(incus config get "$n" "${kv%%=*}")" = "${kv#*=}" ] && continue
      incus config set "$n" "$kv" </dev/null
      echo "$n: $kv"
    done
  done
  exit 0
fi
[ $# -eq 0 ] || { echo "usage: inner-setup.sh [limits]" >&2; exit 2; }
KEY=/home/agent/.ssh/orbit-fleet
if [ ! -f "$KEY" ]; then
  install -d -m 700 -o agent -g agent /home/agent/.ssh
  su - agent -c "ssh-keygen -q -t ed25519 -N '' -C orbit-fleet@orbit-base -f $KEY"
fi
PUB=$(cat "$KEY.pub")
if ! incus storage show inner >/dev/null 2>&1; then
  mountpoint -q /srv/inner-pool || { echo "inner-setup: /srv/inner-pool is not mounted" >&2; exit 1; }
  # Use a subdirectory subvolume (/srv/inner-pool/pool) so nested Incus creates it directly instead of
  # inspecting the mount root with `btrfs subvolume list -o` (which requires initial-userns CAP_SYS_ADMIN).
  incus storage create inner btrfs source=/srv/inner-pool/pool </dev/null
fi
incus network show oe-nested >/dev/null 2>&1 || incus network create oe-nested ipv4.address=10.232.2.1/24 ipv4.nat=true ipv6.address=none raw.dnsmasq=no-resolv </dev/null
install -d -m 755 -o 1000000 -g 1000000 /srv/orbit-runtime /srv/orbit-agent
# Inner guests always use the container's oe-nested gateway as their proxy, which fanout-inner-proxy.service DNATs to
# the host's orbitinst0 proxy. That avoids any collision with a nested Instance host's 10.253.0.0/16 bridges on any host.
PROXY=http://10.232.2.1:3128
NOPROXY=localhost,127.0.0.1,::1,10.232.2.0/24
mk() { # name ip cpu mem swap kind
  n=$1
  incus info "$n" >/dev/null 2>&1 && { echo "$n exists"; return; }
  cat > "/tmp/ci-$n.yaml" <<CI
#cloud-config
bootcmd:
- mkdir -p /etc/apparmor.d/disable
- ln -sf /etc/apparmor.d/wg /etc/apparmor.d/disable/wg
- ln -sf /etc/apparmor.d/wg-quick /etc/apparmor.d/disable/wg-quick
users: []
disable_root: false
apt:
  http_proxy: $PROXY
  https_proxy: $PROXY
package_update: true
packages:
- openssh-server
CI
  if [ "$6" = gw ]; then
    cat >> "/tmp/ci-$n.yaml" <<CI
- curl
- ca-certificates
- python3
CI
  fi
  cat >> "/tmp/ci-$n.yaml" <<CI
write_files:
# As a stock Ubuntu cloud image: password login off in a drop-in, so the packaged sshd_config (with its Include) stays.
- path: /etc/ssh/sshd_config.d/60-cloudimg-settings.conf
  content: |
    PasswordAuthentication no
# Services get the proxy too (systemd does not pass the container environment on).
- path: /etc/systemd/system.conf.d/90-fleet-proxy.conf
  content: |
    [Manager]
    DefaultEnvironment="HTTP_PROXY=$PROXY" "HTTPS_PROXY=$PROXY" "NO_PROXY=$NOPROXY" "http_proxy=$PROXY" "https_proxy=$PROXY" "no_proxy=$NOPROXY"
# The guests share the base's inner volume: an unbounded journal fills it, and NATS JetStream stops below 512 MiB free.
# fanout-common.sh (JOURNALD_CAP_SH) keeps the same file in an existing guest.
- path: /etc/systemd/journald.conf.d/10-orbit-size.conf
  content: |
    [Journal]
    SystemMaxUse=100M
# Nested Incus cannot load AppArmor profiles: run it without them, as Orbit's instance-fleet-node.yml does.
- path: /etc/systemd/system/incus.service.d/50-orbit-nested.conf
  content: |
    [Service]
    Environment=INCUS_SECURITY_APPARMOR=false
- path: /root/.ssh/authorized_keys
  permissions: '0600'
  content: |
    $PUB
CI
  if [ "$6" = gw ]; then
    cat >> "/tmp/ci-$n.yaml" <<CI
# Explicit Hub egress drop-in (same file orbit-base.sh refresh maintains).
- path: /etc/systemd/system/orbit-hub.service.d/orbit-egress-proxy.conf
  permissions: '0644'
  content: |
    # Managed by Orbit fan-out: inner Hub egress through the fleet proxy.
    [Service]
    Environment="HTTP_PROXY=$PROXY"
    Environment="HTTPS_PROXY=$PROXY"
    Environment="NO_PROXY=$NOPROXY"
    Environment="http_proxy=$PROXY"
    Environment="https_proxy=$PROXY"
    Environment="no_proxy=$NOPROXY"
CI
  fi
  incus init images:ubuntu/26.04/cloud "$n" -s inner --no-profiles \
    -c boot.autostart=true -c security.nesting=true \
    -c "limits.cpu=$3" -c "limits.memory=$4" -c "limits.memory.swap=$5" \
    -c "environment.HTTP_PROXY=$PROXY" -c "environment.HTTPS_PROXY=$PROXY" -c "environment.NO_PROXY=$NOPROXY" \
    -c "environment.http_proxy=$PROXY" -c "environment.https_proxy=$PROXY" -c "environment.no_proxy=$NOPROXY" \
    -c "user.orbit.role=$n" </dev/null
  incus config set "$n" cloud-init.user-data - < "/tmp/ci-$n.yaml"
  rm -f "/tmp/ci-$n.yaml"
  incus config device add "$n" eth0 nic network=oe-nested name=eth0 "ipv4.address=$2" </dev/null
  if [ "$6" = app ]; then
    incus config set "$n" security.syscalls.intercept.mknod=true security.syscalls.intercept.setxattr=true </dev/null
    incus config device add "$n" apparmor-off disk source=/etc/orbit/apparmor-off path=/sys/module/apparmor/parameters/enabled readonly=true </dev/null
    # A nested node's Instance host needs a btrfs mount for its Incus pool (crates/agent roles/instances.rs).
    pool=$([ "$n" = app-prod ] && echo release-pool || echo instance-pool)
    incus storage volume create inner "$n-$pool" </dev/null 2>/dev/null || true
    incus config device add "$n" "$pool" disk pool=inner "source=$n-$pool" "path=/var/lib/orbit/$pool" </dev/null
  fi
  # Only the gateway runs from the base's folders: the runtime (Hub and NATS) and the agent folder node:add copies
  # the agent from. App nodes fill their own /opt/orbit-agent and /opt/orbit-runtime, as real nodes do.
  if [ "$6" != app ]; then
    incus config device add "$n" runtime disk source=/srv/orbit-runtime path=/opt/orbit-runtime readonly=true shift=false </dev/null
    incus config device add "$n" agent disk source=/srv/orbit-agent path=/opt/orbit-agent readonly=true shift=false </dev/null
  fi
  incus start "$n" </dev/null
  echo "waiting for cloud-init in $n..."
  rc=0
  incus exec "$n" -- cloud-init status --wait >/dev/null 2>&1 </dev/null || rc=$?
  [ "$rc" = 0 ] || [ "$rc" = 2 ] || { echo "inner-setup: cloud-init failed in $n (exit $rc)" >&2; exit 1; }
  # journald started before cloud-init wrote its size cap.
  incus exec "$n" -- systemctl restart systemd-journald </dev/null
  if [ "$6" = app ]; then
    incus exec "$n" -- sh -c 'test -f /etc/ssh/ssh_host_ed25519_key.pub && (systemctl is-active -q ssh || systemctl is-active -q ssh.socket)' </dev/null \
      || { echo "inner-setup: sshd or host key not ready in $n" >&2; exit 1; }
  else
    incus exec "$n" -- sh -c 'command -v curl >/dev/null && command -v python3 >/dev/null' </dev/null \
      || { echo "inner-setup: curl/python3 not installed in $n" >&2; exit 1; }
  fi
}

bootstrap_hub() {
  # Idempotent setup of system users, SSH key, NATS config, hub.env and systemd units in gateway.
  incus exec gateway -- sh -s <<'GW'
set -eu
id -u nats >/dev/null 2>&1 || useradd --system --no-create-home --shell /usr/sbin/nologin nats
id -u orbit-hub >/dev/null 2>&1 || useradd --system --no-create-home --shell /usr/sbin/nologin orbit-hub
install -d -m 0750 -o orbit-hub -g orbit-hub /var/lib/orbit
install -d -m 0700 -o nats -g nats /var/lib/nats
install -d -m 0750 -o root -g nats /etc/nats
install -d -m 0755 /etc/orbit /etc/systemd/system/orbit-hub.service.d
install -d -m 0700 -o orbit-hub -g orbit-hub /etc/orbit/ssh
if [ ! -f /etc/nats/nats.conf ]; then
  cat > /etc/nats/nats.conf <<'CONF'
listen: 0.0.0.0:4222
jetstream {
  store_dir: "/var/lib/nats"
}
CONF
  chown root:nats /etc/nats/nats.conf
  chmod 0640 /etc/nats/nats.conf
fi
if [ ! -f /etc/orbit/hub.env ]; then
  (umask 077; cat > /etc/orbit/hub.env <<'ENV'
ORBIT_DB=/var/lib/orbit/hub.db
ORBIT_LISTEN=0.0.0.0:8080
ORBIT_NATS_URL=nats://127.0.0.1:4222
ORBIT_SUBJECT_PREFIX=orbit
ORBIT_AGENT_NATS_URL=nats://10.232.2.11:4222
ORBIT_DOMAIN_SUFFIX=test
ORBIT_SERVING_NODE=gateway
ORBIT_SERVING_ADDRESS=10.232.2.11
ORBIT_WIREGUARD_CIDR=10.232.2.0/24
ORBIT_REALTIME_URL=wss://10.232.2.11:8443
ORBIT_NATS_WS_PEM=/etc/nats/ws.pem
ENV
  )
fi
cat > /etc/systemd/system/nats-server.service <<'UNIT'
[Unit]
Description=NATS Server (Orbit inner fleet)
After=network-online.target
Wants=network-online.target

[Service]
Type=simple
User=nats
Group=nats
ExecStart=/opt/orbit-runtime/current/bin/nats-server -c /etc/nats/nats.conf
Restart=always
RestartSec=2
LimitNOFILE=65536

[Install]
WantedBy=multi-user.target
UNIT
cat > /etc/systemd/system/orbit-hub.service <<'UNIT'
[Unit]
Description=Orbit Hub (inner fleet)
After=network-online.target nats-server.service
Wants=nats-server.service

[Service]
Type=simple
User=orbit-hub
Group=orbit-hub
EnvironmentFile=/etc/orbit/hub.env
StateDirectory=orbit
ExecStart=/opt/orbit-runtime/current/bin/orbit-hub
Restart=always
RestartSec=2
ProtectSystem=strict
ReadWritePaths=/tmp

[Install]
WantedBy=multi-user.target
UNIT
printf '[Unit]\nStartLimitIntervalSec=0\n\n[Service]\nReadWritePaths=/tmp\n' > /etc/systemd/system/orbit-hub.service.d/zz-fanout-start-limit.conf
systemctl daemon-reload
systemctl enable --quiet nats-server.service orbit-hub.service
GW
  incus file push "$KEY" gateway/etc/orbit/ssh/hub --mode 0600 </dev/null
  incus file push "$KEY.pub" gateway/etc/orbit/ssh/hub.pub --mode 0644 </dev/null
  incus exec gateway -- chown orbit-hub:orbit-hub /etc/orbit/ssh/hub /etc/orbit/ssh/hub.pub </dev/null
}

for row in "${ROWS[@]}"; do
  # shellcheck disable=SC2086 # the table's fields
  mk $row </dev/null
done
bootstrap_hub
incus list -c ns4 -f csv
