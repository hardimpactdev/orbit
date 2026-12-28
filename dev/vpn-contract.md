# VPN role contract

The Hub owns peer records, hub settings, and the desired private DNS zone. The agent owns the WireGuard interface and DNS listener. User docs are in `docs/concepts/vpn.mdx`.

Both actions use sealed orders on `<prefix>.agent.<node>.orders`. An agent returns its result in the receipt. Each action has the 30-minute role timeout. Receipts carry public keys only.

The agent drives the Linux kernel's own WireGuard over netlink (`crates/agent-vpn/src/netlink.rs`): rtnetlink for the link, its addresses and routes, and the `wireguard` generic netlink family for the device. No `wg`, `wg-quick` or `wireguard-tools` runs, and no node installs them. Every change applies in place, so a converge or an agent restart never drops the tunnel, and every device change carries the private key, so a reload can no longer leave the interface without one.

Names: the interface, `/etc/wireguard/<prefix>.{conf,key,dns-link}`, `orbit-vpn@<prefix>.service`, `/etc/sysctl.d/90-<prefix>-wireguard-forwarding.conf` and `/run/lock/<prefix>-wireguard.lock` take the interface name (`ORBIT_WIREGUARD_INTERFACE`, defaulting to `ORBIT_NAME_PREFIX`). The prefix must fit a Linux interface name (15 bytes), else `wireguard.interface_invalid`. The zone lives in `<state>/vpn/dns.json`.

## `role.add` / `role.remove` with `vpn`

`vpn` is now in `orbit_proto::ROLES`, so the Hub admits it. `role.add` installs no package. `role.remove` disables and stops the hub's boot unit, deletes its interface, its file, the forwarding file and the zone, and stops the DNS server; `purge: true` also deletes the hub key. The output gains `"vpn": {"hub_stopped", "dns_withdrawn"}`.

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
  },
  "split_dns": {"server": "10.6.0.1", "domains": ["orbit", "test"]}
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
| `dns.overrides` | Node name (must be a requester) → name or suffix → IPv4. Imported requester-specific answers. Cluster names answer with the Router's (or direct owner's) WireGuard address for every requester, including Cluster members; direct LAN WireGuard peers carry LAN traffic inside WireGuard. |
| `split_dns` | How the hub's own host resolves Orbit names: the policy its peers get in `dns` of `node.wireguard_converge`, which the hub never receives. Applied after the peers, to the live link and `<interface>.dns-link`. Absent while no single node holds `dns`; the host's resolver then stays as it is. |

Build the zone with Orbit's rules (`DevelopmentDnsConfigRenderer`, `ClusterRouterDnsSelection`, `docs/reference/private-dns.md`): Node TLDs of `app-dev` nodes and of `app-prod` nodes outside a Cluster; Cluster TLDs → Router WireGuard address (for members and non-members alike); exact Route hosts; `gateway.orbit`, `metrics.orbit` (while metrics is active), `reverb.orbit`, `analytics.orbit`, contributed names; imported requester overrides. Drop records a suffix already answers the same for everyone.

Output:

```json
{"wireguard": {"interface", "public_key", "key_created", "config_changed", "forwarding_changed", "started", "address_changed",
               "unit": {"name", "file_changed", "enabled", "legacy_disabled", "started"}, "legacy_apparmor_removed",
               "peers": {"added": [name], "changed": [name], "removed": [public key], "unchanged": n},
               "split_dns": {"server", "domains", "changed", "checked"} | null},
 "dns": {"listen", "records", "suffixes", "digest", "changed"}}
```

Record `wireguard.public_key` as the hub's key: peers need it. `key_created: true` means the hub had no key; every peer then needs `node.wireguard_converge` with the new key. `dns.digest` is the SHA-256 of the saved zone file.

Errors: `vpn.input_invalid`, `vpn.dns_zone_invalid`, `vpn.role_missing`, `vpn.forwarding_failed`, `vpn.hub_install_failed`, `vpn.hub_start_failed` (the boot unit could not be installed, enabled or started), `vpn.hub_apply_failed` (a netlink change failed; the previous hub file is back; a repeat applies the rest), `vpn.hub_peer_missing`, `vpn.dns_save_failed`, `vpn.dns_listen_failed`, `wireguard.key_failed`, `wireguard.peer_dns_uplink_missing`, `wireguard.peer_dns_apply_failed` (both after the peers are loaded), `wireguard.busy`, `wireguard.interface_invalid`.

## `node.wireguard_converge` (every other node, a node converge phase)

