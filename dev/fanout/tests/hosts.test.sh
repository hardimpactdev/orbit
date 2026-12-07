#!/usr/bin/env bash
# Tests of the host table in fanout-common.sh: LAN addresses, this machine's host, and the refusal of WireGuard routes.
#   bash dev/fanout/tests/hosts.test.sh
set -uo pipefail
HERE=$(cd "$(dirname "$0")/.." && pwd)
fail=0
check() { if [ "$2" = "$3" ]; then echo "ok   $1"; else echo "FAIL $1: got '$2', want '$3'"; fail=1; fi; }
stub=$(mktemp -d); trap 'rm -rf "$stub"' EXIT
# A fake `ip`: FAKE_DEV is the route's interface, FAKE_ADDR this machine's address.
cat >"$stub/ip" <<'S'
#!/usr/bin/env bash
case "$*" in
  "-o route get "*) echo "$4 dev $FAKE_DEV src 192.168.6.99 uid 1000" ;;
  "-4 -o addr show") echo "2: eth0    inet $FAKE_ADDR/24 brd x scope global eth0" ;;
esac
S
chmod +x "$stub/ip"
run() { env PATH="$stub:$PATH" FAKE_DEV="${FAKE_DEV:-enp11s0}" FAKE_ADDR="${FAKE_ADDR:-10.0.0.9}" PROG=t \
  bash -c 'FANOUT_HOSTS_ONLY=1 . "$1/fanout-common.sh"; shift; "$@"' t "$HERE" "$@" 2>&1; }

check "beast address" "$(run fanout_lan beast)" 192.168.6.20
check "shark address" "$(run fanout_lan shark)" 192.168.6.40
check "sabre address" "$(run fanout_lan sabre)" 192.168.6.30
check "override" "$(FANOUT_LAN_SHARK=10.9.9.9 run fanout_lan shark)" 10.9.9.9
run fanout_lan mars >/dev/null; check "unknown host exits 2" "$?" 2
check "self by LAN address" "$(FAKE_ADDR=192.168.6.40 run fanout_self)" shark
check "LAN route passes" "$(FAKE_DEV=enp11s0 run fanout_lan_route shark)" 192.168.6.40
for dev in orbit wg0 utun3; do
  out=$(FAKE_DEV=$dev run fanout_lan_route shark); rc=$?
  check "route over $dev refused" "$rc:$(grep -c WireGuard <<<"$out")" 2:1
done
exit "$fail"
