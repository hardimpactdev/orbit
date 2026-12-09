# vpn role: the contract the Gateway and the import need

The Gateway owns peer records, hub settings, and the desired private DNS zone. The agent owns the WireGuard interface and DNS listener. User docs are in `docs/concepts/vpn.mdx`.

Both actions use sealed orders on `<prefix>.agent.<node>.orders`. An agent returns its result in the receipt. Each action has the 30-minute role timeout because the first run can install WireGuard tools. Receipts carry public keys only.

Names: the interface, `/etc/wireguard/<prefix>.{conf,key,dns-link}`, `wg-quick@<prefix>.service`, `/etc/sysctl.d/90-<prefix>-wireguard-forwarding.conf` and `/run/lock/<prefix>-wireguard.lock` take `ORBIT_NAME_PREFIX`. The prefix must fit a Linux interface name (15 bytes), else `wireguard.interface_invalid`. The zone lives in `<state>/vpn/dns.json`.

## `role.add` / `role.remove` with `vpn`

`vpn` is now in `orbit_proto::ROLES`, so the Gateway admits it. `role.add` installs `wireguard-tools`. `role.remove` stops and disables the hub, deletes its file, the forwarding file and the zone, and stops the DNS server; `purge: true` also deletes the hub key. The output gains `"vpn": {"hub_stopped", "dns_withdrawn"}`.

## `vpn.converge` (the vpn node only)

The first successful `vpn:converge` enables automatic pushes. After that, node enrollment, removal, address and key changes, committed private Route changes, and Cluster DNS changes can trigger a push. The agent receives the whole state and applies the differences.

```json
{
  "address": "10.6.0.1/24",
  "listen_port": 51820,
  "transport_ports": {"nats": 4222, "agent_nats": 4222, "wireguard": 51820},
  "peers": [{"name": "beast", "public_key": "<44 base64>", "address": "10.6.0.5"}],
  "dns": {
    "records":    {"gateway.orbit": "10.6.0.2", "shop.example.com": "10.6.0.9"},
    "suffixes":   {"test": "10.6.0.7", "beast": "10.6.0.5"},
    "requesters": {"10.6.0.5": "beast"},
    "overrides":  {"beast": {"test": "192.168.6.20", "shop.test": "192.168.6.20"}}
  }
}
```

| Field | Rule |
| --- | --- |
| `address` | The hub's IPv4 address with the VPN prefix. The DNS server listens on its IP, port 53. |
| `listen_port` | 1 to 65535. |
| `peers` | At most 4,096. `name` is `[A-Za-z0-9._-]{1,63}`. Keys and addresses are unique, inside `address`'s subnet, not the hub's own address or key. The hub routes `<address>/32` to each peer (as `WireGuardServerConfigRenderer`). Every node except the hub, prod nodes included; skip nodes being removed or without a key. |
| `dns.records` | Exact name → IPv4. Lowercase, no final dot, at most 100,000. |
| `dns.suffixes` | TLD → IPv4; answers the TLD and every name below it. Most specific wins. |
| `dns.requesters` | WireGuard source address → node name. |
| `dns.overrides` | Node name (must be a requester) → name or suffix → IPv4. The Cluster Router LAN answers. |

Build the zone with Orbit's rules (`DevelopmentDnsConfigRenderer`, `ClusterRouterDnsSelection`, `docs/reference/private-dns.md`): Node TLDs of `app-dev` nodes and of `app-prod` nodes outside a Cluster; Cluster TLDs → Router WireGuard address; exact Route hosts; `gateway.orbit`, `metrics.orbit` (while metrics is active), `reverb.orbit`, `analytics.orbit`, contributed names; overrides for active Cluster members with a LAN address. Drop records a suffix already answers the same for everyone.

Output:

```json
{"wireguard": {"interface", "public_key", "key_created", "config_changed", "forwarding_changed", "started", "restarted",
               "peers": {"added": [name], "changed": [name], "removed": [public key], "unchanged": n}},
 "dns": {"listen", "records", "suffixes", "digest", "changed"}}
```

Record `wireguard.public_key` as the hub's key: peers need it. `key_created: true` means the hub had no key; every peer then needs `node.wireguard_converge` with the new key. `dns.digest` is the SHA-256 of the saved zone file.

Errors: `vpn.input_invalid`, `vpn.dns_zone_invalid`, `vpn.role_missing`, `vpn.forwarding_failed`, `vpn.hub_install_failed`, `vpn.hub_config_invalid`, `vpn.hub_start_failed`, `vpn.hub_apply_failed` (the previous hub file is back; a repeat applies the rest), `vpn.hub_peer_missing`, `vpn.dns_save_failed`, `vpn.dns_listen_failed`, `wireguard.key_failed`, `wireguard.busy`, `wireguard.interface_invalid`.

## `node.wireguard_converge` (every other node, a node converge phase)

This phase of `node.converge` repairs managed Linux peers after the hub has converged. The input digest identifies the order on retry.

