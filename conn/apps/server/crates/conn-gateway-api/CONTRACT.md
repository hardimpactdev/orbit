# Gateway contract: the release 2214 list against Orbit's document

`operations.txt` had 46 operations at release 2214 (pin sha256 `cfb7b3e7…`, fetched from a live
Gateway). The crate now generates from Orbit's `docs/openapi.json` in this monorepo, the document
the Gateway embeds and serves. This file maps each of the 46 ids. `tests/release-2214.txt` keeps
the 46 ids with their release 2214 method and path as a frozen regression fixture, apart from
today's coverage, and `tests/pin.rs` fails when an id leaves without a decision. The Gateway's
current operations, with their callers, are in the
[Gateway inventory](../../../../../contracts/gateway-inventory/README.md).

Summary: 12 generated, 4 Rust contract, 30 unsupported (46). Of the served 16, 14 keep their
release 2214 route and 2 moved. The 4 Rust contract operations, `conn-environment-session`,
`operation-show`, `instance-wake` and `conn-me`, are read with their definitions in
`contracts/gateway-operations`, not generated (`contract` in `operations.txt`). Of the unsupported, 7 are still called by Conn code
(marked GAP); 23 have no caller. No endpoint was added to Orbit's document for Conn, and no
permission changed. Every served route authenticates the WireGuard peer, as before.

| operationId | Release 2214 route | Orbit route | Auth | Decision |
| --- | --- | --- | --- | --- |
| `conn-environment-cleanup` | `POST /api/v1/conn/environments/{environment}/sessions/cleanup` | none | peer | unsupported: no caller; Gateway-side session cleanup |
| `conn-environment-list` | `GET /api/v1/conn/environments` | none | peer | unsupported: no caller; Conn lists environments with node-list and instance-list |
| `conn-environment-register` | `POST /api/v1/conn/environments` | same | peer → peer | generated |
| `conn-environment-renew` | `POST /api/v1/conn/environments/{environment}/renew` | none | peer | unsupported: no caller; Gateway-side session renewal |
| `conn-environment-session` | `GET /api/v1/conn/environments/{environment}/session` | same | peer → peer | Rust contract |
| `conn-environment-unregister` | `DELETE /api/v1/conn/environments/{environment}` | same | peer → peer | generated |
| `conn-instance-create` | `POST /api/v1/conn/projects/{project}/instances` | none | peer | unsupported: no caller; conn-orbit creates clones with core POST /api/v1/instances |
| `conn-instance-destroy` | `POST /api/v1/conn/instances/{instance_id}/destroy` | none | peer | unsupported: no caller |
| `conn-instance-name-check` | `GET /api/v1/conn/projects/{project}/instances/check` | none | peer | unsupported: no caller; conn-orbit only names it in doc comments |
| `conn-instance-work` | `GET /api/v1/conn/instances/{instance_id}/work` | none | peer | unsupported: no caller |
| `conn-managed-ack` | `POST /api/v1/conn/managed/ack` | none | managed bearer | unsupported: GAP: conn-server managed/gateway.rs posts /conn/managed/ack |
| `conn-managed-authority` | `POST /api/v1/conn/managed/authority` | none | managed bearer | unsupported: GAP: conn-server managed/gateway.rs posts /conn/managed/authority |
| `conn-managed-broadcasting-auth` | `POST /api/v1/conn/managed/broadcasting/auth` | none | managed bearer | unsupported: no caller |
| `conn-managed-introspect` | `POST /api/v1/conn/managed/introspect` | none | managed bearer | unsupported: GAP: conn-server managed/gateway.rs posts /conn/managed/introspect |
| `conn-managed-realtime` | `POST /api/v1/conn/managed/realtime` | none | managed bearer | unsupported: GAP: conn-server managed/gateway.rs posts /conn/managed/realtime |
| `conn-managed-token-create` | `POST /api/v1/conn/environments/{environment}/managed-tokens` | none | peer | unsupported: no caller |
| `conn-me` | `GET /api/v1/conn/me` | same | peer → peer | Rust contract |
| `conn-me-profile` | `PUT /api/v1/conn/me/profile` | same | peer → peer | generated |
| `conn-pairing-create` | `POST /api/v1/conn/environments/{environment}/pairings` | none | peer | unsupported: GAP: conn-server orbit_link.rs posts /conn/environments/{id}/pairings |
| `conn-pairing-list` | `GET /api/v1/conn/environments/{environment}/pairings` | none | peer | unsupported: no caller |
| `conn-pairing-revoke` | `POST /api/v1/conn/environments/{environment}/pairings/revoke` | none | peer | unsupported: no caller |
| `conn-pairing-show` | `GET /api/v1/conn/environments/{environment}/pairings/{pairing}` | none | peer | unsupported: GAP: conn-server orbit_link.rs gets /conn/environments/{id}/pairings/{pairing} after a 202 |
| `conn-profile-create` | `POST /api/v1/conn/profiles` | same | peer → peer | generated |
| `conn-profile-list` | `GET /api/v1/conn/profiles` | same | peer → peer | generated |
| `conn-profile-settings-patch` | `PATCH /api/v1/conn/profiles/{profile}/settings` | same | peer → peer | generated |
| `conn-profile-settings-show` | `GET /api/v1/conn/profiles/{profile}/settings` | same | peer → peer | generated |
| `conn-profile-settings-update` | `PUT /api/v1/conn/profiles/{profile}/settings` | none | peer | unsupported: no caller; conn-orbit writes settings with PATCH (conn-profile-settings-patch) |
| `conn-project-branches` | `GET /api/v1/conn/projects/{project}/branches` | none | peer | unsupported: no caller; conn-orbit only names it in doc comments |
| `conn-project-list` | `GET /api/v1/conn/projects` | none | peer | unsupported: no caller; conn-orbit lists projects with core project-list |
| `conn-realtime-show` | `GET /api/v1/conn/realtime` | none | peer | unsupported: no caller; conn-orbit reads core realtime-show |
| `conn-reservation-create` | `POST /api/v1/conn/projects/{project}/reservations` | none | peer | unsupported: no caller |
| `conn-reservation-finalize` | `POST /api/v1/conn/reservations/{reservation}/finalize` | none | peer | unsupported: no caller |
| `conn-reservation-release` | `DELETE /api/v1/conn/reservations/{reservation}` | none | peer | unsupported: no caller |
| `conn-reservation-show` | `GET /api/v1/conn/reservations/{reservation}` | none | peer | unsupported: no caller |
| `conn-task-list` | `GET /api/v1/conn/tasks` | none | peer | unsupported: no caller; conn-orbit lists tasks with core GET /api/v1/tasks |
| `conn-task-show` | `GET /api/v1/conn/tasks/{task}` | none | peer | unsupported: no caller; conn-orbit reads core GET /api/v1/tasks/{task} |
| `conn-thread-list` | `GET /api/v1/conn/threads` | none | peer | unsupported: no caller |
| `conn-thread-record` | `POST /api/v1/conn/environments/{environment}/threads` | none | peer | unsupported: GAP: conn-server thread_push.rs posts /conn/environments/{id}/threads |
| `instance-complete` | `POST /api/v1/instances/{instance}/complete` | none | peer | unsupported: no caller |
| `instance-wake` | `POST /api/v1/instances/{instance}/wake` | same | peer → peer | Rust contract |
| `operation-cancel` | `POST /api/v1/operations/{operation}/cancel` | same | peer → peer | generated |
| `operation-show` | `GET /api/v1/operations/{operation}` | `GET /api/v1/operations/{id}` | peer → peer | Rust contract |
| `project-list` | `GET /api/v1/projects` | same | peer → peer | generated |
| `realtime-auth` | `POST /api/v1/broadcasting/auth` | `POST /api/v1/realtime/auth` | peer → peer | generated |
| `realtime-show` | `GET /api/v1/realtime` | same | peer → peer | generated |
| `task-insights` | `GET /api/v1/task-insights` | same | peer → peer | generated |

