#!/usr/bin/env bash
set -Eeuo pipefail
trap 'printf "model-forwarder fixture: host-check-line-%s\n" "$LINENO" >&2' ERR
bridge=witnessbr
address=10.77.0.1
guard=10.44.0.3
directory=/etc/orbit/ai-router-forwarder
table=orbit_ai_router_forwarder
unit=orbit-ai-router-forwarder.service
table_unit=orbit-ai-router-forwarder-table.service

# The caller enters the disposable forwarder Node before invoking this check.
address_matches() {
    ip -j -4 address show dev "$1" | python3 -c '
        import json, sys
        links = json.load(sys.stdin)
        assert len(links) == 1 and any(entry["local"] == sys.argv[1] for entry in links[0]["addr_info"])
    ' "$2"
}
route_absent() {
    ip -j -4 route show table main exact "$1/32" | python3 -c 'import json, sys; assert json.load(sys.stdin) == []'
}
address_matches "$bridge" "$address"
address_matches orbit 10.44.0.4
systemctl is-active --quiet "$unit"
systemctl is-active --quiet "$table_unit"
systemctl is-enabled --quiet "$unit"
systemctl is-enabled --quiet "$table_unit"
[[ "$(systemctl show "$unit" -p User --value)" == orbit-ai-router-forwarder ]]
[[ " $(systemctl show "$unit" -p BindsTo --value) " == *" $table_unit "* ]]
[[ " $(systemctl show "$table_unit" -p Before --value) " == *" $unit "* ]]
[[ -f $directory/Caddyfile && -f $directory/forwarder.nft ]]
test "$(find "$directory" -type f -name '*.key' -print | wc -l)" = 0
test "$(grep -c 'tls_trust_pool file /etc/orbit/agent/ca.pem' "$directory/Caddyfile")" = 4
test "$(ufw status numbered | grep -c 'orbit:ai-router-forwarder$')" = 1

# Product proof resources must be gone before the independent witness starts.
test -z "$(find /run -maxdepth 1 -name 'airp-*' -print)"
test -z "$(ip netns list | awk '/^orbit-forwarder-check([[:space:]]|$)/')"
route_absent 169.254.254.2
ip -j link show | python3 -c '
    import json, re, sys
    assert not any(re.fullmatch(r"ofchk0|ah[0-9a-f]{10}", link["ifname"]) for link in json.load(sys.stdin))
'

counter() {
    nft -j list chain inet "$table" "$1" | python3 -c '
        import json, sys
        values = [expr["counter"]["packets"] for entry in json.load(sys.stdin)["nftables"]
                  for expr in entry.get("rule", {}).get("expr", []) if "counter" in expr]
        assert len(values) == 1 and isinstance(values[0], int)
        print(values[0])
    '
}

namespace=forwarder-audit
probe=169.254.254.3
have_route=0 have_pair=0 have_namespace=0
cleanup() {
    if [[ $have_route == 1 ]]; then ip -4 route del "$probe/32" dev "$bridge" 2>/dev/null || true; fi
    if [[ $have_pair == 1 ]]; then ip link del afa0 2>/dev/null || true; fi
    if [[ $have_namespace == 1 ]]; then ip netns del "$namespace" 2>/dev/null || true; fi
}
trap cleanup EXIT
ip netns add "$namespace"
have_namespace=1
ip link add afa0 type veth peer name afa1 netns "$namespace"
have_pair=1
ip link set afa0 master "$bridge" up
ip -n "$namespace" link set afa1 up
ip -n "$namespace" addr add "$probe/32" dev afa1
ip -n "$namespace" route add "$address/32" dev afa1
ip -n "$namespace" route add default via "$address" dev afa1 onlink
ip -4 route add "$probe/32" dev "$bridge"
have_route=1

relay=$(ip netns exec "$namespace" curl --noproxy '*' -s -o /dev/null -w '%{http_code}'     --max-time 4 -X POST "http://$address:8319/v1/responses")
[[ $relay == 401 ]]
before=$(counter forward)
if ip netns exec "$namespace" curl --noproxy '*' -s --max-time 2 "http://$guard:8318/" >/dev/null; then exit 1; fi
[[ $(counter forward) -gt "$before" ]]
timeout 2 bash -c 'exec 3<>/dev/tcp/$1/22' _ "$guard"
before=$(counter output)
if curl --noproxy '*' -s --max-time 2 "http://$guard:8318/" >/dev/null; then exit 1; fi
[[ $(counter output) -gt "$before" ]]
before=$(counter input)
if curl --noproxy '*' -s --max-time 2 -X POST "http://$address:8319/v1/responses" >/dev/null; then exit 1; fi
[[ $(counter input) -gt "$before" ]]
cleanup
trap - EXIT
test -z "$(ip netns list | awk '/^forwarder-audit([[:space:]]|$)/')"
if ip link show afa0 >/dev/null 2>&1; then exit 1; fi
route_absent "$probe"
printf '{"relayed_status":401,"forward_drop":true,"output_reset":true,"input_reset":true,"ssh_alive":true,"no_key_files":true,"boot_order_verified":true,"probe_leftovers":0}\n'
