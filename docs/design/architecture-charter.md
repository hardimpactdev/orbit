# Orbit — Architectural Charter

Locked in on 2026-12-08. This charter governs every implementation and review in Orbit.

## Core Principle

**Preserve user-facing operations, HTTP API endpoints, and MCP tools — keep every implementation native to Orbit's Rust + NATS + SQLite + Incus stack.**

Historical PHP/Ansible/Swamp prototypes are never a blueprint for implementation mechanics. Never introduce PHP stateless-request hacks, Ansible/Swamp workarounds, UFW plumbing, or legacy compatibility layers.

## Locked Architectural Decisions (1–7)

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
- **Hub → Orbit Panel in Conn (control plane live events):** Stays on **NATS WebSockets (`<prefix>.events.>`)** via `nats.ws` authenticated by the API bearer token through the NATS auth callout — zero dependency on the `websocket` / Reverb role.
- **Hosted user apps (`websocket` role):** Runs **upstream Laravel Reverb (`orbit-reverb`) in a Docker container** (no PHP/Composer/git installed on the host).
- **Dynamic app registration:** Hub writes/rotates/deletes Project websocket apps into a **NATS KV bucket** (`orbit_websocket_apps`). `orbit-agent` watches that KV bucket (`kv.watch_all()`) and atomically updates a read-only bind-mounted `apps.json` in the Reverb container. Reverb hot-reloads on `mtime` in `<10ms` with zero restarts and zero dropped connections.
- Delete `reverb_release.rs`, `registry-cert.sh`, loopback Caddy HTTPS+Bearer site, `websocket_runtime.rs`, and multi-node `owing/confirmed/registry_pending/catch_up` consensus.

