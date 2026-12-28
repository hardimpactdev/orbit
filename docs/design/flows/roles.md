# Role convergence (role add, converge, remove)

`node:role:add NODE ROLE`, `node:role:add NODE ROLE --converge` and `node:role:remove NODE ROLE` for Omega's roles: `hub`,
`app-dev`, `app-prod`, `database`, `websocket`. The add and the converge apply the same phases; the converge repairs drift on
a role the node already has. Beast joins in slice 2 as a real app-dev node.

The charts are Orbit's `docs/cli/node/role-add.mmd`, `role-converge.mmd` and `role-remove.mmd`, copied, with each Ansible phase
replaced by agent orders. Branches for roles Omega does not have (ingress, router, analytics, swamp, metrics, ci-runner,
proof places) are left out. Changes are marked `deviation:`.

Orbit sources read:

- main: `docs/cli/node/role-add.mmd`, `role-converge.mmd`, `role-remove.mmd`, `docs/reference/node-provisioning.md`
- `instance-host.yml`, `instance-pool-create.yml`, `instance-image.yml` (the app-dev Instance host:
  pool, image, ARC cap, shared folders, common ACL), `tasks/production-release-host.yml` (app-prod), `tasks/websocket.yml`
- the Rust migration branch: the old Rust Hub's `cluster-tool-node-design/node-role-{add,converge,remove}.mmd` and
  their `-review.md`; `src/families/node_tool/roles.rs`, `role_remove.rs`; the branch's `docs/cli/node/role-remove.mmd`
  (rewritten as engine steps)
- `apps/agent` primitives on main (`package.ensure`, `file.ensure`, `config.apply`, `systemd.unit.ensure`, `incus.*`,
  `ufw.ensure_rule`, `account.ensure`, `docker.*`)
- `/Users/nckrtl/apps/orbit-omega-panel-old/charts/target/node/role-add.mmd` (target: orders per role phase)

## Role add and converge

```mermaid
sequenceDiagram
  %% Copied from Orbit docs/cli/node/role-add.mmd and role-converge.mmd. Ansible phases replaced by agent orders.
  %% kind: node.role_add · node.role_converge
  autonumber
  participant C as Caller<br/>HTTP API · MCP
  participant G as Hub
  participant B as NATS
  participant A as Target agent<br/>gets the role
  participant M as Fleet agents<br/>role participants
  C->>G: node:role:add NODE ROLE [--converge]
  Note over G: Check recorded state
  %%> use recorded Node eligibility, role compatibility and singleton ownership; admission contacts no Node
  %%> one add, converge or remove per Node (operation.target_busy)
  %%> converge: the role is active, failed at a converge step, or provisioning for more than 11 minutes with no Operation on it
  %%> deviation: no node-access check by WireGuard identity; the Node must be online (heartbeat) instead of "recorded SSH management"
  Note over G: Claim the role and Node
  %%> an add records the role provisioning; a converge keeps an active role active
  G-->>C: 202 Accepted
  G->>B: Apply prerequisites
  B->>A: os.release.read (new) · package.ensure per pinned package
  %%> an unsupported Ubuntu release refuses before any change
  %%> deviation: no Swamp Ansible bootstrap and no Tool Manager phase: the agent installs packages itself
  G->>B: Apply the role
  B->>A: account.ensure · file.ensure · config.apply · systemd.unit.ensure · role resources (below)
  %%> the role's files, units, ports and storage owner and mode; protected paths are refused before any host work
  %%> app-dev / app-prod: install Incus or upgrade an older version to the pin, pool, bridge, project, profile, common ACL, stock image, runtime folder, egress proxy, ZFS ARC cap
  %%> deviation: on Beast, Omega's own Incus project omega-instances and its own pool on a new dataset of the fast pool; it never touches the old Orbit's pools, projects or Caddy
  opt role needs certificates
    Note over G: Sign role certificates<br/>Hub step
    %%> deviation: not in slice 2 (no Omega CA yet); Caddy serves *.omega behind the old Orbit's Caddy
  end
  G->>B: Publish role sites
  B->>M: route.caddy_converge
  %%> Caddy refuses an invalid configuration through admin.sock and keeps serving its previous one
  G->>B: Open the firewall
  B->>A: ufw.ensure_rule per rule
  %%> specific allows before isolation denies and broader peer trust; unrelated rules stay
  %%> deviation: no private DNS phase: *.omega resolves through the old Orbit's VPN DNS (slice 2 decision)
  G->>B: Check the role
  B->>A: systemd.unit.read · tcp.listen.read · http.probe
  %%> the one end check: services, ports, sites and rules are in place
  alt every phase passes
    Note over G: Role active · phase digests recorded
    %%> a repeated converge skips phases whose input did not change
  else a phase fails
    Note over G: Add: role failed at converge:STEP<br/>Converge: an active role stays active
    %%> finished host changes remain, no rollback; recover with --converge
  end
```

### Orders per role ("Apply the role")

