# Websocket app setup (Reverb)

The `websocket` role runs one Reverb server, `orbit-reverb`, that serves many Reverb apps from a registry. The Gateway owns
the registry: each app's ID, key and secret, and a revision that grows with every change. Flows: create and destroy an app,
and attach one to an Instance (`instance:websocket:add`).

The chart is Orbit's `docs/cli/websocket/app-create.mmd`, copied. Orbit starts no node work for an app: each Reverb process
pulls the registry from the Gateway every 30 seconds and reports the revision it applied. Slice 2 decided that the agent hands
the snapshot to Reverb instead and checks it, with no runtime reports yet. That is the one large deviation.

Orbit sources read:

- main: `docs/cli/websocket/app-create.mmd`, `app-destroy.mmd`, `sync.mmd`, `docs/reference/websocket-apps.md`,
  `docs/cli/instance/websocket-add.mdx`
- branch `feat/gateway-rust-migration`: `apps/gateway-rust/websocket-create-r2/app-create.mmd`,
  `websocket-sync-r2/sync.mmd`, `src/families/core_ops/websocket_admission.rs`
- `/Users/nckrtl/apps/orbit-omega-panel-old/charts/target/websocket/` (`app-create`, `registry-snapshot`, `runtime-report`)

## Chart

```mermaid
sequenceDiagram
  %% Copied from Orbit docs/cli/websocket/app-create.mmd.
  %% kind: websocket.app_create
  autonumber
  participant C as Caller<br/>HTTP API · MCP
  participant G as Gateway
  participant B as NATS
  participant A as websocket agent
  participant R as Reverb<br/>on websocket Node
  C->>G: websocket:app:create<br/>NAME
  Note over G: Save the app, revision N<br/>record Operation
  %%> requirements: a Node has the websocket role; the name is free and not `gateway` (validation.failed); at most 10,000 apps (websocket.app_limit)
  %%> generates the app ID, key and secret; the secret is stored encrypted and never returned
  %%> saves the app and registry revision N in one transaction; the Operation waits for revision N
  G-->>C: 202 Accepted<br/>Operation · app ID, key
  %%> deviation (Orbit R1: no node run; Reverb pulls the registry itself every 30 s): slice 2 decided the agent applies it; no runtime reports yet
  par each websocket Node
    G->>B: Apply the registry<br/>snapshot N
    B->>A: websocket.registry_apply
    A->>R: write the snapshot Reverb reads · notify registry changed
    A->>R: Pusher-signed GET /apps/ID/channels until 200
    %%> Reverb adds the app without a restart; existing connections stay open (Orbit's behaviour, kept)
    A-->>G: applied revision N
  end
  alt every Node applied N
    Note over G: Close the Operation<br/>succeeded · app served
  else a later revision replaced it
    Note over G: Close the Operation, failed<br/>websocket.registry_superseded
  else a Node did not apply in time
    Note over G: Close the Operation, failed<br/>websocket.registry_pending
    %%> the saved app stays; websocket:sync sends the current revision again
    %%> deviation: the bound is the order's budget (25 s check), not Orbit's 5 minutes of missing reports
  else a websocket Node was offline
    Note over G: Close the Operation, failed<br/>websocket.registry_pending
    %%> the offline Node owes revision N (websocket:registry:show lists it in pending); it gets no order now
  end
  loop every 30 s
    G->>B: websocket.sync for online Nodes that owe the current revision
    %%> deviation (Orbit: Reverb pulls every 30 s): the Gateway pushes; a returning Node drops destroyed apps and serves new ones
  end
```

An Instance reaches an app only through a websocket Node that confirmed the app's last change (the revision that created
or last rotated it, or later in the same epoch); with none, `instance:websocket:add` is refused `websocket.registry_pending`.

## Sync (`websocket:sync`)

