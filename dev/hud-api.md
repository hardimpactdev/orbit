# Orbit live read API

The contract fleet panels such as the Orbit Panel in Conn build on. The Hub identifies callers by their WireGuard peer address and node access grants
(no bearer token). Answers are
`{"data": ...}`; lists add `"meta": {"next_cursor": ...}` (pass it back as `cursor`; `null` on the last page).
Errors are `{"error": {"code", "message", "details?"}}` (`validation.failed` includes per-field `details`). The full schemas are in `docs/openapi.json`.

## Load: list and show

| Call | Filters (query) | Fields a fleet panel uses |
| --- | --- | --- |
| `GET /api/v1/nodes`, `GET /api/v1/nodes/{name}` | `limit`, `cursor` | `name`, `host`, `roles[] {role, status}`, `online`, `health`, `last_seen` (last connection or report this Hub saw, or `null`), `version`, `platform`; show adds `drift` |
| `GET /api/v1/instances`, `GET /api/v1/instances/{id}` | `project`, `node`, `limit`, `cursor` | `id`, `project`, `node`, `name`, `status`, `branch`, `domain`, `url`, `container`, `updated_at` |
| `GET /api/v1/routes`, `GET /api/v1/routes/{id}` | `node`, `instance`, `limit`, `cursor` | `id`, `domain`, `publication`, `node`, `instance_id`, `upstream`, `status`, `targets` |
| `GET /api/v1/processes`, `GET /api/v1/processes/{id}` | none (every Process), `node`, or `target_type` + `target_id` (one owner); `limit`, `cursor` | `id`, `node`, `instance_id`, `name`, `runtime`, `desired_state`, `status`, `runtime_status` (environment values show as `[REDACTED]`) |
| `GET /api/v1/operations`, `GET /api/v1/operations/{uuid}` | `node`, `kind`, `status`, `limit`, `cursor` | `id`, `node`, `kind`, `status`, `error`, `created_at`, `finished_at`, `poll_after_seconds`; show adds `progress[] {phase, state, seconds}` |
| `GET /api/v1/activities`, `GET /api/v1/activities/{id}` | `since`, `target_type` + `target_id`, `caller_node`, `command`, `status`, `request_id`, `include_reads`, `limit` (1–200, default 25), `cursor` | list: `id`, `command`, `status`, `error_code`, `message`, `caller_node`, `target_node`, `target_type`, `target_id`, `operation_id`, `duration_ms`, `created_at`; show adds `request_id`, `caller_ip`, `exit_code`, `properties` |
| `GET /api/v1/hub/status` | | `version`, `bus_connected`, `nodes {total, online}` |

Node status: `online` is true while the node is connected to the message bus, and for 10 s after; `health` adds drift.
MCP (`POST /mcp`) has the tools `activity-list` (the same filters as arguments) and `activity-show` (`{"activity": <id>}`).
Activity lists changes and failures; a successful read appears only with `include_reads=true`.
`target_type=node&target_id=<name>` also matches Activity whose target node is that node.

## Live: subscribe once

`GET /api/v1/realtime` answers where the message bus is and what to subscribe to:

```json
{"data": {"endpoints": ["quic://10.6.0.1:4470"], "root": "-----BEGIN CERTIFICATE-----...", "subject": "conn.events", "auth_endpoint": "/api/v1/realtime/auth", "events": ["node.created", "..."]}}
```

`POST /api/v1/realtime/auth` answers a ticket for 15 minutes: `{"data": {"ticket": "...", "expires_at": <unix seconds>}}`. Connect over QUIC with it (`contracts/bus-client`), subscribe to `subject`, and renew the connection with the next ticket before it ends. The bus speaks QUIC only, so a web page cannot subscribe.

Each message is a notice, `{"type": "process.updated", "id": 42}`, with a `task_id` when the event belongs to a task. It holds no record data: read the record over HTTP. `id` is `null` for an event only one Conn profile may know.

- `node.updated` also fires when a node goes online or offline.
- A role change is `node.updated`; an Operation phase report is `operation.updated`.
- Nothing keeps a notice. Load the lists again after each connect, when notices were missed, and when the Hub comes back.

See [Live events](../docs/concepts/live-events.mdx) for every type.