| Role | Orders | Check |
| --- | --- | --- |
| all | `package.ensure` per pinned package; `account.ensure` `orbit-*` accounts; `file.ensure` runtime folder link | Packages at their pins |
| `hub` | `file.ensure` NATS config and units; `systemd.unit.ensure` `nats-server`, `orbit-hub` | Units active; NATS answers |
| `app-dev` | Incus: `package.ensure` (install the pinned base and client or upgrade an older version, include the VM package only if installed, then wait for Incus); `incus.pool.read`, then pool create **(new: `incus.pool.ensure`)**: btrfs dir on a nested node, a new dataset of the chosen zpool on a real node; `incus.network.ensure` bridge; `incus.project.ensure` `orbit-instances` (`omega-instances` on Beast); `incus.profile.ensure` default profile (root disk, port isolation, runtime folder read-only); `incus.acl.ensure` common NIC ACL; stock image build through a typed guest recipe (`incus.image.ensure`: a build container, commands with explicit argv and files written through the Incus file API, then publish under the alias; the image name's digest covers the whole recipe, so the first converge after the agent update rebuilds the image once and the same recipe never builds again); `file.ensure` + `systemd.unit.ensure` egress proxy; `file.ensure` ZFS ARC cap (real node). Caddy: `file.ensure` binary, base JSON config; `systemd.unit.ensure` (`caddy run --resume`); whole-config load through `admin.sock` | Pool, project, profile, image alias present; Caddy runs and applies the configuration |
| `app-prod` | As app-dev with the release pool and project `orbit-releases`, the production runtime folder without dev tools, the power helper for preparation sleep; on a non-nested node without other swap, `zram-swap.service`, which runs the agent's own `zram-swap` command | Same; `zram swap` drifts while swap is off |
| `database` | `package.ensure` Docker; `systemd.unit.ensure` docker | Docker answers |
| `websocket` | Run the pinned Reverb container with a read-only registry directory. Configure its private listener through Caddy. | The agent checks the local listener, then watches the registry and replaces `apps.json` atomically. |
| `nats` | None for adoption. `orbit-hub broker-adopt --node <name>` (`3D-5`) adopts an installed broker in place: it runs the read-only `broker-probe` checks (a managed node through its Orbit Agent's `nats.inspect`, the agentless serving Hub through a local read), then records the node's `active` `nats` row and the verified broker settings in one `BEGIN IMMEDIATE` transaction. It never restarts the broker or writes its config, certificates or `JetStream` store. `broker-unadopt` undoes only that record, and refuses when anything changed since. SQLite keeps one `nats` row at most (`node_roles_single_nats`). Relocation (`3J-4`) comes later. | Doctor compares `nats` like every other role. |
| `bus` | The pinned `orbit-bus` build, its config (`bus.json`, only root reads it) and `orbit-bus.service`, in one install that puts the former server back when the new one doesn't listen. `orbit-hub bus-config` prints the same config for a Hub whose own node has no Orbit Agent, and records that node as the holder. SQLite keeps one `bus` row at most (`node_roles_single_bus`). | The unit runs and its process holds the UDP port |

Every order is desired state: it reads, changes only what differs, and answers a change count. A converge sends the same
orders; unchanged phases may be skipped by digest, but the check always runs.

On an app-dev Node, Orbit can repair a stopped Instance's network configuration and wait-online mask through the local container socket. A running Instance reloads systemd when the mask changes. Node files and units use typed requests inside the agent.

## Role remove

The agent stops applying registry updates before websocket teardown starts. If preflight refuses removal, the watcher returns to its previous state. If teardown fails after preflight, the watcher stays off until the listener is configured again.


```mermaid
sequenceDiagram
  %% Copied from Orbit docs/cli/node/role-remove.mmd (main, and the branch's engine version).
  %% kind: node.role_remove
  autonumber
  participant C as Caller<br/>HTTP API · MCP
  participant G as Hub
  participant B as NATS
  participant A as Target agent
  participant M as Fleet agents
  C->>G: node:role:remove NODE ROLE [--purge-data]
  Note over G: Validate
  %%> the role is active or failed; provisioning or removing is refused until stale (node_role.claim_busy)
  %%> app-dev and app-prod have no Route targets and no Instances (instance.host_busy)
  %%> deviation: no --offline (refused in Orbit too until built); no WireGuard node-access check
  alt the role never touched the Node
    Note over G: Delete the role<br/>no orders
    G-->>C: 202 Accepted, already succeeded
  else the role may have changed the Node
    Note over G: Mark removing
    G-->>C: 202 Accepted
    G->>B: Withdraw from the fleet
    B->>M: route.caddy_converge without the role's sites
    G->>B: Remove the role
    B->>A: systemd.unit.ensure absent · file.ensure absent · ufw.ensure_rule absent · incus.* absent (images, profile, project, bridge when unused)
    %%> role data, release data and container volumes stay unless --purge-data
    opt --purge-data
      B->>A: docker.volume.ensure absent · file.ensure absent (data folders)
    end
    G->>B: Check the removal
    B->>A: systemd.unit.read · file.read · incus.project.read
    %%> the one end check: the removed files, units and containers are gone
    alt every order passes
      Note over G: Delete the role
    else an order fails
      Note over G: Role failed at remove:STEP
      %%> finished steps stay; each removal order is safe to repeat
    end
  end
```

## Deviations

- HTTP/MCP caller; the Node must be online by heartbeat instead of reachable over SSH; no WireGuard node-access check.
- No Ansible or Tool Manager bootstrap; the agent installs pinned packages with `package.ensure`.
- No role certificates and no private DNS phase in slice 2: `*.omega` passes through the old Orbit's DNS and Caddy.
- On Beast: Incus project `omega-instances` and Omega's own pool on a new dataset of the fast pool; the old Orbit's pools,
  projects and Caddy are never touched. Omega's Caddy listens on a local port.
- Only Omega's five roles; Orbit's other role branches are left out.

## Review notes on Orbit's charts

From the old Rust Hub's `node-role-*-review.md` and this reading:

1. `role-remove.mmd` (branch engine version) dropped the "Require drained CI" step and the separate "Check the removal"
   phase, although the review requires both. The removal check must stay as its own step.
2. "The role never touched the Node" relies on a durable record (`neverTouchedNode`) that cannot be inferred from a failed
   assignment; the chart should say the record is written by the first run, not derived.
3. `role-add.mmd` says the add "contacts no Node" at admission but needs the Node's OS release; it is read in the first
   phase, so an unsupported Node gets a role record `failed` instead of a refusal. Acceptable, but the chart should say so.
4. Node add and Node converge embed role work under their own Operation; the role charts do not show that a role phase can
   run under another kind, which matters for the Node lock.
5. The app-dev "Apply the role" note on `main` mixes CI-only and proof-place branches into one phase; each is its own set of
   resources and should be its own phase.

## Open questions

Original 2026-12-07 scope notes (operations & user-facing contracts). **Implementation mechanics are governed by [../architecture-charter.md](../architecture-charter.md)** (pure netlink default-drop `crates/firewall` + 40-LOC Beast UFW shim, static `NO_PROXY`, Rust `orbit-proxy`, managed Caddy `admin.sock` JSON API without `caddy.adopt`).

1. **One action per role or orders per phase.** Decided: one whole action per role (whole actions, see
   [README](/design/flows#decided)). The action reports its phases (prerequisites, role, sites, firewall, check) as progress and
   in the receipt, so a failure names the phase. Converges skip unchanged items by digest; that is the fast-converge work in
   slice 5.
2. **Pool on Beast.** Decided: the Hub names the parent dataset (`fast/omega-instances`) in the order; the agent creates
   the dataset and the Incus pool when absent and refuses any other existing pool of that name.
3. **Caddy port on Beast.** Decided (slice 2): a role setting `caddy_http_port` for app-dev; the old Orbit's Caddy forwards
   `*.omega` to it.

## Built code compared

`origin/main` (`crates/agent/src/executor/{role.rs,converge.rs}`, `crates/agent/src/executor/roles/`,
`crates/hub/src/operations/{converge.rs,relocate.rs}`, `crates/hub/src/operations.rs`):

- **Matches:** role add, converge, relocate, and remove install and remove what each role needs, idempotently, with every
  name prefixed and serialized by `/var/lib/<prefix>/agent/roles.lock`; each step reports whether it changed. Shared parts
  stay while another role uses them, and removal keeps data unless `purge`. The `database` role installs Docker only
  (`database:server:create` runs the PostgreSQL container). The `app-dev` and `app-prod` host parts match Orbit's: pinned
  Incus, pool (created and removed automatically on nested btrfs nodes under `nested_pool_source` with ownership key
  `user.<prefix>.instance-host`), bridge, restricted project, default profile with port isolation, the common guard NIC ACL
  (`<prefix>-instances`, blocking PostgreSQL and Reverb ports on the node's own addresses while admitting bridge ingress),
  read-only runtime folder, and stock image built in a build container and published under an alias. Removal refuses
  `instance.host_busy` while containers exist. Each role's SHA-256 plan digest is stored in
  `/var/lib/<prefix>/agent/roles/<role>` and checked continuously by the observer (`roles::check`: packages, unit states,
  watched paths); `node.converge` (including a `roles`-scoped converge) skips roles whose plan digest matches and have no
  drift unless `full` is set. After a Hub restart, `node.converge` rebuilds its plan from the stored Operation input
  and current records. Standalone role Operations interrupted by a restart fail and can be retried.
- **Differs:**
  - One `role.add` action per role (and one `node.converge` action per node for a role batch) without separate
    prerequisites/sites/firewall/end-check phase orders (`WaitHttp` and service checks run inside the role's steps).
  - No separate `node.role_converge` Operation kind; `node.converge` with a `roles` scope converges specific roles (and a
    repeat `role.add` converges a failed role).
  - A non-nested ZFS node must already have its Incus pool; the Hub does not yet pass a parent dataset for the agent to
    create (open question 2).
  - While `ORBIT_INSTANCE_PROXY` can wire containers to an existing proxy, the role does not install an egress proxy
    service, ZFS ARC cap, or OS release check.
