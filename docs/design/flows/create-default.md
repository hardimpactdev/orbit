# Create the default Instance (the seed)

`instance:create PROJECT NODE default` on an app-dev node. The default is the only Instance built from the stock image. It
runs no Conn Server. Its seed snapshot `seed-<commit>` is the source every other dev Instance of the Project clones.

The chart below is Orbit's `docs/cli/instance/container/create-default.mmd`, copied. Each Swamp step became the agent orders
that do the same work, in the same order, with the same checks. Every change is marked `deviation:` with its reason.

Orbit sources read:

- `docs/cli/instance/container/create-default.mmd` (the chart copied here)
- `docs/cli/instance/container/create-engine.mmd`, `docs/reference/gateway-engine.md#instancecreate` (how a Swamp create
  became small orders)
- The original `instance-container-phase.yml` playbook (phases `container`, `workspace`, `processes`, `php_index`, `seed`)
- `apps/agent/crates/executor-core/src/action.rs` and `docs/reference/executor.md` on main (the primitives named below)
- `/Users/nckrtl/apps/orbit-omega-panel-old/charts/target/instance/create.mmd` (target shape: orders over NATS, receipts
  per phase, HTTP/MCP caller)

## Chart

```mermaid
sequenceDiagram
  %% Copied from Orbit docs/cli/instance/container/create-default.mmd. Swamp, ssh and Ansible replaced by Gateway → NATS → agent.
  %% command: instance:create PROJECT NODE default
  %% kind: instance.create
  autonumber
  participant C as Caller<br/>HTTP API · MCP
  participant G as Gateway
  participant B as NATS
  participant A as app-dev agent<br/>orbit-agent
  participant K as Container<br/>via the agent
  C->>G: instance:create<br/>PROJECT NODE default
  %%> deviation: HTTP/MCP caller lane, no CLI (Omega has no CLI)
  Note over G: Validate, reserve default<br/>address · .env
  %%> Requirements (Orbit):
  %%> - the target Node is an active `app-dev` Node
  %%> - deviation: no node-access check by WireGuard identity; Omega has bearer auth only, no WireGuard identity yet
  %%> - the Project has no default Instance anywhere in the fleet; its other Instances are made on this Node
  %%> - a web-serving Project names its PHP version, and the runtime folder holds that build
  %%> - deviation: no nested-fleet branch; no slice 2 Project is a nested-fleet Project
  %%> Result:
  %%> - the default is reserved with its runtime record and Route; no T3/Conn port
  %%> - `.env` is rendered from the Project's env template
  %%> - deviation: the GitHub App read token goes into the fetch order, not a vault; the agent keeps it in memory only
  %%> - a retried create records the Project's current development Processes in this transaction
  Note over G: Commit, publish first orders<br/>answer 202
  %%> deviation: the Gateway records step rows and publishes orders (ADR 0271 state machine), instead of starting one Swamp run
  G-->>C: 202 Accepted<br/>Operation ID
  par Launch the container
    G->>B: orders: acl · launch · names · start
    B->>A: incus.acl.ensure · incus.instance.ensure · file.ensure(at) · hostname.ensure
    %%> What it does (Orbit's container phase):
    %%> - the container's own NIC ACL, which lets only the Node's Caddy reach port 8080
    %%> - create from the stock image with the reserved bridge address; the profile gives port isolation and the read-only runtime folder
    %%> - the presented machine name in /etc/hostname, /etc/machine-info and the 127.0.1.1 line of /etc/hosts before the first start, then start
    %%> deviation: Omega's Incus project `omega-instances` and its own pool on Beast (ZFS) and the nested app-dev (btrfs), not Orbit's `orbit-instances`
    %%> deviation: no development mail units (not in slice 2's families)
  and Fetch the branch
    G->>B: order: repo fetch
    B->>A: git.fetch (Node mirror, https + token)
    %%> fetches the default branch into the Node's mirror; the token stays on the Node, in memory
  end
  A-->>G: receipts<br/>container · commit
  opt database on a Database server
    Note over G: Create the database<br/>child database.create
    %%> the database family creates the owner and the database (database.md); the container needs its database access rule
  end
  G->>B: Prepare the workspace
  B->>A: git.bundle.ensure · file.ensure(at) · git.fetch(at, bundle) · git.checkout(at) · dotenv.ensure(at)
  A->>K: branch in as a bundle, check out in /srv/workspace as `agent`, write .env
  %%> What it does:
  %%> - pushes the default branch in as a bundle and checks it out in /srv/workspace as `agent`, with group, setgid and default ACLs
  %%> - writes .env for the app account; writes no /etc/orbit/instance, so no Conn Server starts here
  loop each dev deploy step
    G->>B: Run dev deploy step
    B->>A: instance.run_step (new)
    A->>K: run the step as `agent`, HOME=/home/agent
    %%> the Project's development deploy steps in list order: install dependencies and migrate
    %%> deviation: one order per step, so a failure names the step and a retry resumes there (Orbit ran them in one Swamp step)
  end
  G->>B: Start Processes
  B->>A: file.ensure(at) units + env · systemd.manager.ensure(at) · systemd.unit.ensure(at)
  A->>K: FrankenPHP on 8080, Process units, start, wait active
  %%> What it does:
  %%> - FrankenPHP as `orbit-frankenphp.service` on port 8080; only the bridge peer with X-Forwarded-Proto: https sets PHP's HTTPS scheme
  %%> - the Project's development Processes as `orbit-process-<id>-<name>.service`; each environment file root only
  %%> - nonblocking starts, then a bounded readiness check per running unit; a Process whose desired state is stopped is installed, not started
  opt web-serving Project
    G->>B: Create the Route<br/>route.caddy_converge
    %%> deviation: Omega's Route family renders every site of the Node's Caddy (route.caddy_converge), not Orbit's route.create child
  end
  G->>B: Take the seed snapshot
  B->>A: systemd.unit.ensure(at) stop · file.ensure(at) seed files · incus.snapshot.ensure next- · snapshot rename (new) · start
  A->>K: stop Processes, seed files + manifest, snapshot seed-<commit>, start
  %%> What it does:
  %%> - stops the Processes for a moment and snapshots the container as `seed-<commit>`, which clones copy
  %%> - writes the seed files and /etc/orbit/seed-manifest.json right before the snapshot
  %%> - takes `next-<commit>` and renames it, so a failed take never leaves a half seed under the real name
  %%> deviation: php_index phase (Phpactor index) lands in slice 4 with the Project import; slice 2 seeds have no index
  %%> deviation: no inner volume half; no nested fleet
  alt all orders pass in budget
    A-->>G: last receipt<br/>seed name, commit
    Note over G: Record default Instance<br/>active · seed commit
  else an order fails or the budget ends
    A--xG: failed receipt<br/>step, error_code
    G->>B: Stop the container, withdraw the Route
    Note over G: Record the failure
    %%> What stays: the reservation, runtime, container, workspace and owned databases, for a retry
    %%> a retried create runs the orders again; each does only what is missing
  end
  loop until terminal
    C->>G: GET /operations/{id}
    G-->>C: status + result
  end
```

