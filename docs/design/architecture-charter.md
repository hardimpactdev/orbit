# Orbit Omega — Architectural Charter (2026-12-08)

Locked in with Nick on 2026-12-08 after the full codebase audit. This charter governs **every slice (Slices 2–6 and Extensions)**, every implementation agent, and every reviewer.

## Core Principle

**Preserve the planned operations, HTTP API endpoints, and MCP tools for each slice — optimize every implementation natively for Omega's stack.**

Old Orbit (`hardimpactdev/orbit`, `feat/gateway-rust-migration`, PHP Gateway, Ansible, Swamp) is a **reference for user-facing contracts and domain semantics**, NOT a blueprint for implementation mechanics. Never port PHP stateless-request hacks, Ansible/Swamp workarounds, UFW plumbing, pre-container host workarounds, or shared-host edge cases that cannot occur in Omega.

## Target Stack & Locked Decisions (1–7)

### 1. Databases & Docker (`bollard`)
- Keep **Docker (`dockerd`)** for managed database servers (`postgres:18`, `mysql:8.4`, `valkey:8.1`) and `runtime: docker` user processes.
- Replace the 6.4k-LOC hand-rolled `crates/docker` wrapper with thin **`bollard`**.
- Pass database init secrets via tmpfs files instead of the 3-container create → destroy → recreate password-scrub dance.
- Strip ~4k LOC of old-Orbit shared-host database paranoia (`create_attempt`, `owner_adopted`, OID-fenced `ALLOW_CONNECTIONS`, 8-table `mysql.*` privilege forensics, `default_open` Valkey migrations + host-side `openat2` volume surgery → native `ACL SETUSER` + `ACL SAVE`).
- Access control uses `crates/firewall` netlink + Incus NIC guard ACLs — never per-server UFW bridge rules.
- **Slice 3 migration note:** When migrating existing projects from old Orbit to Omega, also migrate project SQLite databases into managed Orbit PostgreSQL databases adopted at the Orbit database layer.

### 2. Vite Dev Routing (Container-Side FrankenPHP)
- Keep `/__orbit/vite` same-origin (avoids dev CSP `script-src`/`connect-src` issues, zero path-matching list, zero Laravel route collisions), proxied **inside container-side `/etc/orbit/frankenphp.Caddyfile`**:
  ```caddyfile
  handle /__orbit/vite* {
      reverse_proxy 127.0.0.1:5173 {
          header_up Host localhost:5173
      }
  }
  ```
- **Node Caddy never knows Vite exists** — it only routes `<domain>` → `<container>:8080`.
- Each dev container uses one `/etc/orbit/instance.env` (`APP_URL`, `ORBIT_DEV_SERVER_ORIGIN`). Delete `vite_upstream`, `published_vite*`, `DevProjection`, `rendered_projection`, `dev_server_stale`, `wake_rendered`, `BridgeBand (5173..5199)`, and `UnsetEnvironment=VITE_DEV_SERVER_CERT VITE_DEV_SERVER_KEY`.

### 3. WebSockets & Live Events
- **Gateway → Orbit HUD (control plane live events):** Stays on **NATS WebSockets (`<prefix>.events.>`)** via `nats.ws` authenticated by the API bearer token through the NATS auth callout — zero dependency on the `websocket` / Reverb role.
- **Hosted user apps (`websocket` role):** Runs **upstream Laravel Reverb (`orbit-reverb`) in a Docker container** (no PHP/Composer/git installed on the host).
- **Dynamic app registration:** Gateway writes/rotates/deletes Project websocket apps into a **NATS KV bucket** (`orbit_websocket_apps`). `orbit-agent` watches that KV bucket (`kv.watch_all()`) and atomically updates a read-only bind-mounted `apps.json` in the Reverb container. Reverb hot-reloads on `mtime` in `<10ms` with zero restarts and zero dropped connections.
- Delete `reverb_release.rs`, `registry-cert.sh`, loopback Caddy HTTPS+Bearer site, `websocket_runtime.rs`, and multi-node `owing/confirmed/registry_pending/catch_up` consensus.

