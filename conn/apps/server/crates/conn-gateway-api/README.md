# conn-gateway-api

Typed Orbit Gateway operations for Conn, generated from the Gateway's OpenAPI document, or read
with their Rust definitions in `contracts/gateway-operations` (`orbit-gateway-operations`). Plan:
nckrtl/conn#227. The generator checks the pinned document. For a Gateway change, also [verify both products at the same revision](../../../../../monorepo/README.md#checks).

| File | What it is |
| --- | --- |
| `openapi.source` | The Gateway document: Orbit's `docs/openapi.json` in this monorepo (path relative to this crate), and its pinned sha256. |
| `operations.txt` | The operations Conn calls, by `operationId`. Plain ids are generated. `contract` lines name the ones Conn reads with their Rust definitions; nothing is generated for them. `unsupported` lines keep the ones the document no longer serves, with the reason. |
| `CONTRACT.md` | How the 46 operations of release 2214 map onto Orbit's document (12 generated, 4 Rust contract, 30 unsupported), and what Conn code really calls. |
| `tests/release-2214.txt` | The 46 ids of release 2214 with the method and path each had then: a frozen regression fixture, never counted as coverage. `tests/pin.rs` checks that `operations.txt` decides each one, and `contracts/gateway_inventory.py` joins it as history. |
| `src/types.rs` | Generated serde types (typify) for every schema those operations use. |
| `src/ops.rs` | Generated: one struct per operation, implementing `GatewayOperation`, and `UNSUPPORTED_OPERATION_IDS`. |
| `src/contract.rs` | Hand-written: the Rust-defined operations re-exported from `orbit-gateway-operations`, with their method, auth and filled-in path, for a client's own transport. `conn-orbit` sends `instance-wake` and `conn-me` with it. |
| `src/held_session.rs` | Hand-written: the transport-free held-session read (`conn-environment-session`, then its `conn.session_hold` Operation through `operation-show`) that `conn-orbit` and `conn-server` drive. It uses the two operations' Rust definitions, not generated code. |
| `tests/contract.rs` | The document against those Rust definitions: path, method, parameters, statuses, codes, bodies, examples, and the schemas' fields, required and nullable fields, types and enums. |
| `src/bin/gen.rs` | The generator, behind the `gen` feature. |

No HTTP client. A caller builds an operation value and sends it through its own transport:

```rust
use conn_gateway_api::{GatewayOperation, ops::OperationCancel};

let op = OperationCancel { operation: "9d6b1e5c-4a3f-4a1b-9f0e-6d2c3f5a7b81".to_owned() };
let target = op.path_and_query(); // "/api/v1/operations/9d6b1e5c-4a3f-4a1b-9f0e-6d2c3f5a7b81/cancel"
// send OperationCancel::METHOD to target with your client, then:
// OperationCancel::decode_success(status, &body) or OperationCancel::decode_error(status, &body)
```

## Generate

Run these commands in `conn/apps/server/`.

```sh
cargo run --locked --manifest-path crates/conn-gateway-api/Cargo.toml --features gen              # regenerate from the pin
cargo run --locked --manifest-path crates/conn-gateway-api/Cargo.toml --features gen -- --check   # CI: fail when src/ or the digest is stale
cargo run --locked --manifest-path crates/conn-gateway-api/Cargo.toml --features gen -- --check --document <file>   # check another copy
```

The generator reads `docs/openapi.json` from this monorepo and never fetches. Orbit's Gateway
embeds the same file and serves it at `GET /api/v1/openapi.json` with `X-Orbit-OpenAPI-SHA256`.
`contracts/check-gateway-api.sh` at the monorepo root exports that served body from the
candidate Gateway, checks it equals the file and the pin, checks the generation from it, and
proves an incompatible schema edit fails.

To take a Gateway change: review the `docs/openapi.json` diff, set its sha256 in `openapi.source`,
regenerate, and commit `openapi.source` and `src/`. `dev/regenerate-gateway-api-pins.sh` does
this and repins the TypeScript export too ([Gateway API pins](../../../../../AGENTS.orbit.md#gateway-api-pins)). `--check` fails until then. The generator
also fails when a listed operation is gone from the document (mark it `unsupported` with its
reason), when an `unsupported` one is served again (list it as generated), and when a `contract`
one is not served at the method and path of its Rust definition.

## Operations defined in Rust

`contract conn-environment-session` and `contract operation-show` in `operations.txt` name the
operations the held-session read uses; `contract instance-wake` and `contract conn-me` name the
wake and node read `conn-orbit` sends. Their definitions in `contracts/gateway-operations` give
the method, path, parameters, answers by status, error codes and wire types; the Gateway answers
from the same values and the exporter writes them into `docs/openapi.json`. The generator writes
nothing for them and lists them in `ops::CONTRACT_OPERATION_IDS`. `Operation`,
`OperationEnvelope` and `ErrorResponse` are still generated for the other operations.

The generator cannot see a document that drifts from those definitions, so `tests/contract.rs`
does: `published_conn_environment_session_matches_its_rust_definition`,
`published_operation_show_matches_its_rust_definition`,
`published_instance_wake_matches_its_rust_definition` and
`published_conn_me_matches_its_rust_definition` compare each operation
(`every_contract_operation_is_checked_against_the_document` keeps that list complete), and
`published_session_schemas_match_the_rust_wire_types` and
`published_conn_me_schema_matches_the_rust_wire_type` compare the schemas with the wire types by
decoding samples. A field must be required, nullable and typed alike in both, and every compared
property must publish a `type`; a `oneOf` or an untyped property that constrains anything fails the
test. A property that publishes only a `description` (`Operation.input`, `Operation.result`) is
any JSON value, and Rust must read every JSON type there.

The read decodes each answer with the definition. A documented status with a code the definition
does not list ends the read by its status with the checked code, like a listed one, and is never
retried: the Gateway's middleware answers `403 peer.identity_unknown` on every route. Only the
definition's `409 conn.session_pending` is read again.

## What the generator changes in its copy

- `$ref`s point at `#/definitions/` for typify.
- Value checks (`pattern`, lengths, bounds, `format`) and `x-*` keys are dropped. The Gateway
  validates them; strings stay `String` and numbers `i64`.
- An untyped `{"type": "object"}` becomes `serde_json::Value`, marked `TODO(6200)` in the docs
  of the type and the operation.
- Auth comes from each route's `security`, else the document's: `managedTargetBearer` gives
  `AuthKind::ManagedBearer`, the document's default `wireguardPeer` gives `WireGuardPeer`. Any
  other scheme fails the generator, and so does a `/api/v1/conn/managed/` route without the
  managed bearer.
- Parameter, response and request body `$ref`s (`#/components/parameters/...`,
  `#/components/responses/...`) resolve to their components.
- A parameter typed `["integer", "string"]` (a profile id or name) is text.
- `ADDED_FIELDS` in the generator makes fields a newer Gateway added optional, with a default,
  so answers from older live Gateways still decode. It is empty now. Drop an entry once every
  Gateway serves the field.

## The current document

Orbit's `docs/openapi.json` declares no `security`; every generated route, and both Rust contract
routes, authenticate the WireGuard peer. It types every schema the listed operations use except two untyped objects in
the profile settings operations (`TODO(6200)`). `CONTRACT.md` lists what changed against
release 2214 and the routes Conn still calls that the document does not serve.
