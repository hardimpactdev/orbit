#!/usr/bin/env bash
# Private Gateway PID 1. The target gets a second network and mount namespace.
set -Eeuo pipefail
E=$1
HERE=$(dirname "$0")
source "$HERE/lib.sh"
trap 'echo "route holder setup failed at line $LINENO" >"$E/failed"' ERR

ip link set lo up
mkdir "$E/target"
as_agent mkdir -m700 "$E/ca"
as_agent openssl req -new -x509 -nodes -newkey rsa:4096 -days 1 \
    -subj '/CN=Orbit Route proof' -addext 'basicConstraints=critical,CA:TRUE' -addext 'keyUsage=critical,keyCertSign,cRLSign' \
    -keyout "$E/ca/root.key" -out "$E/ca/root.pem" 2>"$E/ca.log"

printf 'nameserver 127.0.0.1\noptions timeout:1 attempts:1\n' >"$E/resolv.conf"
mount --bind "$E/resolv.conf" /etc/resolv.conf
sed -E 's/^hosts:.*/hosts: files dns/' /etc/nsswitch.conf >"$E/nsswitch.conf"
mount --bind "$E/nsswitch.conf" /etc/nsswitch.conf
/usr/sbin/dnsmasq --keep-in-foreground --pid-file= --conf-file=/dev/null --no-hosts --no-resolv \
    --bind-interfaces --listen-address=127.0.0.1 --address=/.parity.test/10.231.0.2 >"$E/dns.log" 2>&1 &

unshare --net --mount --fork bash "$HERE/target.sh" "$E" >"$E/target.log" 2>&1 &
for _ in {1..100}; do test -s "$E/target/pid" && break; sleep .1; done
ip link add vh type veth peer name vt netns "$(cat "$E/target/pid")"
ip addr add 10.231.0.1/30 dev vh
ip link set vh up
touch "$E/target/go"
for _ in {1..300}; do test -e "$E/target/ready" && break; sleep .1; done
test -e "$E/target/ready"
as_agent bash "$HERE/../route/gateway" "$E" "$FX_FIREWALL_PARITY_BACKEND" "$FX_ROUTE_PARITY_CASE" >"$E/gateway.log" 2>&1
touch "$E/ready"
wait