This phase of `node.converge` repairs managed Linux peers after the hub has converged. The input digest identifies the order on retry.

```json
{
  "address": "10.6.0.5/24",
  "listen_port": 51820,
  "hub": {"public_key": "<hub key>", "endpoint": "vpn.example.net:51820", "allowed_ips": "10.6.0.0/24"},
  "lan_peers": [
    {"name": "mini", "public_key": "<peer key>", "endpoint": "192.168.6.30:51820", "allowed_ips": "10.6.0.6/32"}
  ],
  "dns": {"server": "10.6.0.1", "domains": ["orbit", "test"],
          "check": {"private": "gateway.orbit", "public": "example.com"}}
}
```

- `listen_port` (optional, 1 to 65535): set to the fleet's WireGuard listen port (the hub's `listen_port`) for Cluster members with a recorded `lan_ip`, so peers on the same LAN can address them. Omitted for nodes outside a Cluster or without a `lan_ip`. Linux Orbit Agents bind the interface's listen port in place over netlink (keeping the hub peer and tunnel up; keepalives from the new source port let the hub follow the port) and persist `ListenPort = <port>` in `<interface>.conf` so boot keeps the port while peer configs remain distinct from hub configs (a hub config has `ListenPort` and only inbound peers without `Endpoint`).
- `lan_peers` (optional, omitted when empty): same-Cluster peers where both this node and the peer have a recorded `lan_ip`, a WireGuard address in `hub.allowed_ips`, and a public key (never the VPN hub itself), gated by LAN presence:
  - **Linux members** always appear in other members' `lan_peers`.
  - **macOS (non-Linux) members** appear in other members' `lan_peers` only while their latest reported `NodeState.lan_addresses` includes their recorded `lan_ip`. Until a Mac reports `lan_addresses` containing its `lan_ip`, it is treated as not present on its LAN. When a node-state KV watch event flips that presence, Hub recomputes and pushes `lan_peers` to the affected members (event-driven, no timers or scans).
  Each entry carries `name`, `public_key`, `endpoint` (`<peer lan_ip>:<listen_port>`), and `allowed_ips` (`<peer wireguard_ip>/32`). Older Orbit Agents ignore unknown fields; non-members (empty `lan_peers`, no `listen_port`) behave unchanged.