```json
{
  "address": "10.6.0.5/24",
  "hub": {"public_key": "<hub key>", "endpoint": "vpn.example.net:51820", "allowed_ips": "10.6.0.0/24"},
  "dns": {"server": "10.6.0.1", "domains": ["orbit", "test"],
          "check": {"private": "gateway.orbit", "public": "example.com"}}
}
```

- `dns` is the split DNS policy, rendered as `PeerDnsPolicy` does it: the VPN domain, `orbit`, every Cluster and Node TLD and every private Route domain outside them; lowercase, 1 to 512. `null` leaves the node's resolver alone and removes an earlier policy. `check` is optional: it needs public DNS on the node.
- Output: `{"interface", "public_key", "key_created", "config_changed", "restarted", "dns": {"server", "domains", "changed", "checked"} | null}`.
- **Rekey.** `key_created: true` means the key file was missing: the node made a new pair and runs it. The Gateway records `public_key` as the node's key and sends `vpn.converge` to the hub. Until then the node's tunnel is down. This replaces `node:agent:rekey`.
- Errors: `wireguard.input_invalid`, `wireguard.node_is_hub`, `wireguard.key_failed`, `wireguard.peer_dns_uplink_missing`, `wireguard.peer_config_failed`, `wireguard.peer_config_invalid`, `wireguard.peer_start_failed` (previous file back), `wireguard.peer_dns_apply_failed`, `wireguard.peer_key_mismatch`, `dns.private_unresolved`, `dns.private_not_on_link`, `dns.public_unresolved`, `dns.public_on_link`, `wireguard.busy`, `wireguard.interface_invalid`.

Order for a new node: `node.wireguard_converge` (learn its key) → `vpn.converge` on the hub with the new peer. Order for a new hub: `vpn.converge` with the peers (learn the hub key) → `node.wireguard_converge` on every node.

## One-time import from the old Gateway

Run the importer from a Node with destination Gateway access and trusted SSH host keys for the source hub and peer. Give it a file for the source bearer token when required.

```sh
orbit-gateway vpn:import --source https://source.example.net \
  --source-token-file /run/credentials/source-token --hub-ssh root@vpn \
  --peer-ssh root@peer --destination https://gateway.orbit
```

Use `--dry-run` in place of `--destination` to validate and print counts. Use `--snapshot PATH` in place of the source and SSH options to load a JSON capture. The fixture at `crates/gateway/tests/fixtures/vpn-import/body.json` shows the shape.

The live capture checks that every running hub peer is visible in the source Gateway response. The import writes the capture in one transaction. Peers that have yet to register remain in the hub peer list. A conflicting Node address or key stops the import and leaves existing records intact. Import stages the records without sending agent orders. The explicit first convergence belongs to the separate cutover.

What to read, per old source:

| Destination field | Old source |
| --- | --- |
| Node `wireguard_ip`, `wireguard_public_key` | `nodes.wireguard_ip`, `nodes.wireguard_public_key` of every node not `removing`, prod nodes included. Nodes the destination does not manage yet stay as hub peers only (name, key, address). |
| `vpn.converge` `address`, `listen_port` | The old hub's `VpnConfiguration` (`serverAddress`, `port`) from the vpn settings. |
| `peers` | The rows above, as `WireGuardServerConfigRenderer` lists them. |
| `dns` | The live `/var/lib/orbit/private-dns/catalog.json` on the vpn node, one read: `records`, `suffixes`, `requesters` (old node ids → node names), `overrides` (`node:<id>` → node name). Empty maps are written as `[]` by PHP; read both. |
| Peer DNS `domains` | `PeerDnsPolicy` for each node (the same list for every peer), or `/etc/wireguard/orbit.dns-link` lines 3+ on a peer. |
| `hub.endpoint` | The old peer files' `Endpoint`. |

The hub key: when Orbit takes over the existing hub, peers keep working only if the hub keeps its key. Copy `/etc/wireguard/orbit.key` to `/etc/wireguard/<prefix>.key` on the vpn node as root (`install -m 600`), on the node; it never leaves the node or reaches the Gateway. A peer keeps its own key the same way. With `ORBIT_NAME_PREFIX=orbit` the files already have the right names.

Changes from the old catalog: the most specific suffix wins (the old listener took the first in file order; they differ only for nested TLDs), a non-A question on a zone name answers NODATA (the old listener forwarded it, and answered unknown types as A), and a failed upstream answers SERVFAIL (the old one answered NXDOMAIN).


## Linux proof in a fan-out clone

Build the Gateway and Linux agent from the same commit and install them only in the clone. Stage a sanitized capture with a hub, a managed Linux peer, a peer without a registered Node, and split DNS overrides. Confirm the import sends no orders. Converge the test hub, inspect its live peers with `wg show orbit peers`, and query exact, suffix, and LAN override answers from different test peers. Update a peer endpoint or routing domain and verify the peer applies it. Rekey a test peer and verify the new public key reaches the hub. Switch and withdraw Cluster DNS and verify answers after each acknowledgment. Check that changing one peer leaves the hub interface and other tunnels up.
