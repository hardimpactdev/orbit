# Slice 6 prod-nodes proof

Proves on a fan-out clone what the move of app-prod (Node 4), ingress (Node 1841) and services (Node 17) needs: node:add
with recorded host keys, the adoption of a node's own Caddy (backup, every site and certificate kept, one reload), a
Project's site switched to Omega's Caddy on its own port and back, the rollback to the backup, the same for a services
node's private sites, a private Route published through the adopted Caddy, and `node:role:relocate ... ingress` with the
public DNS watch. Request loops through the ingress log every answer during adoption, rollback and relocation.

Run as root in the clone (here `omega-sabre-1`), in this order:

1. `inner-nodes.sh`: four inner nodes next to `gateway`, `app-dev` and `app-prod`, built like the clone's own.
2. Install Orbit's pinned Caddy (2.11.7, `roles/pins.rs`) on `s6n-edge`, `s6n-router` and `s6n-services`; Ubuntu's 2.6.2
   has no `tls force_automate`.
3. `fixture.sh`: the real ingress's Caddyfile shape (Orbit's Node Caddy build) with three public sites, their
   certificates in Caddy's ACME storage from a stand-in CA, the old Router and Omega's app-prod Caddy stand-ins, a public
   DNS stub, and a services node with four private `.orbit` sites on Orbit certificates.
4. `relocate-target.sh`: the relocation target holds the certificates a CA would issue once DNS names it (the clone
   reaches no ACME server), and the Gateway's watch asks the DNS stub.
5. A runtime with this branch's `orbit-gateway` and `orbit-agent`, and the agent in the Gateway's agent folder
   (`/opt/orbit-agent/<version>/bin/orbit-agent`).
6. `proof.py`: drives the Gateway API (the token is read from `gateway.env` and never printed).

| Node | Address | Stands in for |
| --- | --- | --- |
| `s6n-edge` | 10.232.2.21 | ingress, Node 1841 |
| `s6n-services` | 10.232.2.24 | services, Node 17 |
| `s6n-router` | 10.232.2.22 | the old Router on Node 4 (:443), Omega's app-prod Caddy (:8444), public DNS |
| `s6n-edge2` | 10.232.2.23 | a new ingress node |
