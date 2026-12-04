# Sourced in the disposable mount, network and PID namespaces.
mount -t tmpfs -o mode=0700 remove-wireguard /etc/wireguard
mount -t tmpfs -o mode=0755 remove-dnsmasq /etc/dnsmasq.d
touch "$base/overlay/dnsmasq.conf"
mount --bind "$base/overlay/dnsmasq.conf" /etc/dnsmasq.conf
install -d -m 0700 /etc/wireguard/orbit-peers.d
install -d -m 0755 /var/lib/orbit/private-dns /run/lock
ip addr add 127.0.0.2/32 dev lo
ip addr add 127.0.0.55/32 dev lo
wg genkey >/etc/wireguard/orbit.key
wg pubkey </etc/wireguard/orbit.key >"$base/hub.pub"
for peer in departing neighbor; do wg genkey | wg pubkey >"$base/$peer.pub"; done
chmod 0644 "$base/"{hub,departing,neighbor}.pub
printf '%s\n' 'no-resolv' 'no-hosts' 'listen-address=127.0.0.55' 'bind-interfaces' \
    'auth-zone=orbit,127.0.0.0/8' 'auth-server=ns.orbit,127.0.0.55' 'conf-dir=/etc/dnsmasq.d' >/etc/dnsmasq.conf
cat >/etc/systemd/system/wg-quick@orbit.service <<'UNIT'
[Unit]
DefaultDependencies=no
[Service]
Type=oneshot
RemainAfterExit=yes
ExecStart=/usr/bin/wg-quick up orbit
ExecStop=/usr/bin/wg-quick down orbit
[Install]
WantedBy=multi-user.target
UNIT
cat >/etc/systemd/system/dnsmasq.service <<'UNIT'
[Unit]
DefaultDependencies=no
[Service]
Type=exec
ExecStart=/usr/sbin/dnsmasq --keep-in-foreground --conf-file=/etc/dnsmasq.conf
UNIT
cat >/etc/systemd/system/orbit-private-dns.socket <<'UNIT'
[Unit]
DefaultDependencies=no
[Socket]
ListenDatagram=127.0.0.1:53
ListenStream=127.0.0.1:53
[Install]
WantedBy=sockets.target
UNIT
php_bin=$(command -v php)
cat >/etc/systemd/system/orbit-private-dns.service <<UNIT
[Unit]
DefaultDependencies=no
After=orbit-private-dns.socket dnsmasq.service
Requires=orbit-private-dns.socket
[Service]
Type=exec
ExecStart=$php_bin $base/dns-release/serve.php --listen=127.0.0.1 --port=53 --catalog=/var/lib/orbit/private-dns/catalog.json --upstream=127.0.0.55:53
UNIT
