"""Adapt the owned copies of the shared namespace fixture for one static Route."""
from pathlib import Path
import sys

base = Path(sys.argv[1])


def replace(path, before, after):
    file = base / path
    content = file.read_text()
    assert content.count(before) == 1, (path, before)
    file.write_text(content.replace(before, after))


replace("fixture/target.sh", 'mount --rbind /dev "$M/dev"',
        'mount --rbind /dev "$M/dev"\nmount -t tmpfs -o mode=1777,size=8m rc-proof-shm "$M/dev/shm"')
replace("fixture/target.sh", "printf 'firewall\\nhost\\n'", "printf 'host\\nroute\\n'")
replace("fixture/target.sh", "bash \"$(dirname \"$0\")/../manager\"",
        """mkdir -p "$M/etc/orbit/worker-proof/units"
cat >"$M/etc/orbit/worker-proof/units/caddy.service" <<'UNIT'
[Unit]
DefaultDependencies=no
[Service]
Type=notify
User=caddy
Group=caddy
ExecStart=/usr/bin/caddy run --config /etc/caddy/Caddyfile
ExecReload=/usr/bin/caddy reload --config /etc/caddy/Caddyfile --force
AmbientCapabilities=CAP_NET_BIND_SERVICE
UNIT
printf '{\\n    auto_https disable_certs\\n}\\n' >"$M/etc/caddy/Caddyfile"
chown root:caddy "$M/etc/caddy/Caddyfile"
chmod 0640 "$M/etc/caddy/Caddyfile"
mkdir -p "$M/home/orbit/route-create-proof"
mount -t tmpfs -o mode=0755,size=16m rc-proof-checkout "$M/home/orbit/route-create-proof"
mkdir "$M/home/orbit/route-create-proof/public"
printf 'Orbit route.create private content for Instance 1\\n' >"$M/home/orbit/route-create-proof/public/proof.txt"
chown -R orbit:orbit "$M/home/orbit/route-create-proof"
chmod 0711 "$M/home/orbit"
chroot "$M" ufw allow 443/tcp >/dev/null
bash "$(dirname "$0")/../manager" """.rstrip())
replace("fixture/target.sh", 'nsenter --target "$(cat "$T/manager.pid")" --mount --pid',
        'nsenter --target "$(cat "$T/manager.pid")" --mount --pid --cgroup --root --wd=/ -- systemctl start caddy.service\nnsenter --target "$(cat "$T/manager.pid")" --mount --pid')
# Give the client private DNS under its own network and mount namespaces.
replace("fixture/holder.sh", 'readlink /proc/$$/ns/net',
        '''printf 'nameserver 127.0.0.1\\noptions timeout:1 attempts:1\\n' >"$E/resolv.conf"
mount --bind "$E/resolv.conf" /etc/resolv.conf
sed -E 's/^hosts:.*/hosts: files dns/' /etc/nsswitch.conf >"$E/nsswitch.conf"
mount --bind "$E/nsswitch.conf" /etc/nsswitch.conf
readlink /proc/$$/ns/net''')
# The Route host remains private and starts with an empty Caddy server.
replace("routing/start", 'SPIKE_FIREWALL_SOCKET="$socket" SPIKE_TRACE_FAMILY_INGRESS=1 setsid "$bundle/rust-gateway" serve >"$R/rust.log" 2>&1 </dev/null &\n    for i in {1..100}; do test -S "$socket" && break; sleep .1; done\n    test -S "$socket" || { cat "$R/rust.log"; exit 1; }',
        '''if [[ -n ${ORBIT_RUST_ROUTE_SOCKET:-} ]]; then
        SPIKE_ROUTE_SOCKET="$ORBIT_RUST_ROUTE_SOCKET" SPIKE_TRACE_FAMILY_INGRESS=1 setsid "$bundle/rust-gateway" serve >"$R/rust.log" 2>&1 </dev/null &
        for i in {1..100}; do test -S "$ORBIT_RUST_ROUTE_SOCKET" && break; sleep .1; done
        test -S "$ORBIT_RUST_ROUTE_SOCKET"
    fi''')
replace("routing/start", 'start|rust) export ORBIT_RUST_FIREWALL_SOCKET="$socket" ;;', 'start|rust) export ORBIT_RUST_FIREWALL_SOCKET="" ;;')
file = base / "routing/start"
file.write_text(file.read_text().replace("127.0.0.1", "10.231.0.1"))
