#!/usr/bin/env bash
# The prod-like inner nodes of the slice 6 prod-nodes proof, in a fan-out clone (root, next to gateway, app-dev, app-prod).
# Same recipe as the clone's /root/inner-setup.sh: Ubuntu 26.04 cloud, root login by the fleet key, the fleet proxy.
#   s6n-edge     10.232.2.21  ingress-like: the node's own Caddy (caddy.service) with public sites and their certificates
#   s6n-router   10.232.2.22  the old Router stand-in (HTTPS :443), Omega's app-prod Caddy stand-in (:8444), public DNS stub
#   s6n-edge2    10.232.2.23  a fresh node: the target of node:role:relocate ingress
#   s6n-services 10.232.2.24  services-like: the node's own Caddy with private .orbit sites on Orbit certificates
set -euo pipefail
KEY=/home/agent/.ssh/omega-fleet
PUB=$(cat $KEY.pub)
PROXY=http://10.232.2.1:3128
NOPROXY=localhost,127.0.0.1,::1,10.232.2.0/24
mk() { # name ip packages...
  local n=$1 ip=$2; shift 2
  incus info "$n" >/dev/null 2>&1 && { echo "$n exists"; return; }
  local pkgs=""
  for p in openssh-server "$@"; do pkgs+="- $p"$'\n'; done
  cat > "/tmp/ci-$n.yaml" <<CI
#cloud-config
users: []
disable_root: false
apt:
  http_proxy: $PROXY
  https_proxy: $PROXY
package_update: true
packages:
$pkgs
write_files:
- path: /etc/ssh/sshd_config.d/60-cloudimg-settings.conf
  content: |
    PasswordAuthentication no
- path: /etc/systemd/system.conf.d/90-fleet-proxy.conf
  content: |
    [Manager]
    DefaultEnvironment="HTTP_PROXY=$PROXY" "HTTPS_PROXY=$PROXY" "NO_PROXY=$NOPROXY" "http_proxy=$PROXY" "https_proxy=$PROXY" "no_proxy=$NOPROXY"
- path: /root/.ssh/authorized_keys
  permissions: '0600'
  content: |
    $PUB
CI
  incus init images:ubuntu/26.04/cloud "$n" -s inner --no-profiles \
    -c boot.autostart=true -c limits.cpu=1 -c limits.memory=1GiB \
    -c environment.HTTP_PROXY=$PROXY -c environment.HTTPS_PROXY=$PROXY -c environment.NO_PROXY=$NOPROXY \
    -c environment.http_proxy=$PROXY -c environment.https_proxy=$PROXY -c environment.no_proxy=$NOPROXY \
    -c user.omega.role="$n"
  incus config set "$n" cloud-init.user-data - < "/tmp/ci-$n.yaml"
  incus config device add "$n" eth0 nic network=oe-nested name=eth0 ipv4.address="$ip"
  incus start "$n"
}
mk s6n-edge 10.232.2.21 caddy
mk s6n-router 10.232.2.22 caddy dnsmasq-base
mk s6n-edge2 10.232.2.23
mk s6n-services 10.232.2.24 caddy python3
for n in s6n-edge s6n-router s6n-edge2 s6n-services; do
  incus exec "$n" -- cloud-init status --wait >/dev/null || true
done
incus list -c ns4 -f csv | grep s6n-