## Changes in the generated API

- `operation-show`: path `{operation}` (integer) became `{id}`, an Operation UUID. The
  `after_sequence` query is gone. No generated `OperationShow` is left: the held-session read
  uses the Rust definition `orbit_gateway_operations::operation_show`.
- `operation-cancel`: same path, but `{operation}` is now an Operation UUID (`String`), not an
  integer.
- `realtime-auth`: `POST /api/v1/broadcasting/auth` became `POST /api/v1/realtime/auth`. The
  request takes `profile` and `replay {after}`; the grant may carry `replay {stream, subject,
  inbox_prefix, after}`; errors 409 `realtime.cursor_unavailable` and 503
  `realtime.replay_unavailable` are documented.
- Error bodies decode as `ErrorResponse` (was `Error`). `details` is an object.
- `conn-me`, `conn-me-profile`: `name` and `profile` (nullable) are required, and so are the
  profile's `id`, `name`, `settings_version` and `updated_at`.
- `conn-environment-session`: no generated `ConnEnvironmentSession` is left; the read uses
  `orbit_gateway_operations::conn_environment_session`. 502 `conn.session_failed` is
  documented, and its 409 names `conn.admin_session_expired` too: a host Node's session is
  issued over HTTP during the request.
  `conn-environment-unregister`: 409 `conn.session_pending` and `node.busy`, and 502
  `conn.revoke_failed`, are documented. The Gateway already answered all of these.
- `Operation` has `error_code` (string or null), which every Operation answer already carried.
- `ADDED_FIELDS` is empty: its entries belonged to `conn-environment-list`.

