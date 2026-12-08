# Converge contract: node state digest, skip rule and Tool hand-off

How node, role and Tool convergence decide what to run. The Gateway records intent and compares; the agent reports state (`observer/`) and carries out whole actions (`executor/`). User-facing behavior is in `docs/api/node/converge.mdx` (one node at `POST /nodes/{node}/converge`, several or all at `POST /nodes/converge`) and `docs/api/tool/converge.mdx`.

## 1. Node state (agent → Gateway)

JetStream KV bucket `<prefix>_node_state` (max age 75 s), key `<node>`, put on `$KV.<prefix>_node_state.<node>`; payload `orbit_proto::state::NodeState` (`crates/proto/src/state.rs`). The Gateway seeds its view from the bucket at start and follows it with a KV watch:

```json
{
  "node": "n1",
  "observed_at": "2026-12-07T12:00:00Z",
  "roles": {
    "websocket": {"planned": "<32 hex>", "applied": "<32 hex>|null", "drift": ["service orbit-websocket.service"]}
  },
  "tools": {
    "apt": {"jq": "1.7.1-3", "...": "..."},
    "release": {"conn-server": "1.2.0"},
    "agent": {"orbit-agent": "2026.12.07-ab12cd3"}
  },
  "settings": "<32 hex>"
}
```

- `roles` lists each role with a mark in `/var/lib/<prefix>/agent/roles/`. A mark holds the SHA-256 of the role's planned steps (`roles::check::plan_digest`, the `Debug` form of `roles::install(role, settings)`) from its last successful apply. The mark is emptied before each apply and written only after success, so a failed or interrupted apply leaves no record.
- `planned` and `applied` are HMAC-SHA256 (first 16 bytes, hex) of those digests under a random key the agent makes at start and never sends. They compare equal only within one agent run, and reveal nothing about what they cover (the plan can include `ORBIT_INSTANCE_PROXY`, which may carry a login). `settings` is the same keyed digest of the agent settings.
- `drift` names each install step whose result is not in place: package missing (from one read of `/var/lib/dpkg/status`), file content or owner or mode differs, folder, link or user missing, service not enabled and active (one `systemctl show` for all units). A secret file is checked for presence, owner and mode only; its content is never read. Scripts and HTTP waits are not read; the plan digest covers them.
- `role_settings` is the SHA-256 of the Gateway role settings the node holds, and `pki` the `NodePki::digest` (SHA-256 over the Fleet Root CA and node intermediate certificates) of the PKI it holds, absent when it holds none. Neither covers a secret: the intermediate's key is in no digest and no `Debug` form (`roles::Secret`).
- `tools.apt` is every installed dpkg package with its version.
- `tools.release` is each release Tool in place: every link in `/opt/<prefix>/tools/bin/` that points into `<package>/<version folder>`, with the version from that folder's `.orbit-version` (`observer::packages::release_versions`). A link Orbit did not make is left out.
- `tools.agent` is `orbit-agent` at the agent folder version the agent runs from (`/opt/<prefix>-agent/<version>`), or empty outside the agent folder.
- **In sync:** `applied == planned` and `drift` is empty (`RoleState::in_sync`).

When it is sent: after every action the executor answers, when dpkg's status or a role mark changes (stat every 5 s), and at least every `STATE_INTERVAL_SECS` (30 s). The observer publishes when the content (all but `observed_at`) changed or was not sent for 30 s. This is the change-or-resync rule of `FactSender` in old `apps/agent/src/facts.rs`.

The Gateway keeps the newest state per known node in memory (`converge::NodeStates`) and trusts one younger than `STATE_FRESH_SECS` (75 s). The subject names the node; a payload naming another node is dropped. After a Gateway restart the states return within 30 s; until then every node gets work.

## 2. Skip rule (Gateway)

`converge::plan(desired, observed, full)`, a pure function:

| Item | Matches when | Item id |
| --- | --- | --- |
| Role | the fresh state lists it and it is in sync, and the state's `role_settings` and, for a node with a serving role (`app-dev`, `app-prod`, `ingress`, `websocket`), its `pki` equal the desired ones | `role:<name>` |
| Tool | `tools[manager][package]` exists, and equals `desired_version` when one is set (`DesiredTool::met_by`) | `tool:<manager>/<package>` |

No fresh state, or `full: true`: nothing matches. A Tool that is `removing`, whose removal failed, or the agent Tool without a release pin is not compared (`converge::desired_tool`). A node with no differing item gets no request. Roles are sent in `orbit_proto::ROLES` order.

## 3. Actions (Gateway → agent)

