# Provenance

`orbit-gateway-operations` is written here. It copies no other crate's code.

- Contract source: `docs/openapi.json` at `e8b28986` (sha256 `5b43ef58…`), which holds the migrated operations, their answers and the published descriptions. The shared fixture `contracts/conn-session.json` holds the answers.
- Producers checked against this definition, at the same revision:
  - `crates/gateway/src/api/conn.rs`: `session`, `node_session` and `no_store_session_response` produce the 200 with `Cache-Control: no-store`, `expires_at: null`, the 202, the 404 and the 409 and 502 codes.
  - `crates/gateway-core/src/api/operations.rs`: `show`, `find` (404 for a malformed UUID) and `summary`, which sends `progress`.
  - `crates/gateway-core/src/operations/progress.rs` `list`: every phase writes `phase`, `state` and `seconds`, with `null` while it runs. `record` keeps any state of 1 to 96 bytes without control characters, so `state` is a string, not an enum.
  - `crates/gateway-core/src/db.rs`: an Operation's `input` and `result` are stored JSON values. Most kinds store objects; a `node.action` may store any value (`instance.destroy`'s teardown report is an array, an input may be a string). `OperationRecord` carries them as `serde_json::Value`, required, `null` included. `tests/operation-show-node-action.json` holds such answers; `orbit-gateway-core`'s `operation_show_answers_the_shared_node_action_fixtures` answers them byte for byte.
  - `crates/gateway-core/src/api/mod.rs` `ApiError::body`: `details` is left out when there are none, never `null`.
  - `crates/gateway/src/api/mod.rs` `admit_caller`: 403 `peer.identity_unknown` and `peer.origin_forbidden` come before any handler, on every route in the peer group. Both routes are in that group, so both document the shared `Forbidden` answer (`Access::refusals`).
  - `crates/gateway-core/src/access.rs` `scope`: both routes are admitted by node access, so the middleware can answer `node_access.required`.
- `instance:wake` and `conn:me` (added from `docs/openapi.json` at `662a67c4`, whose hand-written slots they replace with the same operationId, summary, description, parameters, statuses and codes):
  - `crates/gateway-instances/src/api/instances/power.rs` `start`: an explicit wake records `instance.wake` and answers `202` with the Operation (`accepted`, the shared `OperationRecord` without `progress`); `409 instance.lifecycle_conflict`, `instance.lifecycle_busy` and, for a production Instance without a live release, `instance.release_unavailable`. It takes no body. A visit never calls it, and no other route wakes on its own (`wake_held` serves `instance:rename` only).
  - `crates/gateway/src/api/idempotency.rs`: the optional `Idempotency-Key` header (`422 validation.failed` when malformed, `409 operation.idempotency_conflict` on reuse), the shared `IdempotencyKey` parameter.
  - `crates/gateway-core/src/access.rs` `scope`: `instances/{instance}/...` is admitted by a grant to the Instance's node (`Access::ServingNodeGrant`); `conn/me` is `Scope::Collection`, Gateway authority or a grant to any node (`Access::AnyNodeGrant`).
  - `crates/ext-conn/src/profiles.rs` `caller_view` and `summary`: `{"data": {"name", "profile"}}`, `profile` an object with `id`, `name`, `settings_version` and `updated_at`, or `null` before the node binds. The shared fixture `contracts/conn-me.json` holds both answers. `PUT /conn/me/profile` answers the same body; its document slot stays hand-written.
  - `crates/gateway/src/api/extensions.rs` `RequireEnabledExtension`: `409 extension.disabled` while the `conn` extension is off.
- `KernelObservation` is the Linux kernel observation in `orbit_proto::state::NodeState`. The Gateway uses it in `Node`, `node.updated` and `NodeMaintenanceReceipt`. The exporter derives only this shared component for those records.
- `TimeObservation` and `DnsObservation` are the read-only Linux time synchronization and public DNS upstream observations in `orbit_proto::state::NodeState`. The Gateway uses them in `Node` (including `doctor`) and `node.updated`, and `ext-upcloud` reads them to validate explicit `udp_returns` coverage.
- `WireGuardHealth` and `BrokerHealth` (with `WireGuardPeerHealth`, `HealthStatus`, `HealthReason`, `WireGuardInterfaceState` and `BrokerConnectionState`) are the Hub's reading of the agent's `wireguard` and `broker` observations in `orbit_proto::state::NodeState`. The Gateway writes them in `Node` (including `doctor`) and `node.updated`. `HealthStatus` and `HealthReason` are the shared freshness and `unknown` vocabulary for every observed Node health signal.
- `DnsResolutionHealth` (with `DnsProbeHealth`, `DnsResolverSource` and `DnsProbeOutcome`) and `PrivateRouteHealth` are the Hub's reading of the agent's `dns_resolution` probes in `orbit_proto::state::NodeState`, and of the private probe's `gateway.orbit` answer against the private zone's answer (`crates/gateway-core/src/vpn_zone.rs` `gateway_answer`). The Gateway writes them in `Node` (including `doctor`) and `node.updated`, with the same `HealthStatus` and `HealthReason` vocabulary.
- Not documented: `500 internal`, which any database failure answers (`impl From<laravel::Error> for ApiError`). The document documents a 500 only where the code is stable.

## Dependencies

- `serde`, `serde_json`: MIT OR Apache-2.0.
- `schemars` `=1.0.4` (MIT, <https://github.com/GREsau/schemars>, crates.io checksum `82d20c44…`). This dependency is optional: only the `schema` feature enables it, and only `orbit-gateway-openapi` turns that feature on. It derives the JSON Schemas of the wire types. The exact pin matters because its output is published byte for byte in `docs/openapi.json`. Upgrade it in one change together with the exporter's output.
