# Converge contract: node state digest, skip rule and Tool hand-off

How node, role and Tool convergence decide what to run. The Gateway records intent and compares; the agent reports state (`observer/`) and carries out whole actions (`executor/`). User-facing behavior is in `docs/api/node/converge.mdx` and `docs/api/fleet/converge.mdx`.

## 1. Node state (agent → Gateway)

Subject `<prefix>.agent.<node>.state`, payload `orbit_proto::state::NodeState` (`crates/proto/src/state.rs`):

```json
{
  "node": "n1",
  "observed_at": "2026-12-07T12:00:00Z",
  "roles": {
    "websocket": {"planned": "<32 hex>", "applied": "<32 hex>|null", "drift": ["service orbit-websocket.service"]}
  },
  "tools": {"apt": {"jq": "1.7.1-3", "...": "..."}},
  "settings": "<32 hex>"
}
```

- `roles` lists each role with a mark in `/var/lib/<prefix>/agent/roles/`. A mark holds the SHA-256 of the role's planned steps (`roles::check::plan_digest`, the `Debug` form of `roles::install(role, settings)`) from its last successful apply. The mark is emptied before each apply and written only after success, so a failed or interrupted apply leaves no record.
- `planned` and `applied` are HMAC-SHA256 (first 16 bytes, hex) of those digests under a random key the agent makes at start and never sends. They compare equal only within one agent run, and reveal nothing about what they cover (the plan can include `ORBIT_INSTANCE_PROXY`, which may carry a login). `settings` is the same keyed digest of the agent settings.
- `drift` names each install step whose result is not in place: package missing (from one read of `/var/lib/dpkg/status`), file content or owner or mode differs, folder, link or user missing, service not enabled and active (one `systemctl show` for all units). A secret file is checked for presence, owner and mode only; its content is never read. Scripts and HTTP waits are not read; the plan digest covers them.
- `tools.apt` is every installed dpkg package with its version. Other Tool Managers add their own key (`composer`, `vp`, `brew`) when the agent can write them.
- **In sync:** `applied == planned` and `drift` is empty (`RoleState::in_sync`).

When it is sent: after every action the executor answers, when dpkg's status or a role mark changes (stat every 5 s), and at least every `STATE_INTERVAL_SECS` (30 s). The observer publishes when the content (all but `observed_at`) changed or was not sent for 30 s. This is the change-or-resync rule of `FactSender` in old `apps/agent/src/facts.rs`.

The Gateway keeps the newest state per known node in memory (`converge::NodeStates`) and trusts one younger than `STATE_FRESH_SECS` (75 s). The subject names the node; a payload naming another node is dropped. After a Gateway restart the states return within 30 s; until then every node gets work.

## 2. Skip rule (Gateway)

`converge::plan(desired, observed, full)`, a pure function:

| Item | Matches when | Item id |
| --- | --- | --- |
| Role | the fresh state lists it and it is in sync | `role:<name>` |
| Tool | `tools[manager][package]` exists, and equals `desired_version` when one is set (`DesiredTool::met_by`) | `tool:<manager>/<package>` |

No fresh state, or `full: true`: nothing matches. A node with no differing item gets no request. Roles are sent in `orbit_proto::ROLES` order.

## 3. Actions (Gateway → agent)

All target nodes run concurrently (`operations::converge::run`, `join_all`), one request per node per action, each with the role timeout (30 min) as its deadline.

| Action | Params | Answer |
| --- | --- | --- |
| `node.converge` | `{"roles": [..], "full": bool}` | `{"roles": {role: {"status": "unchanged"\|"converged"\|"failed", "changed": [step..], "steps", "duration_ms", "error"?}}, "state": NodeState}` |
| `tool.converge` | `{"tools": [<tool input>..]}` | the Tool family's answer, stored as `result.nodes.<node>.tools` |

The agent reads the node again and skips a role in sync by now unless `full`, runs the rest in order and stops at the first failure. The Gateway records the returned `state` at once.

## 4. Hand-off to the Tool family (s5-2)

The Tool family owns Tool records, `tool.converge` on the agent and its params. To plug in:

