#!/usr/bin/env bash
set -euo pipefail
umask 077
base=$1 node=$2 bundle=$3
state="/tmp/node-$node"
mount --make-rprivate /
mount --bind "$FLEET_CGROUP/member-$node" /sys/fs/cgroup
# Copy-up keeps package and service changes confined to the member.
for path in etc var usr; do
    mkdir "$state/$path-upper" "$state/$path-work"
    chmod --reference="/$path" "$state/$path-upper"
    mount -t overlay overlay -o "lowerdir=/$path,upperdir=$state/$path-upper,workdir=$state/$path-work" "/$path"
done
mount -t tmpfs -o mode=0755 tmpfs /run
mkdir -p /run/{lock,sshd}
# Remove inherited instance identity and trust from the private copy.
rm -rf /etc/orbit /etc/wireguard /etc/systemd/system
rm -f /usr/local/share/ca-certificates/orbit-managed-root-ca.crt
update-ca-certificates --fresh >/dev/null
install -d -m 0755 /etc/systemd/system
mkdir -p /etc/orbit/executor /var/lib/orbit/{executor,private-dns}
if [[ $node == 3 ]]; then
    install -m 0644 "$bundle/caddy_2.11.7_linux_amd64.deb" /var/cache/apt/archives/
fi
ssh-keygen -q -t ed25519 -N '' -f "$state/ssh"
install -o orbit -g orbit -m 0644 "$state/ssh.pub" "$base/node-$node.pub"
cat >"$state/sshd.conf" <<SSHD
ListenAddress 10.77.0.$node
HostKey $state/ssh
AuthorizedKeysFile /run/relocate-authorized
UsePAM yes
LogLevel VERBOSE
PasswordAuthentication no
PermitRootLogin no
AllowUsers orbit
Subsystem sftp internal-sftp
SSHD
install -m 0644 "$base/id.pub" /run/relocate-authorized
/usr/sbin/sshd -f "$state/sshd.conf" -E "$base/node-$node.log"
ufw --force reset
ufw allow in on orbit to "10.77.0.$node" comment orbit:wireguard-members
if [[ $node == 2 ]]; then
    ufw allow in proto tcp to any port 80 comment orbit:ingress-http
    ufw allow in proto tcp to any port 443 comment orbit:ingress-https
fi
ufw --force enable
install -d -m 0755 /etc/systemd/system/caddy.service.d
printf '[Unit]\nDefaultDependencies=no\n' >/etc/systemd/system/caddy.service.d/fixture.conf
cat >/etc/caddy/Caddyfile <<'CADDY'
# Managed by Orbit: Node Caddy build
{
    auto_https off
    persist_config off
}
CADDY
if [[ $node == 2 ]]; then
    printf '\n:80 {\n    respond "relocation source"\n}\n' >>/etc/caddy/Caddyfile
fi
cat >/etc/systemd/system/relocate-member.service <<UNIT
[Unit]
DefaultDependencies=no
[Service]
Type=oneshot
RemainAfterExit=yes
ExecStart=/bin/touch $state/ready
UNIT
cat >/etc/systemd/system/relocate-member.target <<'UNIT'
[Unit]
DefaultDependencies=no
Wants=relocate-member.service dbus.socket dbus.service
UNIT
if [[ $node == 2 ]]; then
    sed -i '/^Wants=/s/$/ caddy.service/' /etc/systemd/system/relocate-member.target
fi
for unit in dbus.socket dbus.service; do
    sed -e '/^Wants=sysinit.target/d' -e '/^After=sysinit.target/d' \
        "/usr/lib/systemd/system/$unit" >"/etc/systemd/system/$unit"
done
export container=lxc
exec /lib/systemd/systemd --system --unit=relocate-member.target --log-target=console --log-level=warning