### 4. Host Firewall & Container Proxy (`orbit-proxy`)
- **Pure netlink nftables (`crates/firewall`):** Stop installing `ufw`, delete per-service/per-DB UFW code across the codebase, and enforce real **default-drop `input`/`forward`** on pure Omega nodes in `crates/firewall`. Keep **only one isolated ~40-LOC coexistence shim** (2 static bridge rules: `allow in` + `route allow` on `<bridge>`) when an external active `ufw` is detected on a shared host (e.g. Beast).
- **Static `NO_PROXY`:** Bake static `NO_PROXY` into containers (`localhost,127.0.0.1,::1,<bridge-gw>,.orbit,.omega,.test,.prod`). Delete dynamic 4-way `NO_PROXY` rewriting and `conn-server` deferral probes.
- **Standalone Rust `orbit-proxy` (`hyper` + `tokio`, ~250 LOC):** Replaces `squid`, `egress.nft`, the `nftables` CLI package, `squid-mask.sh`, and `-egress-table.service`. Listens on `<bridge-gw>:3128` as its own systemd unit (so `orbit-agent` restarts don't drop in-flight downloads), validates resolved IPs before dialing (blocks loopback/RFC1918/CGNAT/WireGuard/IPv6/private TLDs at the socket boundary), and is structured for future per-project NATS-KV domain allowlists and exfiltration audit events.

### 5. Hub Core & NATS Utilization
- **Keep `laravel-rust`** for HTTP routing, migrations, and `Encrypted<T>` secrets at rest.
- **Singleton independent `nats` broker role:** The fleet's NATS/JetStream broker belongs to its own fleet-wide singleton role, `nats`. No other role owns it, including `hub`. At most one Node holds `nats`, and it may share a Node with `hub` or run on its own Node. `nats` is immutable: generic `node:role:add`, `node:role:remove` and `node:role:relocate` refuse it, the same way they refuse `vpn`. Only the dedicated broker adoption and relocation flow may move it. `nats` owns only broker transport: client NATS, agent NATS and the control-plane NATS WebSocket listener (`nats`, `nats-agent`, `nats-ws`). It never owns `hub-api` or application HTTP/HTTPS. Decision 3 is unchanged: NATS WSS carries only Hub control-plane live events, and hosted application WebSockets (Reverb) stay on `websocket`.
  - **Slice `3D` (role registration) delivers:** `nats` in `ROLES`, `SINGLETON_ROLES` and `IMMUTABLE_ROLES`; the singleton guards in admission and convergence; protected NATS transport ports for `nats` in both the Hub and the Orbit Agent firewalls; Doctor's generic role comparison; and risk class 2 in the fleet updater. The `hub` role keeps its broker port allowances until cutover, so a fleet with the broker on the Hub Node never loses its connection.
  - **Later slices (`3D-3` to `3D-5` and `3J-4`) deliver:** Orbit Agent `nats` host configuration rendering (`3D-3`), then broker installation, adoption and relocation onto the `nats` Node, endpoint switching, JetStream migration, and removal of the `hub` broker allowances after cutover. Until those slices land, the broker keeps running where it runs today. Holding `nats` records ownership but installs and moves nothing.
- **NATS liveness & JetStream KV for node state:** Node online/offline liveness comes from NATS connection advisories with a 10s disconnect grace window, and `orbit_node_state` has no `max_age` (the last state stays current while online, and stays visible as `possibly_outdated` with `agent.since` while offline). Zero SQLite writes on heartbeats, zero 15s `503 node.liveness_unknown` startup blind spot, zero 35s `wait_for_reports()` sleep.
- **Core NATS Request/Reply for fast/read-only RPCs:** `GET /database-connections/{slug}/tables` returns sync `200 OK`; `process.logs`, `database.read`, and `tool.scan` use direct NATS Request/Reply without fsyncing JetStream WorkQueues; `database.import` runs as one `AckKind::Progress` order instead of 1,800 poll orders.
- **Direct post-commit NATS events:** Publish `<prefix>.events.<type>` directly in Rust after SQLite commits — delete all 16 SQLite `record_events` triggers and all `tokio::time::sleep` poll loops.
- **Hub restart recovery.** Restore resource holds and FIFO order before dispatch. Each kind in `operations::DURABLE` must have a tested recovery job that continues from saved state or reconciles interrupted work. Preserve queued seed waits and undispatched core agent updates with saved deferred input. Mark short or unrecoverable Operations failed. Keep the [recovery rules](../concepts/operations.mdx#durable-operations) in sync with the handlers.
- **1 unified in-process `Locks` map** replacing all 7 overlapping lock systems.
- **Zero pre-v1 `agent_features` flags** (let serde ignore unknown additive fields instead of `deny_unknown_fields`), and **1 collapsed pre-v1 schema migration**.

### 6. Routing, Managed Caddy, Local Wake, & Fleet Root CA
- **Omega always owns its own managed `<prefix>-caddy`** (with port overrides only during temporary coexistence). Drop `caddy.adopt` and dead unwired `executor/tls.rs` & `executor/cluster.rs`.
- **Caddy Admin JSON API (`admin.sock`):** Talk JSON directly to `/run/<prefix>-caddy/admin.sock` (`POST /load` + `--resume` across reboots, surgical `PATCH /id/route-<id>` for single-route and sleep/wake updates). Delete `crates/host/src/publish/caddy.rs`, Caddyfile text rendering, file locks, and whole-node `409 route.publication_held`.
- **Local hibernation wake (`wake.sock` + Caddy metrics):** Track idle dev containers via Caddy's `metrics { per_host }` over `admin.sock` (zero disk access-log parsing, zero 8 MiB JSON AST walks). On sleep, `PATCH` the route upstream to `unix//run/<prefix>/wake.sock` served locally by `orbit-agent`; on request, `orbit-agent` unfreezes locally, swaps the upstream back, proxies the first request cleanly, and notifies Hub over NATS. Delete `.asleep` markers and Hub's `forward_auth` hairpin SPOF.
- **Fleet Root CA (`rcgen`, ~60 LOC):** Hub holds one encrypted Fleet Root CA and signs per-node intermediates pushed into Caddy PKI via `admin.sock`. Bake the Fleet Root CA once into container base images. Delete 15s `authority_root()` polling and 120s container `update-ca-certificates --fresh`.

### 7. Slim Typed Crates & Active Bug Fixes
- Delete zero-caller dead code in `crates/host`, `agent_install/containers.rs`, redundant bash scripts in `node/scripts/`, and useless container packages (`nftables`, `bind9-dnsutils`).
- Replace untrusted-Hub JSON-RPC wrappers in `crates/incus` and `crates/git` with **slim typed Rust clients** using direct `/var/lib/incus/unix.socket` file/exec APIs (eliminate 32 KiB `incus file pull` loops, 12–22 sequential `incus exec` calls per Process/Schedule, and stopped-container `incus query` polling).
- Keep these active fixes permanently enforced:
  - Production capacity checks real RSS + pool headroom (`need_build` keeps +1 GiB build headroom; `need_web` on artifact-receiving split web nodes checks `live_resident + live_swap + 256 MiB`; both share the 128 MiB minimum pool floor / 10% above 1.28 GiB, per-node `(operation_id, node)` capacity reservations, and host-proportional release container limits capped at `min(8 GiB, floor(75% host RAM))` with a 512 MiB floor and `min(4, host CPUs).max(1)` instead of hardcoded `limits.memory = "8GiB"` × 3).
  - Non-nested `app-prod` nodes default to an Incus-managed file-backed Btrfs release pool (`orbit-releases`, configurable via `RoleSettings.release_pool_size`, default 5 GiB, minimum 1 GiB, online expansion via `node:pool:expand`) and automatically provision host `zram` swap (50% RAM, `lz4`, priority 100); nodes with `zfs_parent_dataset` explicitly set keep ZFS non-destructively until migrated.
  - `instance:create` attaches databases *before* running setup steps, while keeping `seed-<commit>` clean of live credentials.
  - No Ansible-era 540s setup-step sum cap or `rebalance` payload.
  - One `/opt/orbit-runtime` per node, mounted read-only (`readonly: true`, `shift: false`, never `security.shifted`) into development and production containers alike, with version-named tool folders and live minor links (`php/<minor>`, `bun/<minor>`) for the minors the node's Instances select; no runtime baked into the `app-prod` image, no separate `/opt/orbit-production-runtime`, no host `npm ci` + vendored lockfile.
  - No mandatory 10s dev `NRestarts` sleep, no double 50k-file SHA-256 `digest()` on ZFS/Btrfs clones, no dead 600s `ss` drain loop after `systemctl disable --now`.

## Slice 3–6 & Extensions Locked Decisions (8–15)

Locked in with Nick on 2026-12-08 after the dedicated slice-readiness audit:

### 8. Synchronous Read-Only Database Queries (Wave 2)
- Both `GET /database-connections/{slug}/tables` AND read-only `POST /database-connections/{slug}/query` (`write: false`) return **synchronous `200 OK`** over Core NATS Request/Reply (zero SQLite Operation rows, zero polling). Mutating `POST /query` (`write: true`) keeps `202 Accepted` + audited Operation rows.

### 9. Unified NATS WebSocket Auth for HUD + Conn (Slices 3/4 & Ext 4)
- HTTP API and MCP authenticate via WireGuard IP once Slice 4 switches to WireGuard (protected by browser CORS; zero static API bearer tokens).
- **All** NATS WebSocket clients — **Conn**, including its **Orbit Panel** — call `POST /api/v1/realtime/auth` to mint a short-lived **15-minute scoped NATS WS token** before connecting/reconnecting. Never admit browser WebSockets purely by WireGuard IP (prevents Cross-Site WebSocket Hijacking).

### 10. On-Demand GitHub Tokens in Dev Containers (Slice 4)
- Delete the 5-minute background push loop (`github/token.rs`).
- Dev containers use an **on-demand `git` credential helper** (plus a thin `gh` wrapper setting `GH_TOKEN`) calling local `orbit-agent` → Core NATS Request/Reply → Hub (which caches installation tokens in RAM for 45 minutes). Zero polling, zero idle write tokens on container disks, always fresh on wake.

### 11. Native Rust Hub Self-Updater — Zero Swamp in Operations (Slice 5)
- `hub:release:deploy` and `hub:release:rollback` use a **native Rust transient-systemd-unit self-updater** (SHA-256 verify, SQLite `VACUUM INTO` backup, atomic `/opt/orbit-hub/current` symlink swap, `/up` health probe, automatic rollback on failure — matching `orbit-agent`'s `tool.release`). **Swamp is completely eliminated from production operations.**
- A central Swamp may be a **client** of the Hub's HTTP API, as any caller with Hub access is. The Hub schedules and owns the runs of a `workflow` Project schedule and their Instances. It never calls Swamp, holds no workflow or upgrade policy, and puts no Swamp binary or credential into an Instance ([Workflows outside Orbit](../concepts/schedules.mdx#workflows-outside-orbit)).

### 12. Production Ingress Cutover Without `caddy.adopt` (Slice 6)
- Cut over `ingress` (Node 1841) and `services` (Node 17) via a **one-time Let's Encrypt cert directory copy** into Omega's managed `<prefix>-caddy` storage dir, verifying routes on coexistence `:8480/:8443` via `admin.sock`, followed by one atomic `:80/:443` swap. Zero permanent `caddy.adopt` code anywhere.

### 13. No Permanent Live-Adoption Subsystem (Slice 6 & Ext 7)
- **Discard `wip/prod-data`'s 7,537 LOC and `/nodes/{node}/data*` endpoints.** Do not build permanent adoption APIs or `adopted` forks in core databases/processes/schedules. During the one-time cutover of `services-postgres`, `services-valkey`, PowerSync, and Plausible, simply register the resources in Omega and apply a one-time adjustment so Omega manages them normally.

### 14. AI Router In-Process Collector + SQLite Snapshot (Ext 2)
- Run the AI Router collector **in-process inside `crates/ext-ai-router`** on Hub, store the quota/model snapshot with its pins and released versions in **SQLite** (`ai_router_snapshots`), push the public catalog to Conn Servers over a `tokio::sync::watch`, and serve all external clients over HTTP (`ai-router:*` / `collector.ai-router.orbit`). Eliminates the separate `orbit-ai-router-collector` binary/Process/Route/firewall rule, temporary Valkey server, Slice 6 Valkey cutover, and `setup.rs` polling loop.

### 15. Vault Sync — Event-Driven + Pinned `bw` CLI Exception (Ext 5)
- Replace the periodic Vault polling timer with **event-driven DB lifecycle hooks** (`database_user` create/rotate/destroy) + manual `vault:sync` for drift repair.
- **Documented Charter Exception:** Keep the pinned SHA-256 official Bitwarden CLI (`bw`) on the Hub host (running in a `0700` RAM-only `tmpfs` temp dir wiped immediately on exit, secrets via stdin/env only, never CLI args) rather than re-implementing Bitwarden's multi-layer org-key crypto protocol.

### 16. Split Worker/Web Production Btrfs Deploys
- **Optional `worker_node` split placement:** Production Instances may optionally name a separate `worker_node` alongside their serving web `node`, reusing the existing `app-prod` role (no new core role) so single-node production deploys stay unchanged when `worker_node` is unset.
- **Incus `:8444` peer LAN Btrfs push-refresh:** Built workspaces are staged into a custom filesystem volume on the worker's `orbit-releases` Btrfs pool, snapshotted per revision, and pushed directly to the serving web node's Incus `:8444` HTTPS API with mTLS client auth and pinned target server certificate (`mode: "push"`, `refresh: true`, `volume_only: false` so snapshots travel for incremental Btrfs `send -p` deltas). Before each push, the worker lists that server's `host:port` in `restricted.migrations.servers` of its own restricted project, where Incus has that key (7.8 and later refuse the push without it). On the web node, each release container CoW-clones its writable workspace volume locally from the received staging snapshot (`source.type = "copy"`, `volume_only: true`).
- **Stamped `.orbit-release` readiness check:** Stripped web workspaces omit `.git` and carry a root `.orbit-release` stamp (`commit=<sha>\ninstance_id=<id>\n`). Container readiness verification keeps `git rev-parse HEAD` whenever `/srv/workspace/.git` exists and falls back to verifying `commit=<sha>` in `/srv/workspace/.orbit-release` when `.git` is absent.
- **Split admission & host-proportional limits:** Hub tracks capacity reservations per `(operation_id, node)` so one split deploy reserves independently on `worker_node` (`need_build`: +1 GiB build headroom) and `node` (`need_web`: `live_resident + live_swap + 256 MiB` web headroom). Production release containers cap cgroup limits to `min(8 GiB, floor(75% host RAM))` (512 MiB floor) and `min(4, host CPUs).max(1)` so small 1.8–2 GiB web hosts never receive oversized 8 GiB / 4 CPU cgroup limits.

### Extension Architecture Notes (Ext 1–8)
- Add an `Extension::encrypted_tables()` / `rotate_keys()` hook to `crates/extension` so `APP_KEY` rotation covers extension secrets.
- Keep extension workloads (`ci-runner`, `metrics`, `analytics`) as extension-managed `bollard` Docker `Process`es — never leak extension names into core node roles.

## Hard Invariants (Enforced on Every PR, Implementation, and Review)

1. **Zero `tokio::time::sleep` polling loops** where NATS KV `watch()`, NATS Request/Reply, or `tokio::sync::{watch,Notify,Mutex}` applies.
2. **Zero `ufw` or `nft` CLI calls** outside the single isolated ~40-LOC Beast coexistence shim.
3. **Zero new bash scripts** when a Rust crate exists (`orbit-incus`, `orbit-firewall`, `orbit-host`, `bollard`, `reqwest`). *(Explicit documented exception: pinned official `bw` CLI in `ext-vault` on `0700` tmpfs.)*
4. **Zero pre-v1 rolling-upgrade feature flags** (`agent_features`).
5. **Zero untyped `serde_json::Value` in-process RPC wrappers** — use typed Rust APIs inside the workspace.
6. **Review bar (1 pass, blockers only):** One fresh read-only static reviewer per family grades against **security, data loss/corruption, broken user-facing API/MCP contracts, reachable panics/crashes, and Hard Invariants 1–5** — explicitly flagging legacy old-Orbit parity baggage, polling loops, CLI shell-outs, and redundant layers. Never demand 1:1 PHP/Ansible/Swamp parity, style polish, extra test permutations, or rare theoretical races. Verify small blocker fixes directly by diff rather than launching a full-family re-review; never exceed 2 passes total (if a fix fails twice, escalate once as a brief redesign note instead of looping). Non-blocking findings go to a post-slice hardening backlog and never freeze a slice.
7. **Stay on the locked Charter:** Do not reopen settled architectural decisions or trigger mid-slice resets. Implement remaining slices straight through on this stack.