All target nodes run concurrently (`operations::converge::run`, `join_all`), one request per node per action, each with the role timeout (30 min) as its deadline. One exception: when more than one node's plan changes the agent Tool, one of them runs first; the others with an agent change run only when it succeeded, and otherwise fail with `not converged: the agent change failed on node <name> first`. Nodes without an agent change run in parallel with the rest.

`POST /nodes/{node}/converge` converges one node; `POST /nodes/converge` with `{nodes?, full?}` converges the named nodes or every node. Both start an Operation of kind `node.converge`; the second records node `*`.

| Action | Params | Answer |
| --- | --- | --- |
| `node.converge` | `{"roles": [..], "full": bool, "settings": {..}, "pki"?: {"root", "intermediate", "key"}}` (the PKI only for a node with a serving role; [`crate::pki::for_roles`] issues or reissues the intermediate first) | `{"roles": {role: {"status": "unchanged"\|"converged"\|"failed", "changed": [step..], "steps", "duration_ms", "error"?}}, "state": NodeState}` |
| `tool.converge` | `{"repositories": [{"repository", "packages"}..], "tools": [<tool input>..]}` | the Tool family's answer, stored as `result.nodes.<node>.tools` |

The agent reads the node again and skips a role in sync by now unless `full`, runs the rest in order and stops at the first failure. The Gateway records the returned `state` at once.

## 4. Tools in converge

Tools are wired into converge. The Tool family's records (`db::tools`, `docs/api/tool/`) are the desired state.