Orbit's `docs/cli/websocket/sync.mmd`: no app change and no new revision; every required runtime confirms the current
revision. Here the Gateway sends `websocket.registry_apply` without an app check to every online websocket Node; the
agent publishes the snapshot and waits until Reverb's runtime report (at most 15 s old, Orbit's rule) names that epoch at
that revision or later. The same apply runs after `role.add` of `websocket` (also within `node:add` and
`node:role:relocate`), for each websocket Node `node:converge` converges, and every 30 s for online Nodes that owe the
current revision.

Destroy is the same chart with the app absent from the snapshot and the check requiring both Reverb's fresh serving runtime report (epoch at that revision or later, at most 15 s old) and HTTP `404` on the signed request; Reverb closes that app's
sockets with code `4001`. An app attached to an Instance cannot be destroyed.

## Orders

| # | Order | Input | On the node | Check | Reports | Repeat |
| --- | --- | --- | --- | --- | --- | --- |
| 1 | `websocket.registry_apply` (per websocket node) | Full snapshot (`schema_version`, `epoch`, `revision`, apps), the app to check, present or absent, or no check (sync, role add, converge, catch-up) | Write the snapshot atomically to the file Reverb's local registry endpoint serves (0640); notify Reverb; signed `GET /apps/<id>/channels` and Reverb's runtime report | 200 when present; fresh serving runtime report (epoch at revision or later, at most 15 s old) and 404 when absent; with no check, the same serving runtime report; within 25 s | Applied revision | Yes. A revision lower than the file's is refused, so a late resend never rolls the registry back |

## Attach to an Instance (`instance:websocket:add`)

```mermaid
sequenceDiagram
  %% Copied from Orbit's instance:websocket:add (docs/cli/instance/websocket-add.mdx; target chart in orbit-omega-panel-old).
  %% kind: instance.websocket_add
  autonumber
  participant C as Caller<br/>HTTP API · MCP
  participant G as Gateway
  participant B as NATS
  participant A as app-dev agent
  C->>G: instance:websocket:add APP --instance
  Note over G: Check access and app<br/>one app per Instance
  %%> `gateway` cannot be added (websocket.app_reserved); the same app again is skipped (websocket.attachment_unchanged)
  G->>G: Write the stored keys<br/>BROADCAST_CONNECTION · REVERB_*
  %%> REVERB_HOST=reverb.orbit, REVERB_PORT=8443, REVERB_SCHEME=https; a second app replaces the first one's values
  G->>B: Write .env and open the path
  %%> deviation: writes .env now (slice 2), instead of waiting for env:sync
  B->>A: incus.acl.ensure (reverb host:8443 only) · file.ensure(at) hosts line · dotenv.ensure(at) keys
  G-->>C: Attachment (key names only)
  %%> deviation: no --public (production public Route publication) in slice 2
```

## Deviations

- The agent applies the registry (`websocket.registry_apply`) and checks the app; Orbit's Reverb pulls from the Gateway and
  reports its applied revision with its boot identity. Slice 2 decided "no registry or runtime reports yet".
- The pending bound is the order's 25 s check, not 5 minutes of missing reports. An offline Node fails the change at once
  with `websocket.registry_pending`.
- Reverb does not pull from the Gateway every 30 s; the Gateway sends the registry every 30 s to online Nodes that owe it.
- `instance:websocket:add` writes `.env` in a short Operation; no `--public`.
- HTTP/MCP caller; no node-access check by WireGuard identity.

## Review notes on Orbit's charts

1. `app-create.mmd` has no branch for "no Reverb process exists at all": the Operation waits 5 minutes and fails
   `websocket.registry_pending`. Gateway-rust added an admission refusal `websocket.runtime_unavailable` (no websocket role or
   no runtime report within 15 s), which the chart should show; its own `sync.mmd` says runtime coverage is not an admission
   requirement, so the two disagree.
2. Gateway-rust's chart has PHP prepare the credentials, while its code generates them in Rust (`websocket_admission.rs`).
   The chart should match the code.
