# Cluster contract: the Router's node work

The agent side of the Cluster Router (`.test`) is built and proven. The Gateway builds the cluster family (create, list, show, update, destroy, activate, deactivate, node add/remove, router set/unset) against this page. The vpn node and private DNS (s5-1) own the DNS switch; its section below is the handoff.

Every action is one order with `{"kind", "params"}` on `<prefix>.agent.<node>.orders` (JetStream, see README) and answers in its receipt as `{"ok", "output", "error"}`. A refusal is `ok: false` with `error` = `"<code>: <message>"`. No action answers a private key.

Code: `crates/agent/src/executor/{tls,cluster,route}.rs`. Kinds: `crates/proto` `action::{TLS_CERTIFICATE_REQUEST, CLUSTER_ROUTER_*}`.

## Certificates (decided: the Gateway signs, the agent never holds the CA key)

The Gateway keeps the Orbit root CA (the running Orbit's, copied in once, key encrypted with `APP_KEY`). A node never receives a private key, from the Gateway or anyone else. As in Orbit (`tls.ensure_csr`):

1. The Gateway sends `tls.certificate_request` with the domains the node will serve.
2. The node makes each domain's RSA 2048 key once in `/etc/<prefix>/caddy/certificates/<domain>/key.pem` and answers a CSR for it (`/CN=<domain>`, SAN `DNS:<domain>`). A wildcard's folder is `_wildcard_.<rest>`.
3. The Gateway signs each CSR with the Orbit CA: SAN exactly `DNS:<domain>` from its own record (not from the CSR), leaf validity as Orbit (397 days).
4. The signed PEM (leaf first, then any intermediates) travels in the publish that uses it: `"certificates": [{"domain", "certificate"}]` on `route.caddy_converge` or `cluster.router_publish`. Certificates are not secret.

The node installs a certificate as `cert.pem` beside its key only when it holds that key's public key, names the domain and has not expired; otherwise the whole publish fails with `caddy.certificate_invalid` and nothing is written. A repeated request keeps the key, so a certificate signed earlier still fits. The Gateway re-requests only when it has no valid certificate for that node and domain.

Files: folder `root:<prefix>-caddy 0750`, key and certificate `0640`. Caddy must read the key, so its group can; nothing else can.

`tls.certificate_request`

- Params: `{"domains": ["shop.test", "*.old.test"]}`, 1 to 256 lowercase domain names; a wildcard covers one label.
- Output: `{"requests": [{"domain", "csr"}]}`.
- Errors: `route.input_invalid`, `app-dev.certificate_request_failed` (a key file that holds an unreadable PEM block is kept and refused).

## Member side: `route.caddy_converge` additions

A site may carry:

- `"tls": "orbit"`: serve the Gateway-signed pair for the domain instead of Caddy's internal authority. Private Routes only. Absent or `"internal"`: Caddy's internal authority.
- `"router_sources": ["<router LAN ip>", "<router WireGuard ip>"]` (needs `"tls": "orbit"`): only these addresses reach the site; everyone else gets `421 Orbit Route served by the Cluster Router`. During a Router replacement, list both Routers.

A Route that the Router node itself hosts stays in that node's `route.caddy_converge` without `router_sources`, and the Gateway leaves it out of the Router's sites (Caddy refuses the same domain twice).

## Router side

`cluster.router_prepare`: no params. Installs Caddy on the candidate as the roles do; an install that matches is left as it is. Output `{"changed", "steps"}`.

`cluster.router_publish`

```json
{"cluster_id": 3,
 "root_ca": "-----BEGIN CERTIFICATE-----…",
 "sources": ["10.0.0.0/24", "10.6.0.0/24"],
 "sites": [{"id": 12, "domain": "shop.test", "upstreams": ["10.0.0.2:443"]},
           {"id": 40, "domain": "*.old.test", "upstreams": ["10.0.0.9:443"], "forward_suffix": ".test"}],
 "certificates": [{"domain": "shop.test", "certificate": "…"}]}
```

- The Router serves exactly `sites` (one `sites/router-<domain>.caddy` each), validated as a whole and swapped in, as `route.caddy_converge` does. Route files stay.
- `upstreams`: `host:port` of each member's Caddy HTTPS port. Use the member's LAN address when it has one, else its WireGuard address, with no fallback (Orbit's rule). Several upstreams make a round-robin pool: no replay, a failed member is skipped for 10 s, 503 `Orbit Route unavailable` when all fail.
- The Router forwards with `Host` and TLS server name = the Route's domain and trusts only `root_ca`.
- `forward_suffix` (wildcard sites only): the visited name's first label plus the suffix becomes the upstream name. This is the decided `*.old.test` Route: `upstreams` is the old Orbit's Caddy, which already trusts the same CA.
- `sources`: who may use the Router (its LAN ingress). Send the WireGuard subnet and each active member's LAN address. Loopback is always admitted. Others' connections are aborted. Omega's firewall holds operator rules only (no default deny), so this check lives in the Router's sites.
- Every site needs a certificate on the node, sent now or before: `caddy.certificate_invalid` otherwise.
- Output `{"sites", "changed", "removed", "reloaded", "certificates_changed", "root_ca_changed"}`. Errors: `route.input_invalid`, `caddy.certificate_invalid`, `route.publish_failed`.
- `cluster:activate` sends it with every Cluster Route and the sources; `cluster:deactivate` sends `"sites": [], "sources": []` (certificates stay for the next activation).

`cluster.router_probe`: params `{"probes": [{"domain", "address"}]}`. One TLS handshake per probe from the Router, which must present a certificate the root accepts for that name. Send one per member upstream of each Route, and one per Route at `127.0.0.1:<https port>` (for `*.old.test`, any name such as `probe.old.test`). Output `{"probed"}`; any refusal fails with `route.probe_failed` listing each one.

`cluster.router_withdraw`: no params. Removes every Router site, reloads, and removes the certificates of the withdrawn domains that no Route of the node still serves. Caddy stays. Output `{"removed", "reloaded", "certificates_removed"}`. Error `route.withdraw_failed`.

## Order the Gateway runs

`cluster:router:set CLUSTER NODE` (Orbit's `router-set.mmd`; the Cluster lock and Route-node holds are the Gateway's):

1. `cluster.router_prepare` on the candidate.
2. `tls.certificate_request` on the candidate (every Cluster Route domain, plus `*.old.test`) and on each member (its Routes' domains, when it has no valid Orbit certificate).
3. Sign every CSR.
4. Hold the Route nodes. `route.caddy_converge` on each member with `"tls": "orbit"` and its certificates, no `router_sources` yet.
5. `cluster.router_publish` on the candidate. Release the hold.
6. `cluster.router_probe` on the candidate. A refusal stops here: restore the before state (withdraw on the candidate, members back as they were) and fail.
7. DNS switch to the candidate (below), then wait the 31-second grace.
8. On a replacement: `cluster.router_withdraw` on the old Router.
9. `route.caddy_converge` on each member with `router_sources` = the Router's addresses.

`cluster:router:unset CLUSTER`:

1. `route.caddy_converge` on each member without `router_sources` (and with `"tls": "internal"` or the Orbit pair, the Gateway's choice).
2. DNS switch back to the members, then the 31-second grace.
3. `cluster.router_withdraw` on the Router.

`cluster:activate` / `:deactivate`: `cluster.router_publish` with all sites and sources, or none; members gain or drop `router_sources` after the DNS step, as in set and unset.

## DNS switch (handoff to s5-1, private DNS on the vpn node)

The Gateway asks the vpn node to answer a Cluster's names with its Router at step 7 of set, and to drop that answer at step 2 of unset and on deactivate. What this side needs from it:

- Names: the Cluster TLD (`test`, so `*.test`) and every Cluster Route domain outside it. While `.test` stays with the old Orbit, the Omega names stay `*.omega`; the switch of `.test` waits for Nick's go.
- Answer: the Router's LAN address for a requester that is an active member with its own LAN address; the Router's WireGuard address for everyone else (Orbit's "Cluster Router addresses").
- TTL 30 s, so the Gateway's 31-second grace covers cached answers.
- The action answers only after the vpn node serves the new answers (as Orbit's DNS publication step), so the grace starts from a served change.

Built (s5-1/s5-2): call `crate::vpn::cluster_dns_switch(&state, ClusterAnswer)` from the Operation job at step 7 of set,
and `crate::vpn::cluster_dns_withdraw(&state, cluster_id)` at step 2 of unset and on deactivate. Both return the job's
`Result<Value, String>`: they answer after the vpn node saved and serves the new zone, so start the 31-second grace when
they return `Ok`.

```rust
crate::vpn::ClusterAnswer {
    cluster_id: 3,
    tld: Some("omega".into()),            // the Cluster TLD (a suffix: itself and every name below it), or None
    names: vec!["shop.example.com".into()], // Cluster Route domains outside the TLD
    router_address: "10.44.0.4".parse()?, // the Router's WireGuard address: everyone's answer
    router_lan: Some("192.168.6.21".parse()?), // the Router's LAN address, or None
    lan_members: vec!["member-1".into()],  // node names of active members with their own LAN address
}
```

- A switch records the answers (`vpn_cluster_answers`, one row per Cluster; a repeat replaces it) and sends the vpn node
  the whole zone with `vpn.converge`. Answers carry TTL 30 s.
- `cluster.dns_invalid` for a TLD or name that is not a lowercase DNS name; `vpn.hub_missing` when no node holds `vpn`
  (nothing is recorded then). A failed send leaves the answers recorded: the next `vpn.converge` carries them.
- A withdraw of a Cluster without answers is `{"changed": false}` and sends nothing.
- Route domains under the TLD need no entry in `names`: the suffix answers them. A member whose name is not a node with
  a WireGuard address gets no override (the vpn node could not recognise its questions).

## Proven

Ubuntu 26.04 Incus containers on Beast (`mvrbr0`): a Router, two members with a test web listener each behind their Route, and a stand-in old Orbit Caddy, with a throwaway test CA as the Gateway's CA. Output: `/fast/tmp-nckrtl/omega-s55-proof/proof-output.txt`. Set: both Routes answered through the Router over HTTPS with the test CA's certificate (`Verify return code: 0`), `legacy.old.test` reached the old Caddy as `legacy.test`, direct visits got 421, a non-member's connection was aborted, a wrong certificate and a wrong-name probe were refused. Deactivate and activate withdrew and restored the sites. Unset: both members answered directly again, and the Router served nothing and kept only the root CA.