1. `converge::desired(node, tools)` builds `Desired::tools` from the node's Tool records: for each Tool `desired_tool` gives the comparison fields (`manager`, `package`, `desired_version`) and the plan carries `{"id", "manager"}`. `node:converge` with `roles` leaves Tools out (`Target::tools`).
2. For the Tools that differ, the job loads the records and calls `operations::tools::converge_tools`, which builds the `tool.converge` params (`converge_params`: each Tool's input, and the repositories they use first, with their login and owned packages), marks each Tool `installing` or `updating`, and records each Tool's result.
3. The observer reports `release` and `agent` next to `apt` (section 1), so `met_by` compares all three managers unchanged.
4. The agent Tool answers a version change with `status: swapping` and an `install_id`. `converge_tools` waits for the presence put that reports that swap (`operations::tools::wait_for_swap`, up to 80 s; see `dev/agent-tool-contract.md`).
5. Agent canary: see section 3. A node's agent change counts when its plan has a Tool with manager `agent`.
6. `tool:converge` (`POST /nodes/{node}/tools/converge`) sends the chosen Tools without comparing; `node:converge` sends only those that differ.

## 5. Drift record (no doctor endpoint)

Orbit Omega has no doctor endpoint. Drift comes from the reports in section 1: the Gateway records the newest report per node on arrival (`NodeStates::record`) and compares it with what the node should have now, item by item, whenever the node is read (`converge::items`, `converge::health`). Comparing at read time means a role added or removed since the report shows at once, without waiting for the next report. The comparison is the same rule the skip uses.

| Field | Values |
| --- | --- |
| `family` | `role`, `tool` |
| `resource` | role name, or `<manager>/<package>` |
| `expected` | role: `in_sync`, or `absent` for a reported role that is not assigned; Tool: desired version or `any` |
| `observed` | role: `in_sync`, `drifted`, `changed` (steps changed since the last apply), `not_applied`, `absent`; Tool: installed version or `absent`; `null` without a fresh report |
| `matches` | `true` when observed equals expected |
| `unverifiable` | no fresh report (75 s), or the report has no entry for the Tool's manager |
| `drift` | the role steps not in place |

Agent liveness is the presence bucket (`online`, `last_seen`) next to it. Reads: `node:show` has `health` and `drift: {reported_at, observed_at, items}`; `node:list` has `health` only: `offline`, `drifted`, `unverified` or `healthy`, in that order of precedence. The record lives in Gateway memory; after a Gateway restart it is seeded from the node state bucket before the Gateway serves requests or resumes Operations. Converge plans from that held state and never waits for a next report: a node with Reverb's listener or an active database server but no state in the bucket gets the listener and every active database server bound again. It moves into SQLite with the laravel-rust data layer if history is needed.

## 6. Locks

`converge::NodeLocks` holds a node for a converge, `node:role:add` and `node:role:remove`; a second one gets `409 node.busy`. A claim over several nodes is all or nothing. Every Tool write (`tool:install`, `tool:update`, `tool:remove`, `tool:converge`, `tool:adopt`, apt repository add and remove) holds its node the same way. Converge admission also refuses a node with a `pending` or `removing` role (a `node.add` or role change in progress). There is no fleet family: an agent rollout is a converge of the agent Tool.

## 7. Measured on Beast (2026-12-07)

Orbit: `operation:list --kind=node.converge` on the running fleet (100 newest). Orbit Omega: throwaway Ubuntu 26.04 Incus containers on Beast (one with the Gateway and NATS; n1 and n3 with `websocket`, n2 with `websocket` and `database`). "Before" is `main` at `b5184c6` (request/reply actions), which has no converge entry point; its converge is `node:role:add` again for each role (roles marked `failed` first), roles one after another per node, nodes in parallel. "After" is this change on `main` with JetStream orders and receipts. Beast had a load average near 20 from other work, so the times are rough.

| Case | Orbit | Omega before | Omega after |
| --- | --- | --- | --- |
| No-op, 1 node | 9 to 19 s | 0.32 s (1 role) | 0.3 ms Operation, no request sent (35 to 38 ms over HTTP with polling) |
| No-op, 3 nodes | 9 nodes one after another: 523 s (nightly run, 02:05 to 02:14) | 0.61 s | 0.3 ms, no request sent |
| One item changed, 1 node | 70 s (only its tools phase ran, Operation 55221) | 0.27 s | 0.39 s; drift shown after 1 to 5 s |
| One item on n1, 3 nodes | | | 0.44 s; n2 and n3 got no request |
| One item on each of 3 nodes | | 0.53 s | 0.52 s; drift shown after 4.6 s |
| New agent changed a role's steps, 3 nodes | | | 2.6 s; only the changed steps ran (runtime build, link, service) |
| `full: true` on installed nodes | median succeeded converge 161 s | (same as no-op) | 0.36 s (1 node), 0.47 s (3 nodes) |
| Full install from fresh, 1 node | role converge 49 to 750 s | 21.3 s | 21.6 s (before the rebase onto JetStream) |
| Full install from fresh, 3 nodes | | 42.6 s | 47.2 s |

A full install is bound by downloads (Caddy, static PHP, Composer, the Reverb release, Docker), so it does not change. A request now costs about 0.1 s more than the old request/reply, from JetStream's stored order and receipt. The gains are the skip (no request for matching nodes and roles), the parallel fan-out, one request per node, and drift seen within about 5 s of an edit.

## 8. Ported from Orbit

| Old path (hardimpactdev/orbit) | New path | What came over |
| --- | --- | --- |
| `docs/reference/node-provisioning.md` "Skip a phase whose input did not change"; `docs/cli/node/converge.mmd` | `agent/src/executor/roles/check.rs` (`plan_digest`), `agent/src/executor/role.rs` (`apply`, marks) | Skip a unit whose input digest equals the digest of its last successful run; a failed run leaves no record; `full` runs everything. |
| `apps/agent/src/facts.rs` (`FactSender`, `digest`) | `agent/src/observer/state.rs` (`Sender`, `content`) | Send on change or after the resync interval; the digest leaves out the observation time. |
| `apps/agent/src/packages.rs` (`apt_packages`), already ported to `agent/src/observer/packages.rs` | `agent/src/observer/packages.rs` (`installed`) | One read of dpkg's status gives every installed or held package with its version, for the runner and the digest. |
| `apps/agent/src/commands/role_prerequisites.rs` (idempotent packages) | `agent/src/executor/roles/runner.rs` (`packages`) | Install only missing packages; now from one dpkg read per run instead of one `dpkg-query` per package. |
| `docs/cli/node/converge.mmd`, `role-converge.mmd`, `docs/cli/tool/converge.mmd` | `docs/flows/node/converge.mmd`, `role-converge.mmd`, `docs/flows/tool/converge.mmd` | Admission rules, scope, busy refusal, role status after success and failure (an active role stays active on failure). |
| `apps/gateway-rust/src/families/node_tool/scope.rs` (`Converge` with captured digests) | `gateway/src/converge.rs` (`plan`) | Compare each item with the record; skip when equal. |

Left out: Orbit's phases that Omega has no counterpart for (agent, software, network, CI seed listener, CLI plan, Swamp run folders); the Gateway-held `converge_digests` column (the agent keeps the record next to what it describes, so a node rebuilt from scratch never inherits a stale record); the end check as a separate phase (the observer runs it continuously); `base` scope (Swamp sets up the base at node add); `agent_footprint.rs` and `recipe*` (agent self-install and the machine recipe: Swamp's job at node add, and s5-3's agent install); old Gateway handlers (receipt plans admitted by PHP, not usable).