3. Orbit's `instance:websocket:add` page says a container on the websocket node itself cannot use the private path
   (the listener refuses the local bridge). No chart draws that refusal; in Omega's nested fleet app-dev also holds the
   websocket role, so it is the normal case there. See open question 2.

## Open questions

Original 2026-12-07 scope notes (operations & user-facing contracts). **Implementation mechanics are governed by [../architecture-charter.md](../architecture-charter.md)** (upstream Laravel Reverb in Docker with read-only bind-mounted `apps.json` synced via NATS KV `watch()`, no on-node Composer, no loopback Caddy HTTPS site, no multi-node consensus; Gateway → HUD stays on NATS WebSockets).

1. **Reports.** Decided: as Orbit. The Gateway waits for each Reverb process's runtime report, so a restarted process cannot
   confirm with stale state.
2. **Reverb on the same node as the Instances.** Decided: as Orbit. The 8443 listener accepts the Instance bridge on the
   websocket node, guarded by the container ACL to port 8443 only.
3. **Parallel apply.** Decided: send to all websocket nodes at once and record each node's revision.
4. **`.env` on attach.** Decided: written on add (built); the stored keys stay the source.

## Built code compared

`origin/main` (`crates/agent/src/executor/roles/websocket.rs`, `executor/websocket.rs`, `observer/websocket_runtime.rs`,
`roles/access.rs`; Gateway `api/websockets.rs`, `db/websockets.rs`, `api/instances/attachments.rs`):

- **Matches:** the role installs `orbit-reverb` at a pinned commit and runs `orbit:reverb:start` against a registry URL, so
  Reverb still pulls a snapshot as in Orbit, from a local bearer-checked HTTPS endpoint that serves the file the agent writes.
  The Gateway seals every order to each node's X25519 seal key, sends `websocket.registry_apply` (and `websocket.app_rotate`)
  to every websocket node in parallel with deterministic order IDs, and records each node's applied epoch and revision
  (`websocket_nodes`, shown by `GET /websocket-registry`). Per-node registry applies are serialized by an exclusive file
  lock (`websocket.registry_busy`); a node refuses a snapshot of the same epoch with a lower revision
  (`websocket.registry_superseded`). `registry_apply` writes atomically, notifies Reverb, checks with a Pusher-signed
  request within 25 s, and keeps Reverb's Instance listener (`reverb.<suffix>:8443` on the node's private address and
  Instance bridge, its certificate from the node CA under the Fleet Root CA, guarded by the container ACL).
  `instance:websocket:add` writes `REVERB_*`, an ACL rule to the listener and the hosts line `reverb.<suffix>`; the
  container trusts the listener through the Fleet Root CA its image carries. Create
  generates ID, key, and secret and bumps the revision; `gateway` is reserved; an attached app cannot be destroyed;
  `websocket.app_create`, `websocket.app_destroy`, and `websocket.app_rotate` resume across Gateway restarts. On the agent
  side, `observer::websocket_runtime` now accepts Reverb boot (`POST /processes/<id>/boots`) and runtime report
  (`PUT /processes/<id>`) requests proxied by Caddy over a Unix socket, persists `<state>/websocket-runtime.json`,
  publishes `<prefix>.agent.<node>.websocket_runtime`, and answers `websocket.runtime_read`.
- **Differs:**
  - The Gateway does not yet subscribe to `<prefix>.agent.*.websocket_runtime` or wait on Reverb runtime reports to confirm
    `websocket.registry_apply`; the agent's Pusher HTTP API check still stands in for confirmation (open question 1
    partially built: agent collection and publish are built, Gateway consumer is pending).
  - The listener's certificate comes from the websocket node's own CA, an intermediate of the Fleet Root CA that the
    Gateway issues per node (see `docs/concepts/certificates.mdx`); no per-listener trust reaches the container.
  - The listener binds the bridge only when the node has it when the registry is applied.