1. Fill `Desired::tools` in `operations::converge::converge_node`. It is `Vec<(DesiredTool, Value)>`: the comparison fields (`manager`, `package`, `desired_version`) and the exact object `tool.converge` takes for that Tool (s5-2's `ToolInput`: `id`, `manager`, `package`, `desired_version`, `package_owned`, `repository`, `repository_packages`). Today it is empty, so no Tool work is sent.
2. If `tool.converge` also needs repositories, extend the params built in `converge_node`; the Gateway sends whatever Tool inputs differ.
3. `action::TOOL_CONVERGE` and the agent's `tool.converge` (`ConvergeInput`: `repositories`, `tools`, `removed_repositories`) are on main; the Gateway sends `{"tools": [...]}` and leaves the rest at its defaults.
4. One dpkg reader: `observer/packages.rs` (`apt_packages`, and `installed` on top of it) serves `tool.scan`, the role runner and the state digest.
5. A non-apt manager adds its packages under its own key in `NodeState.tools` (from s5-2's manager readers), so `met_by` works unchanged.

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

Agent liveness is the heartbeat (`online`, `last_seen`) next to it. Reads: `node:show` has `health` and `drift: {reported_at, observed_at, items}`; `node:list` has `health` only: `offline`, `drifted`, `unverified` or `healthy`, in that order of precedence. The record lives in Gateway memory; after a Gateway restart it fills again within one report interval (30 s), and nodes read `unverified` until then. It moves into SQLite with the laravel-rust data layer if history is needed.

## 6. Locks

`converge::NodeLocks` holds a node for a converge, `node:role:add` and `node:role:remove`; a second one gets `409 node.busy`. A fleet claim is all or nothing. Converge admission also refuses a node with a `pending` or `removing` role (a `node.add` or role change in progress). Fleet rollout and reboot (s5-3) should hold nodes through the same `NodeLocks::claim`.

## 7. Measured on Beast (2026-12-07)

Orbit: `operation:list --kind=node.converge` on the running fleet (100 newest). Orbit Omega: throwaway Ubuntu 26.04 Incus containers on Beast (one with the Gateway and NATS; n1 and n3 with `websocket`, n2 with `websocket` and `database`). "Before" is `main` at `b5184c6` (request/reply actions), which has no converge entry point; its converge is `node:role:add` again for each role (roles marked `failed` first), roles one after another per node, nodes in parallel. "After" is this change on `main` with JetStream orders and receipts. Beast had a load average near 20 from other work, so the times are rough.

| Case | Orbit | Omega before | Omega after |
| --- | --- | --- | --- |
| No-op, 1 node | 9 to 19 s | 0.32 s (1 role) | 0.3 ms Operation, no request sent (35 to 38 ms over HTTP with polling) |
| No-op, 3 nodes | 9 nodes one after another: 523 s (nightly run, 02:05 to 02:14) | 0.61 s | 0.3 ms, no request sent |
| One item changed, 1 node | 70 s (only its tools phase ran, Operation 55221) | 0.27 s | 0.39 s; drift shown after 1 to 5 s |
| One item on n1, fleet of 3 | | | 0.44 s; n2 and n3 got no request |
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
| `docs/cli/node/converge.mmd`, `role-converge.mmd`, `docs/cli/tool/converge.mmd` | `docs/flows/node/converge.mmd`, `role-converge.mmd`, `docs/flows/fleet/converge.mmd` | Admission rules, scope, busy refusal, role status after success and failure (an active role stays active on failure). |
| `apps/gateway-rust/src/families/node_tool/scope.rs` (`Converge` with captured digests) | `gateway/src/converge.rs` (`plan`) | Compare each item with the record; skip when equal. |

Left out: Orbit's phases that Omega has no counterpart for (agent, software, network, CI seed listener, CLI plan, Swamp run folders); the Gateway-held `converge_digests` column (the agent keeps the record next to what it describes, so a node rebuilt from scratch never inherits a stale record); the end check as a separate phase (the observer runs it continuously); `base` scope (Swamp sets up the base at node add); `agent_footprint.rs` and `recipe*` (agent self-install and the machine recipe: Swamp's job at node add, and s5-3's agent install); old Gateway handlers (receipt plans admitted by PHP, not usable).