## Orders

Names are Orbit's agent primitives on main (`apps/agent`), where one exists. **(new)** marks a primitive Omega must add.

| # | Order | Input | On the node | Check | Reports | Repeat |
| --- | --- | --- | --- | --- | --- | --- |
| 1 | `incus.acl.ensure` | Project, ACL `instance-<id>`, rules (only the node's Caddy to port 8080) | One network ACL | ACL equals the rules | Change count | Yes (desired state) |
| 2 | `incus.instance.ensure` (create from image **(new input)**) | Project, `instance-<id>`, image alias, profile, NIC address and ACL, limits, `state: stopped` | Create the container from the stock image | Container exists with that image and address | Change count, UUID | Yes. Orbit's primitive copies only from a snapshot; creating from an image is a new `source` kind |
| 3 | `file.ensure` with `at` ×3, `hostname.ensure` | Container, `/etc/hostname`, `/etc/machine-info`, `/etc/hosts` line | Write the presented machine name before the first start | Files hold the name | Change count | Yes |
| 4 | `incus.instance.ensure` `state: running` | Container | Start | `Running` | Change count | Yes |
| 5 | `git.fetch` | Node mirror, branch, https source with read token | Fetch the default branch | Branch resolves | Commit | Yes |
| 6 | `git.bundle.ensure`, `file.ensure` (at), `git.fetch` (at, bundle), `git.checkout` (at, as `agent`) | Mirror, commit, container path `/srv/workspace` | Bundle on the node, push it in, fetch it in the container, check out as `agent` | `HEAD` equals the commit | Commit | Yes |
| 7 | `posix.acl.ensure` (at) **(at is new)** | `/srv/workspace`, group, setgid and default ACLs | Workspace group access | ACLs present | Change count | Yes |
| 8 | `dotenv.ensure` (at) | `/srv/workspace/.env`, rendered keys, owner | Merge the keys | Keys present | Change count | Yes |
| 9…n | `instance.run_step` **(new)** | Container, user `agent`, `HOME`, workdir, command, timeout, `required` | Run one deploy step | Exit 0 when required | Exit code, seconds | The step decides; Orbit's are installs and migrations. Journaled per (Operation, step) so a resent order answers the stored result |
| n+1 | `file.ensure` (at) for each unit and env file; `systemd.manager.ensure` (at) **(at is new)**; `systemd.unit.ensure` (at) per unit | Unit texts, env files (root, 0600), desired states | FrankenPHP and Process units, daemon-reload, enable and start | Each running unit `active`, port 8080 answers (`http.probe` with `at`) | States | Yes |
| opt | `route.caddy_converge` | Every site the node serves, and `keep` | Route family | Caddy applies it through `admin.sock` (`PATCH /id/route-<id>` or `POST /load`) | `applied`, `sites` | Yes |
| last | `systemd.unit.ensure` (at) stop; `file.ensure` (at) seed files and manifest; `incus.snapshot.ensure` `next-<commit>`; `incus.snapshot.rename` **(new)**; `incus.snapshot.ensure` absent for older seeds; `systemd.unit.ensure` (at) start | Container, commit, units | The seed take | `seed-<commit>` exists; units active | Seed name | Yes. Orbit's docs say a rename is the caller's step; here the Gateway sends it only after `next-` exists |

Orders 1–4 and 5 start at once (Orbit's "first orders"). Order 6 waits for 4 and 5. The Route waits for the Processes; the seed
waits for everything.

## What the Gateway records between orders

- After 2: the container's UUID; after 4: its address on the runtime.
- After 5: the commit, which every later order uses.
- After 6 and 8: the checked-out commit and `.env` digest.
- After each step: exit code and seconds.
- After the seed: `seed_commit`, `seed_taken_at`; the Instance becomes `active`.

## On failure (Orbit's rules)

- The first failed order fails the Operation with its step and code. Orbit then stops the container and withdraws the Route.
- The reservation, runtime, container, workspace and databases stay. Default destroy stays unavailable.
- A retry is the same create with a new idempotency key. Every order is repeatable, so it does only what is missing.
- An inactive Project process definition blocks the retry until it is fixed.

## Deviations

- HTTP/MCP caller, no CLI lane: Omega has no CLI.
- No node-access check by WireGuard address: Omega has no WireGuard identity yet.
- Orders over NATS with step rows in the Gateway, instead of one Swamp run.
- Read token in the order, not in a vault: Omega has no vault; the agent keeps it in memory.
- Incus project `omega-instances` and Omega's own pool on Beast (ZFS) and on the nested app-dev (btrfs).
- One order per deploy step: a failure names its step and a retry resumes there.
- Route through `route.caddy_converge`: Omega's Route family renders the whole site set.
- Left out: nested-fleet volume and Club key, development mail. None is in slice 2.
- Phpactor index: slice 4, with the Project import (decided below).

## Review notes on Orbit's chart

1. The chart's failure branch says "stop and Route withdrawal are attempted" but draws neither step. Draw them as failure
   orders, as `create-engine.mmd` draws `stop`.
2. It lists the database create (`opt database`) before the workspace but not what the container needs to reach it: the
   access rule appears only as an admission refusal. Name the container access step (ACL and hosts entry) as part of the
   launch.
3. "Start Processes" waits for every running unit but the seed then stops and starts them again. A unit that fails only on
   the second start is caught by nothing until the next deploy's `check` phase. Add the unit check after the seed's restart,
   as `deploy-default.mmd`'s `check` phase does.
4. The seed take runs `php_index` with a 600 s budget inside the same step, so a slow index looks like a failed seed. Keep
   them as separate steps with their own codes (Orbit already has `instance.php_index_failed`; the chart should show it).

## Open questions

1. **Long orders over request/reply.** Decided: JetStream orders and receipts as in ADR 0271, one per whole action, with
   the agent's results journal and progress acknowledgements (see [README](/design/flows#decided)).
2. **Primitives or phase actions.** Decided: whole actions. The steps in the table run inside one `instance.create`
   action on the agent; they are not separate orders. `AGENTS.md` stays as it is.
3. **Phpactor index.** Decided (Nick, 2026-12-07): port Orbit's Phpactor index for PHP and Laravel Projects. It is built before the seed
   is taken, at low CPU and I/O priority, and a fingerprint skips the build when nothing changed. It lands in slice 4 with
   the Project import, not in slice 2. Existing indexes are reused: Instances on Beast that already have one keep it,
   because existing Instances are adopted, not recreated, when they have the right shape for fast feature-Instance creation.

## Built code compared

`origin/main` (`crates/agent/src/executor/instance/{mod.rs,machine.rs,phases.rs}`, `crates/gateway/src/operations/instances.rs`):

- **Matches:** `instance.create` runs phases in order (`container`, `checkout`, `environment`, `mail`, `steps`, `processes`,
  `start`, and for a default `seed`) and skips already-completed work on resend (existing container, checkout mark at
  `/var/lib/<prefix>/workspace-checkout`, matching step records under `/srv/workspace/.git/orbit-deploy-steps/done/<name>`,
  existing `seed-<commit>` or unfinished `next-<commit>`). The checkout pushes a bundle and runs as `agent`; `mail` wires
  Mailpit before setup steps; `start` installs FrankenPHP and Process units and waits for them and port 8080. The seed
  writes `/etc/<prefix>/seed-manifest.json`, stops active units, takes `next-<commit>`, removes any existing
  `seed-<commit>`, renames `next-<commit>` to `seed-<commit>`, restarts the units and waits until they are active, and
  deletes older `seed-*` snapshots. After `instance.create`, the Gateway installs Project schedules (disabled) and
  publishes the reserved Route via `route.caddy_converge`; on failure, active Routes are withdrawn and the Instance is
  marked `failed`. `instance.create` resumes across Gateway restarts via JetStream orders, receipts, and the agent's
  results journal.
- **Differs:**
  - Runs as one whole `instance.create` action on the agent (followed by schedules and Route orders from the Gateway), not
    one order per primitive or per setup step (as decided).
  - No per-container NIC ACL limiting port 8080 to Caddy (containers use the profile's guard ACL) and no `/etc/hostname`,
    `/etc/machine-info`, or `/etc/hosts` files written before the first start.
  - No automatic database creation inside `instance.create` (databases are created and attached separately) and no GitHub
    App read token passed into `git.fetch` yet.
  - No `php_index` (Phpactor index) phase yet.
  - Failure withdraws active Routes and marks the Instance `failed`, without stopping the container automatically.
