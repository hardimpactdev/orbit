# Provenance

`orbit-gateway-operations` is written here. It copies no other crate's code.

- Contract source: `docs/openapi.json` at `e8b28986` (sha256 `5b43ef58…`), which holds the two migrated operations, their answers and the published descriptions. The shared fixture `contracts/conn-session.json` holds the answers.
- Producers checked against this definition, at the same revision:
  - `crates/gateway/src/api/conn.rs`: `session`, `node_session` and `no_store_session_response` produce the 200 with `Cache-Control: no-store`, `expires_at: null`, the 202, the 404 and the 409 and 502 codes.
  - `crates/gateway-core/src/api/operations.rs`: `show`, `find` (404 for a malformed UUID) and `summary`, which sends `progress`.
  - `crates/gateway-core/src/operations/progress.rs` `list`: every phase writes `phase`, `state` and `seconds`, with `null` while it runs. `record` keeps any state of 1 to 96 bytes without control characters, so `state` is a string, not an enum.
  - `crates/gateway-core/src/db.rs`: an Operation's `input` and `result` are stored JSON values. Most kinds store objects; a `node.action` may store any value (`instance.destroy`'s teardown report is an array, an input may be a string). `OperationRecord` carries them as `serde_json::Value`, required, `null` included. `tests/operation-show-node-action.json` holds such answers; `orbit-gateway-core`'s `operation_show_answers_the_shared_node_action_fixtures` answers them byte for byte.
  - `crates/gateway-core/src/api/mod.rs` `ApiError::body`: `details` is left out when there are none, never `null`.
  - `crates/gateway/src/api/mod.rs` `admit_caller`: 403 `peer.identity_unknown` and `peer.origin_forbidden` come before any handler, on every route in the peer group. Both routes are in that group, so both document the shared `Forbidden` answer (`Access::refusals`).
  - `crates/gateway-core/src/access.rs` `scope`: both routes are admitted by node access, so the middleware can answer `node_access.required`.
- Not documented: `500 internal`, which any database failure answers (`impl From<laravel::Error> for ApiError`). The document documents a 500 only where the code is stable.

## Dependencies

- `serde`, `serde_json`: MIT OR Apache-2.0.
- `schemars` `=1.0.4` (MIT, <https://github.com/GREsau/schemars>, crates.io checksum `82d20c44…`). This dependency is optional: only the `schema` feature enables it, and only `orbit-gateway-openapi` turns that feature on. It derives the JSON Schemas of the wire types. The exact pin matters because its output is published byte for byte in `docs/openapi.json`. Upgrade it in one change together with the exporter's output.