- **Linux LAN peer path selection (event-driven, no periodic scans):** The hub peer, its endpoint, keepalive and `hub.allowed_ips` stay untouched: probe and settle diff only `lan_peers` and refuse to run when `<interface>.peer-input.json` no longer matches `<interface>.conf`'s single hub peer on the live device (such as after a hub switch). `<interface>.conf` omits `lan_peers` so boot brings up the hub tunnel cleanly without risking blackholed `/32` routes before reachability is checked. For each `lan_peer`:
  1. **Probe:** Add the peer without `AllowedIPs` (`endpoint = <peer lan_ip>:<listen_port>`, `PersistentKeepalive = 25`), which makes WireGuard send a handshake immediately without carrying traffic yet. Already-promoted peers whose endpoint still matches, whose latest handshake is fresh (`<= 180 s`), and whose OS endpoint route (`RTM_GETROUTE` output interface and preferred source) is unchanged keep their `/32` route untouched. Peers whose endpoint changed, whose endpoint route disappeared or moved, or whose handshake expired have their kernel session cleared and are re-added with empty `AllowedIPs` so traffic immediately falls back to the hub and WireGuard initiates a fresh handshake.
  2. **Settle (one-shot 10 s deadline):** After a single 10 s one-shot deadline, read the kernel device: if the peer has a fresh handshake and an active OS route to its LAN endpoint, promote it to `AllowedIPs = <peer wireguard_ip>/32` (winning over the hub's subnet route) and record its endpoint route; otherwise remove the peer completely so traffic keeps going through the hub.
  3. **Triggers:** Run once at agent startup (after boot `wireguard-up`), whenever a new `node.wireguard_converge` arrives, and whenever the kernel reports an IPv4 address or main-table unicast route change on a non-WireGuard interface via rtnetlink (`RTNLGRP_IPV4_IFADDR` / `RTNLGRP_IPV4_ROUTE`). No periodic scan or handshake watcher runs.
  4. **Observation:** The node's WireGuard observation (`NodeState.wireguard.peers` → `node-list` / `node-show` / `doctor` `wireguard.peers`) reports each configured LAN peer with `path: "lan" | "hub"` plus its latest handshake (including removed peers on `path: "hub"` with `last_handshake_at: null`); non-LAN peers omit `path`.
- `dns` is the split DNS policy, rendered as `PeerDnsPolicy` does it: the VPN domain, `orbit`, every Cluster and Node TLD and every private Route domain outside them; lowercase, 1 to 512. `null` leaves the node's resolver alone and removes an earlier policy. `check` is optional: it needs public DNS on the node.
- Output: `{"interface", "public_key", "key_created", "config_changed", "started", "key_changed", "address_changed", "peer_changed", "unit": {"name", "file_changed", "enabled", "legacy_disabled", "started"}, "legacy_apparmor_removed", "dns": {"server", "domains", "changed", "checked"} | null}`.
- **Rekey.** `key_created: true` means the key file was missing: the node made a new pair and runs it. The Hub records `public_key` as the node's key and sends `vpn.converge` to the hub. Until then the node's tunnel is down. This replaces `node:agent:rekey`.
- Errors: `wireguard.input_invalid`, `wireguard.node_is_hub`, `wireguard.key_failed`, `wireguard.peer_dns_uplink_missing`, `wireguard.peer_endpoint_unresolved`, `wireguard.peer_config_failed`, `wireguard.peer_start_failed` (previous file back), `wireguard.peer_dns_apply_failed`, `wireguard.peer_key_mismatch`, `dns.private_unresolved`, `dns.private_not_on_link`, `dns.public_unresolved`, `dns.public_on_link`, `wireguard.busy`, `wireguard.interface_invalid`.

Order for a new node: `node.wireguard_converge` (learn its key) → `vpn.converge` on the hub with the new peer. Order for a new hub: `vpn.converge` with the peers (learn the hub key) → `node.wireguard_converge` on every node.

## `node.wireguard_lan_peers` (macOS Cluster members)

Managed macOS nodes own their hub tunnel through their hand-imported WireGuard configuration, so Hub never sends them `node.wireguard_converge`. Instead, on the same events as `vpn::refresh` and `vpn::refresh_peers` (including macOS LAN presence changes from the node-state KV watch), Hub sends each online managed macOS node with a WireGuard address `node.wireguard_lan_peers` (`orbit_proto::lan_route::WireGuardLanPeers`), carrying only `listen_port` and `lan_peers`:

```json
{
  "listen_port": 51820,
  "lan_peers": [
    {"name": "beast", "public_key": "<peer key>", "endpoint": "192.168.6.20:51820", "allowed_ips": "10.6.0.5/32"}
  ]
}
```

- `listen_port` (optional, omitted when not in a Cluster or without `lan_ip`): the fleet's fixed WireGuard listen port. On macOS, the Orbit Agent applies peer changes first and then rebinds the running `boringtun` engine's UDP socket in place without restarting `utun` or resetting the imported hub session, immediately sending an encrypted keepalive on the hub peer so the hub learns the new source port on the next packet. If binding fails, the existing socket stays active, the hub tunnel stays up, any peer withdrawals still take effect, and the failed port transition is not recorded as applied. When `listen_port` is omitted (e.g. leaving a Cluster), the engine reverts to the imported `.conf`'s `ListenPort` or an ephemeral port.
- `lan_peers` (always present, `[]` when leaving a Cluster, clearing `lan_ip`, or when no peers are present on the LAN): same-Cluster present peers built with the same presence-gating rule as Linux. Persisted in `<state>/wireguard/lan-peers.json` (removed when empty and `listen_port` is omitted) so a tunnel reconnect or agent restart starts cleanly with only the imported hub peer and then probes reachability.
- **Hub peer untouched:** the order carries no `address`, `hub`, or `dns`; the hand-imported `.conf` keeps owning the hub peer, `10.44.0.0/24` subnet routes, and `scutil` DNS resolver. Dynamic LAN peers are applied next to static `.conf` peers and never modify or remove them.
- **macOS LAN peer path selection (event-driven, no periodic scans):** Mirrors Linux using `orbit_proto::lan_route::decide_promoted_peer_route`:
  1. **Probe:** Add each dynamic LAN peer in `boringtun` with empty `AllowedIPs` and `PersistentKeepalive = 25`, recording its probe-start endpoint route and sending an immediate handshake initiation. Already-promoted peers whose endpoint matches, whose handshake is fresh (`<= 180 s`), and whose macOS `PF_ROUTE` `RTM_GET` endpoint route (`out_interface` and `RTA_IFA` preferred source, ignoring routes through `utun`) is unchanged keep their `/32` untouched. Peers whose endpoint changed, whose route disappeared or moved, or whose handshake expired are immediately demoted (boringtun `AllowedIPs` cleared, session reset, `/32` `utun` route deleted so traffic returns to the hub) and re-probed. An empty `lan_peers` removes all dynamic LAN peers and their `/32` routes immediately.
  2. **Settle (one-shot 10 s deadline):** After a single 10 s one-shot deadline, a live probing peer is promoted (`/32` host route added to `utun` + boringtun `AllowedIPs` entry winning by longest-prefix match over the hub's subnet route, with endpoint route recorded in `<state>/wireguard/lan-routes.json`) only when its current `PF_ROUTE` endpoint route still matches the probe-start route and a handshake completed after the probe started. If a live probing peer's recorded route changed mid-probe, its session is reset and it re-probes once on the new route; otherwise peers without a qualifying handshake are removed completely so traffic stays on the hub.
  3. **Triggers (`SCDynamicStore`, no polling):** Run once at startup / tunnel connect, on every `node.wireguard_lan_peers` order, and on every `SCDynamicStore` notification for `State:/Network/Global/IPv4` and `State:/Network/Interface/.*/IPv4` (ignoring self-triggered `utun*` keys).
  4. **Presence and path reporting:** Full observation scans run separately from the serialized state publisher. On every relevant network change (and on order/settle transitions), the macOS Orbit Agent refreshes `NodeState.lan_addresses` (sorted non-loopback, non-link-local, non-`utun` UP IPv4 addresses via `getifaddrs`) and `NodeState.wireguard` (the running `utun` interface, hub peer with `path` omitted, and each configured LAN peer with `path: "lan" | "hub"` and handshake/traffic stats) and publishes `NodeState` straight away over NATS KV without waiting behind slow package-manager scans; completed full scans also re-refresh network fields right before publishing so stale addresses never overwrite newer ones.
- **Output:** `{"listen_port": <u16 | null>, "lan_peers": <count>, "applied": <bool>, "probing"?: <bool>}`. Errors: `wireguard.input_invalid`, `wireguard.lan_peers_save_failed`, `wireguard.lan_peers_apply_failed`.
- **Rolling upgrades:** older macOS agents answer `node.unsupported_platform`. Hub records the per-node error in the peer-policy result without failing the operation and withholds recording `peer_policy` (clearing any previously acknowledged digest before applying a changed policy), so the next refresh retries until the agent is upgraded and a later revert still withdraws partially applied peers.
- **Reconnect catch-up:** when a managed macOS node transitions online, Hub sends it its current `node.wireguard_lan_peers` (including `{"lan_peers": []}` with no `listen_port` when it is no longer a Cluster member) regardless of the fleet's stored `peer_policy` digest. After a KV seed (startup or watch recovery), Hub reconciles desired peer policy once so an off-LAN departure missed during the outage is pushed.

## Boot unit and the move off `wg-quick`

Both actions install `/etc/systemd/system/orbit-vpn@<interface>.service` (`Type=oneshot`, `RemainAfterExit=yes`, after `network-online.target`, wanted by `multi-user.target`). Its `ExecStart` is `/opt/<prefix>-agent/current/bin/orbit-agent wireguard-up --interface <interface>`: it applies `<interface>.conf`, `<interface>.key` and the `<interface>.dns-link` marker (through `resolvectl`) in place. `ExecStop` runs `wireguard-down`, which reverts the link's DNS and deletes the link. The unit is keyed by the interface, so two installations that share one interface share one unit. The agent unit and the native metrics exporter order themselves `After=orbit-vpn@<interface>.service`.

`<interface>.conf` keeps the `wg-quick` layout without hooks or keys. On a host an older agent set up, the action changes the running interface in place, enables `orbit-vpn@<interface>`, and disables `wg-quick@<interface>` without stopping it: stopping it would run `wg-quick down` and cut the node off. It also removes Orbit's old rules from `/etc/apparmor.d/local/wg-quick` and leaves other local rules in place.

## Linux proof in a fan-out clone

Build the Hub and Linux agent from the same commit and install them only in the clone. Use test data for a hub, a managed Linux peer, a peer without a registered Node, and split DNS overrides. Converge the test hub, inspect its live peers through `wireguard.device.read` or `vpn-show`, and query exact, suffix, and LAN override answers from different test peers. Update a peer endpoint or routing domain and verify the peer applies it. Rekey a test peer and verify the new public key reaches the hub. Switch and withdraw Cluster DNS and verify answers after each acknowledgment. Check that changing one peer leaves the hub interface and other tunnels up.