`conn-orbit` and `conn-server` use the library without `gen` for the held-session read
(`conn-environment-session` and `operation-show`, through `src/held_session.rs`, on their Rust
definitions). `conn-orbit` also sends `instance-wake` (`OrbitFleetClient::wake_instance`) and
`conn-me` (`OrbitProfileClient::me`) with their definitions (`src/contract.rs`: method and path)
and reads each answer with the definition first. An answer the definition does not document (an
older Gateway's node without `profile` or with its legacy `id`, `wireguard_ip` and
`profile_channel`, another 2xx, an Operation state such as `waiting` or `interrupted`, an
unlisted code, a body that is not the Gateway's) is read with the earlier hand-written decoder,
with the same result as before; nothing is sent again, and no wake starts on its own. Their
other Gateway calls still use hand-written decoders.

## The Rust contract operations

The definitions are stricter than the generated decoders were in these ways. The Gateway's
answers meet them; `tests/contract.rs` proves the document and the definitions agree otherwise.

- An error answer's code is matched against the codes the definition lists for its status. A
  well-formed code it does not list still ends the read by its status (`Denied`, `NotFound`,
  `Conflict`, `UpstreamFailed`), as before, and is never retried: the session's 403 lists only
  `node_access.required`, but the Gateway's middleware also answers `peer.identity_unknown` and
  `peer.origin_forbidden` there. Only the listed `409 conn.session_pending` is retried.
- `progress` phases must carry `phase`, `state` (a string) and `seconds` (a number or `null`);
  the document requires all three. `operation-show` publishes any state a node reports, and an
  Operation's `input` and `result` as any JSON value (a `node.action` teardown report is an
  array). The held-session read stays closed for `conn.session_hold`: its `input` must be an
  object, its `result` an object or `null`, and each phase state one of `HOLD_PHASE_STATES`, at
  the `202` and at every poll; anything else ends the read as `Malformed::OperationField`.
- `poll_after_seconds` must be a non-negative integer or `null`; the document allows any
  integer.

## Installed Conn Server releases

Both installed releases predate this migration and call the Gateway with their own hand-written
clients, not this crate:

- `conn-server-v0.7.3` (the release Orbit's tool catalog installs) still lists environments with
  `GET /api/v1/conn/environments` (`conn-environment-list`). Orbit no longer serves that route
  for `GET`, so the call answers 405.
- `conn-server-v0.7.5` lists Nodes and Instances (`GET /api/v1/nodes`, `GET /api/v1/instances`),
  which Orbit serves. Its explicit pairing call, `POST /api/v1/conn/environments/{id}/pairings`
  (`conn-pairing-create`, GAP), still answers 404.

No route was added to Orbit's document for either release.

## What real Conn code calls

| Caller | Routes | In Orbit's document |
| --- | --- | --- |
| `crates/conn-orbit` (desktop and iPhone; `gateway.rs` allowlist) | `GET /conn/me`, `PUT /conn/me/profile`, `GET`/`POST /conn/profiles`, `GET`/`PATCH /conn/profiles/{id}/settings`, `GET /conn/environments/{id}/session`; below `/api/v1`: `GET /projects`, `/nodes`, `/instances`, `/tasks`, `/tasks/{id}`, `/task-insights`, `/realtime`, `/operations/{uuid}`; `POST /instances`, `/instances/{id}/wake`, `/realtime/auth` | all served (`node-list`, `instance-list`, `instance-create`, `task-list` and `task-show` are not in `operations.txt`; `conn-orbit` decodes them by hand) |
| `crates/conn-orbit/src/panels.rs` | `GET /conn/panels` | not served; the allowlist refuses the call, and the client treats 404 as no panels |
| `apps/server/crates/conn-server/src/orbit_link.rs` | `GET /api/v1/nodes`, `/api/v1/instances`, `/api/v1/conn/environments/{id}/session`, `/api/v1/operations/{id}`; `POST /api/v1/conn/environments/{id}/pairings`, then, after a `202`, `GET /api/v1/conn/environments/{id}/pairings/{pairing}` | all served except the two pairing routes: **GAP** |
| `apps/server/crates/conn-server/src/thread_push.rs` | `POST /api/v1/conn/environments/{id}/threads` (`conn:thread:record`) | not served: **GAP** |
| `apps/server/crates/conn-server/src/managed/gateway.rs` | `POST /api/v1/conn/managed/{authority,introspect,ack,realtime,attention}` (managed bearer) | none served: **GAP** (`attention` was never in `operations.txt`) |
| `apps/server/orbit/t3-orbit-register` | `POST /api/v1/conn/environments` | served |

Orbit's `GET /conn/me` names the node and its profile only. `conn-orbit` decodes the node `id`,
`wireguard_ip` and `profile_channel` it does not send as `0`, `""` and `None`. Profile events
reach Conn through `realtime-show`'s `subjects.profile` and a `realtime-auth` profile grant.
