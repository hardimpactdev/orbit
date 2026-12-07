# vpn role: the contract the Gateway and the import need

The agent side of slice 5's vpn role is built (`crates/agent/src/executor/vpn/`). The Gateway's part comes after the move onto laravel-rust (`laravel-rust-move.md`). User docs: `docs/concepts/vpn.mdx`.

Every action goes to `<prefix>.agent.<node>.action` as `{"id", "kind", "params"}`. Params refuse unknown fields. A failure answers `ok: false` with `error` = `"<code>: <detail>"` or just `"<code>"`; the Gateway takes the part before the first `: ` as the Operation's `error_code`. No action answers or logs a private key. The default 30 s timeout fits both kinds, except the first run on a node without `wireguard-tools`, which installs it with apt (give both kinds the role timeout, 30 min).

Names: the interface, `/etc/wireguard/<prefix>.{conf,key,dns-link}`, `wg-quick@<prefix>.service`, `/etc/sysctl.d/90-<prefix>-wireguard-forwarding.conf` and `/run/lock/<prefix>-wireguard.lock` take `ORBIT_NAME_PREFIX`. The prefix must fit a Linux interface name (15 bytes), else `wireguard.interface_invalid`. The zone lives in `<state>/vpn/dns.json`.

## `role.add` / `role.remove` with `vpn`

`vpn` is now in `orbit_proto::ROLES`, so the Gateway admits it. `role.add` installs `wireguard-tools`. `role.remove` stops and disables the hub, deletes its file, the forwarding file and the zone, and stops the DNS server; `purge: true` also deletes the hub key. The output gains `"vpn": {"hub_stopped", "dns_withdrawn"}`.

## `vpn.converge` (the vpn node only)

Send it after every change to a node's WireGuard address or public key, a node add or removal, and every change to the zone (Routes, Clusters, Cluster Routers, Node TLDs, platform names). The input is always the whole state; the agent changes only what differs.

```json
{
  "address": "10.6.0.1/24",
  "listen_port": 51820,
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

The fast-converge work (s5-7) adds this as one phase of `node.converge` on every node but the hub; its digest is the input below.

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

The import reads the old Gateway once, writes the result into the Omega Gateway, and then the old Gateway stops writing to the vpn node. The cutover itself needs Nick's go.

What to read, per old source:

| Omega field | Old source |
| --- | --- |
| Node `wireguard_ip`, `wireguard_public_key` | `nodes.wireguard_ip`, `nodes.wireguard_public_key` of every node not `removing`, prod nodes included. Nodes Omega does not manage yet stay as hub peers only (name, key, address). |
| `vpn.converge` `address`, `listen_port` | The old hub's `VpnConfiguration` (`serverAddress`, `port`) from the vpn settings. |
| `peers` | The rows above, as `WireGuardServerConfigRenderer` lists them. |
| `dns` | The live `/var/lib/orbit/private-dns/catalog.json` on the vpn node, one read: `records`, `suffixes`, `requesters` (old node ids → node names), `overrides` (`node:<id>` → node name). Empty maps are written as `[]` by PHP; read both. |
| Peer DNS `domains` | `PeerDnsPolicy` for each node (the same list for every peer), or `/etc/wireguard/orbit.dns-link` lines 3+ on a peer. |
| `hub.endpoint` | The old peer files' `Endpoint`. |

The hub key: when Omega takes over the existing hub, peers keep working only if the hub keeps its key. Copy `/etc/wireguard/orbit.key` to `/etc/wireguard/<prefix>.key` on the vpn node as root (`install -m 600`), on the node; it never leaves the node or reaches the Gateway. A peer keeps its own key the same way. With `ORBIT_NAME_PREFIX=orbit` the files already have the right names.

Changes from the old catalog: the most specific suffix wins (the old listener took the first in file order; they differ only for nested TLDs), a non-A question on a zone name answers NODATA (the old listener forwarded it, and answered unknown types as A), and a failed upstream answers SERVFAIL (the old one answered NXDOMAIN).