### 4. Host Firewall & Container Proxy (`orbit-proxy`)
- **Pure netlink nftables (`crates/firewall`):** Stop installing `ufw`, delete per-service/per-DB UFW code across the codebase, and enforce real **default-drop `input`/`forward`** on pure Omega nodes in `crates/firewall`. Keep **only one isolated ~40-LOC coexistence shim** (2 static bridge rules: `allow in` + `route allow` on `<bridge>`) when an external active `ufw` is detected on a shared host (e.g. Beast).
- **Static `NO_PROXY`:** Bake static `NO_PROXY` into containers (`localhost,127.0.0.1,::1,<bridge-gw>,.orbit,.omega,.test,.prod`). Delete dynamic 4-way `NO_PROXY` rewriting and `conn-server` deferral probes.
- **Standalone Rust `orbit-proxy` (`hyper` + `tokio`, ~250 LOC):** Replaces `squid`, `egress.nft`, the `nftables` CLI package, `squid-mask.sh`, and `-egress-table.service`. Listens on `<bridge-gw>:3128` as its own systemd unit (so `orbit-agent` restarts don't drop in-flight downloads), validates resolved IPs before dialing (blocks loopback/RFC1918/CGNAT/WireGuard/IPv6/private TLDs at the socket boundary), and is structured for future per-project NATS-KV domain allowlists and exfiltration audit events.

### 5. Gateway Core & NATS Utilization
- **Keep `laravel-rust`** for HTTP routing, migrations, and `Encrypted<T>` secrets at rest.
- **JetStream KV for presence & node state:** `orbit_presence` (`max_age=15s`, refreshed by agent heartbeat) and `orbit_node_state` (`max_age=75s`). Zero SQLite writes on heartbeats, zero 15s `503 node.liveness_unknown` startup blind spot, zero 35s `wait_for_reports()` sleep.
- **Core NATS Request/Reply for fast/read-only RPCs:** `GET /database-connections/{slug}/tables` returns sync `200 OK`; `process.logs`, `database.read`, and `tool.scan` use direct NATS Request/Reply without fsyncing JetStream WorkQueues; `database.import` runs as one `AckKind::Progress` order instead of 1,800 poll orders.
- **Direct post-commit NATS events:** Publish `<prefix>.events.<type>` directly in Rust after SQLite commits — delete all 16 SQLite `record_events` triggers and all `tokio::time::sleep` poll loops.
- **Durable `resume()` only for the 5 real multi-minute jobs:** `node.add`, `instance.create`, `instance.deploy`, `instance.transfer`, `node.converge`. Short operations run in-flight and mark failed on Gateway crash for clean caller retry. Delete `operation_secrets`, `operation_plans`, and 50+ short-op resume arms.
- **1 unified in-process `Locks` map** replacing all 7 overlapping lock systems.
- **Zero pre-v1 `agent_features` flags** (let serde ignore unknown additive fields instead of `deny_unknown_fields`), and **1 collapsed pre-v1 schema migration**.

### 6. Routing, Managed Caddy, Local Wake, & Fleet Root CA
- **Omega always owns its own managed `<prefix>-caddy`** (with port overrides only during temporary coexistence). Drop `caddy.adopt` and dead unwired `executor/tls.rs` & `executor/cluster.rs`.
- **Caddy Admin JSON API (`admin.sock`):** Talk JSON directly to `/run/<prefix>-caddy/admin.sock` (`POST /load` + `--resume` across reboots, surgical `PATCH /id/route-<id>` for single-route and sleep/wake updates). Delete `crates/host/src/publish/caddy.rs`, Caddyfile text rendering, file locks, and whole-node `409 route.publication_held`.
- **Local hibernation wake (`wake.sock` + Caddy metrics):** Track idle dev containers via Caddy's `metrics { per_host }` over `admin.sock` (zero disk access-log parsing, zero 8 MiB JSON AST walks). On sleep, `PATCH` the route upstream to `unix//run/<prefix>/wake.sock` served locally by `orbit-agent`; on request, `orbit-agent` unfreezes locally, swaps the upstream back, proxies the first request cleanly, and notifies Gateway over NATS. Delete `.asleep` markers and Gateway's `forward_auth` hairpin SPOF.
- **Fleet Root CA (`rcgen`, ~60 LOC):** Gateway holds one encrypted Fleet Root CA and signs per-node intermediates pushed into Caddy PKI via `admin.sock`. Bake the Fleet Root CA once into container base images. Delete 15s `authority_root()` polling and 120s container `update-ca-certificates --fresh`.

### 7. Slim Typed Crates & Active Bug Fixes
- Delete zero-caller dead code in `crates/host`, `agent_install/containers.rs`, redundant bash scripts in `node/scripts/`, and useless container packages (`nftables`, `bind9-dnsutils`).
- Replace untrusted-Gateway JSON-RPC wrappers in `crates/incus` and `crates/git` with **slim typed Rust clients** using direct `/var/lib/incus/unix.socket` file/exec APIs (eliminate 32 KiB `incus file pull` loops, 12–22 sequential `incus exec` calls per Process/Schedule, and stopped-container `incus query` polling).
- Keep these active fixes permanently enforced:
  - Production capacity checks real RSS + ZFS headroom (never hardcoded `limits.memory = "8GiB"` × 3).
  - `instance:create` attaches databases *before* running setup steps, while keeping `seed-<commit>` clean of live credentials.
  - No Ansible-era 540s setup-step sum cap or `rebalance` payload.
  - One dev `/opt/orbit-runtime` (`shift: false`); bake immutable production runtimes into the `app-prod` base image (no mutable `/opt/orbit-production-runtime/current`, no host `npm ci` + vendored lockfile).
  - No mandatory 10s dev `NRestarts` sleep, no double 50k-file SHA-256 `digest()` on ZFS clones, no dead 600s `ss` drain loop after `systemctl disable --now`.

## Hard Invariants (Enforced on Every PR, Implementation, and Review)

1. **Zero `tokio::time::sleep` polling loops** where NATS KV `watch()`, NATS Request/Reply, or `tokio::sync::{watch,Notify,Mutex}` applies.
2. **Zero `ufw` or `nft` CLI calls** outside the single isolated ~40-LOC Beast coexistence shim.
3. **Zero new bash scripts** when a Rust crate exists (`orbit-incus`, `orbit-firewall`, `orbit-host`, `bollard`, `reqwest`).
4. **Zero pre-v1 rolling-upgrade feature flags** (`agent_features`).
5. **Zero untyped `serde_json::Value` in-process RPC wrappers** — use typed Rust APIs inside the workspace.
6. **Review bar:** Reviewers grade against **first-principles simplicity, correctness, security, and this Charter** — explicitly flagging legacy old-Orbit parity baggage, polling loops, CLI shell-outs, and redundant layers. Never demand 1:1 PHP/Ansible/Swamp parity. If a subsystem hits Round 3 of review patches, stop patching and redesign the abstraction.
