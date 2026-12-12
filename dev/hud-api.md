# Orbit live read API

The contract fleet panels such as the Orbit Panel in Conn build on. The Gateway identifies callers by their WireGuard peer address and node access grants
(no bearer token). Answers are
`{"data": ...}`; lists add `"meta": {"next_cursor": ...}` (pass it back as `cursor`; `null` on the last page).
Errors are `{"error": {"code", "message", "details?"}}` (`validation.failed` includes per-field `details`). The full schemas are in `docs/openapi.json`.

## Load: list and show

| Call | Filters (query) | Fields a fleet panel uses |
| --- | --- | --- |
| `GET /api/v1/nodes`, `GET /api/v1/nodes/{name}` | `limit`, `cursor` | `name`, `host`, `roles[] {role, status}`, `online`, `health`, `last_seen` (last presence put this Gateway saw, or `null`), `version`, `platform`; show adds `drift` |
| `GET /api/v1/instances`, `GET /api/v1/instances/{id}` | `project`, `node`, `limit`, `cursor` | `id`, `project`, `node`, `name`, `status`, `branch`, `domain`, `url`, `container`, `updated_at` |
| `GET /api/v1/routes`, `GET /api/v1/routes/{id}` | `node`, `instance`, `limit`, `cursor` | `id`, `domain`, `publication`, `node`, `instance_id`, `upstream`, `status`, `targets` |
| `GET /api/v1/processes`, `GET /api/v1/processes/{id}` | none (every Process), `node`, or `target_type` + `target_id` (one owner); `limit`, `cursor` | `id`, `node`, `instance_id`, `name`, `runtime`, `desired_state`, `status`, `runtime_status` (environment values show as `[REDACTED]`) |
| `GET /api/v1/operations`, `GET /api/v1/operations/{uuid}` | `node`, `kind`, `status`, `limit`, `cursor` | `id`, `node`, `kind`, `status`, `error`, `created_at`, `finished_at`, `poll_after_seconds`; show adds `progress[] {phase, state, seconds}` |
| `GET /api/v1/activities`, `GET /api/v1/activities/{id}` | `since`, `target_type` + `target_id`, `caller_node`, `command`, `status`, `request_id`, `include_reads`, `limit` (1–200, default 25), `cursor` | list: `id`, `command`, `status`, `error_code`, `message`, `caller_node`, `target_node`, `target_type`, `target_id`, `operation_id`, `duration_ms`, `created_at`; show adds `request_id`, `caller_ip`, `exit_code`, `properties` |
| `GET /api/v1/gateway/status` | | `version`, `nats_connected`, `nodes {total, online}` |

Node status: `online` is true from a presence put until 15 s after it; `health` adds drift.
MCP (`POST /mcp`) has the tools `activity-list` (the same filters as arguments) and `activity-show` (`{"activity": <id>}`).
Activity lists changes and failures; a successful read appears only with `include_reads=true`.
`target_type=node&target_id=<name>` also matches Activity whose target node is that node.

## Live: subscribe once

`GET /api/v1/realtime` answers:

```json
{"data": {"url": "wss://gateway.orbit:4223", "subject": "orbit.events.>", "events": ["node.created", "..."]}}
```

Mint a 15-minute peer-bound NATS WebSocket grant with `POST /api/v1/realtime/auth` (returns
`{"data": {"token": "...", "expires_at": <unix seconds>}}` with `Cache-Control: no-store`), then connect to `url` with
NATS (`nats.ws` in a browser), pass that grant as `token`, and subscribe to `subject`. The connection may subscribe
only to that subject and publish nothing; an invalid, expired, or wrong-peer grant is refused. When the grant expires
after 15 minutes, mint a fresh grant through `POST /api/v1/realtime/auth` and reconnect. `url` is `null` until the
Gateway has `ORBIT_REALTIME_URL`.

```js
import { connect } from "nats.ws";
const { data: { token } } = await fetch("/api/v1/realtime/auth", { method: "POST" }).then((r) => r.json());
const nc = await connect({ servers: url, token });
for await (const m of nc.subscribe(subject)) apply(JSON.parse(new TextDecoder().decode(m.data)));
```

Each message is on `<prefix>.events.<type>`:

```json
{"type": "process.updated", "id": 42, "at": "2026-12-07T15:00:00.123Z", "data": {"id": 42, "status": "failed", "...": "..."}}
```

| Type | `id` | `data` |
| --- | --- | --- |
| `node.created`, `node.updated` | node name | fixed snapshot: `{name, host, roles[] {role, status, created_at}, online, health, agent, last_seen, version, created_at, platform}` |
| `node.deleted` | node name | `{name}` |
| `instance.created`, `instance.updated` | Instance id | fixed snapshot: `{id, project, project_id, node, name, status, branch, domain, url, container, kind, power, starting_commit, created_at, updated_at}` |
| `instance.deleted` | Instance id | `{id, name, project_id, node}` |
| `route.created`, `route.updated` | Route id | fixed snapshot: `{id, domain, publication, node, instance_id, upstream, web_root, status, targets, updated_at}` |
| `route.deleted` | Route id | `{id, domain, node}` |
| `process.created`, `process.updated` | Process id | fixed snapshot: `{id, node, instance_id, name, runtime, desired_state, status, runtime_status, updated_at}` (no `runtime_config` or secrets) |
| `process.deleted` | Process id | `{id, name, node, instance_id}` |
| `operation.created`, `operation.updated` | Operation UUID | fixed snapshot: `{id, node, kind, status, error, created_at, finished_at, progress[] {phase, state, seconds}}` (no `input` or `result`) |
| `activity.created` | Activity id | fixed snapshot: `{id, request_id, command, status, error_code, message, caller_node, target_node, target_type, target_id, operation_id, duration_ms, created_at}` (changes and failures only, no `properties`) |

- `data` is the fixed snapshot captured in the same transaction as the write, delivered in commit order, so apply it by
  replacing the record with that id. Rolled-back writes emit nothing.
- `node.updated` also fires when a node goes online or offline; a heartbeat alone sends nothing, so `last_seen` in a
  snapshot is not refreshed while the node stays online.
- A role change is `node.updated`; an Operation phase report is `operation.updated`.
- Events are live notices with no replay. After a reconnect, load the lists again, then apply events.
- No payload holds a secret: snapshots never include Process specs, Instance `.env` values, Operation inputs/results, or
  Activity properties, and every string is run through the secret redaction.

## Gateway setup for the subscription

The NATS server needs a WebSocket listener for a browser (add to `nats.conf`, next to `orbit-gateway nats-config`):

```
websocket { listen: "0.0.0.0:4223", tls { cert_file: "...", key_file: "..." } }
```

Use `no_tls: true` instead of `tls` only on a LAN test setup. Then set `ORBIT_REALTIME_URL=wss://<host>:4223` on the
Gateway. Realtime grants are admitted only on the NATS WebSocket listener, not on the plain NATS port.
