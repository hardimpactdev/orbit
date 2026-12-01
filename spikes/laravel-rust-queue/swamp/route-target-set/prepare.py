"""Specialize the existing disposable fixture in its own staged directory."""
import sys
from pathlib import Path

base = Path(sys.argv[1])


def replace(path: str, old: str, new: str) -> None:
    file = base / path
    content = file.read_text()
    assert content.count(old) == 1, (path, old)
    file.write_text(content.replace(old, new))


replace("fixture/target.sh", 'mount --rbind /dev "$M/dev"',
        'mount --rbind /dev "$M/dev"\nmount -t tmpfs -o mode=1777,size=8m target-r2-shm "$M/dev/shm"\nmount -t tmpfs -o mode=0755,size=16m target-r2-caddy "$M/etc/caddy"')
replace("fixture/target.sh", "printf 'firewall\\nhost\\n'", "printf 'host\\nroute\\n'")
replace("fixture/target.sh", 'bash "$(dirname "$0")/../manager"', """mkdir -p "$M/etc/orbit/worker-proof/units"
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
chroot "$M" ufw allow 443/tcp >/dev/null
bash "$(dirname "$0")/../manager" """.rstrip())
replace("fixture/target.sh", 'nsenter --target "$(cat "$T/manager.pid")" --mount --pid',
        'nsenter --target "$(cat "$T/manager.pid")" --mount --pid --cgroup --root --wd=/ -- systemctl start caddy.service\nnsenter --target "$(cat "$T/manager.pid")" --mount --pid')
replace("fixture/holder.sh", 'readlink /proc/$$/ns/net', """printf 'nameserver 127.0.0.1\\noptions timeout:1 attempts:1\\n' >"$E/resolv.conf"
mount --bind "$E/resolv.conf" /etc/resolv.conf
sed -E 's/^hosts:.*/hosts: files dns/' /etc/nsswitch.conf >"$E/nsswitch.conf"
mount --bind "$E/nsswitch.conf" /etc/nsswitch.conf
readlink /proc/$$/ns/net""")
replace("routing/start", '''SPIKE_FIREWALL_SOCKET="$socket" SPIKE_TRACE_FAMILY_INGRESS=1 setsid "$bundle/rust-gateway" serve >"$R/rust.log" 2>&1 </dev/null &
    for i in {1..100}; do test -S "$socket" && break; sleep .1; done
    test -S "$socket" || { cat "$R/rust.log"; exit 1; }''', '''if [[ -n ${ORBIT_RUST_ROUTE_SOCKET:-} ]]; then
        SPIKE_ROUTE_SOCKET="$ORBIT_RUST_ROUTE_SOCKET" SPIKE_TRACE_FAMILY_INGRESS=1 setsid "$bundle/rust-gateway" serve >"$R/rust.log" 2>&1 </dev/null &
        for i in {1..100}; do test -S "$ORBIT_RUST_ROUTE_SOCKET" && break; sleep .1; done
        test -S "$ORBIT_RUST_ROUTE_SOCKET"
    fi''')
replace("routing/start", 'start|rust) export ORBIT_RUST_FIREWALL_SOCKET="$socket" ;;',
        'start|rust) export ORBIT_RUST_FIREWALL_SOCKET="" ;;')
replace("routing/start", 'openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -days 1 -subj /CN=route-test -addext \'subjectAltName=IP:127.0.0.1\' -keyout "$R/key" -out "$R/cert" 2>/dev/null', '''openssl req -new -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -subj /CN=gateway.orbit -keyout "$R/key" -out "$R/csr" 2>/dev/null
    openssl x509 -req -in "$R/csr" -CA "$D/ca/root.pem" -CAkey "$D/ca/root.key" -set_serial 20 -days 1 -extfile <(echo subjectAltName=IP:10.231.0.1,DNS:gateway.orbit,DNS:swamp.orbit) -out "$R/cert" 2>/dev/null''')
replace("routing/start", "https://127.0.0.1:18443 {", "https://10.231.0.1:18443, https://gateway.orbit {")
file = base / "routing/start"
file.write_text(file.read_text().replace("127.0.0.1", "10.231.0.1").replace('--cacert "$R/cert"', '--cacert "$D/ca/root.pem"'))

replace("routing/start", "ORBIT_GATEWAY_QUEUE_DRIVER=database", 'ORBIT_GATEWAY_QUEUE_DRIVER="${ORBIT_GATEWAY_QUEUE_DRIVER:-database}"')
