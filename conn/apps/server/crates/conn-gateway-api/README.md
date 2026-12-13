# conn-gateway-api

Typed Orbit Gateway operations for Conn, generated from the Gateway's OpenAPI document. Plan:
nckrtl/conn#227. The generator checks the pinned document. For a Gateway change, also [verify both products at the same revision](../../../../../monorepo/README.md#checks).

| File | What it is |
| --- | --- |
| `openapi.source` | The Gateway document: Orbit's `docs/openapi.json` in this monorepo (path relative to this crate), and its pinned sha256. |
| `operations.txt` | The operations Conn calls, by `operationId`. Only these are generated. `unsupported` lines keep the ones the document no longer serves, with the reason. |
| `CONTRACT.md` | How the 46 operations of release 2214 map onto Orbit's document, and what Conn code really calls. |
| `src/types.rs` | Generated serde types (typify) for every schema those operations use. |
| `src/ops.rs` | Generated: one struct per operation, implementing `GatewayOperation`, and `UNSUPPORTED_OPERATION_IDS`. |
| `src/held_session.rs` | Hand-written: the transport-free held-session read (`conn-environment-session`, then its `conn.session_hold` Operation) that `conn-orbit` and `conn-server` drive. |
| `src/bin/gen.rs` | The generator, behind the `gen` feature. |

No HTTP client. A caller builds an operation value and sends it through its own transport:

```rust
use conn_gateway_api::{GatewayOperation, ops::OperationShow};

let op = OperationShow { id: "9d6b1e5c-4a3f-4a1b-9f0e-6d2c3f5a7b81".to_owned() };
let target = op.path_and_query(); // "/api/v1/operations/9d6b1e5c-4a3f-4a1b-9f0e-6d2c3f5a7b81"
// send OperationShow::METHOD to target with your client, then:
// OperationShow::decode_success(status, &body) or OperationShow::decode_error(status, &body)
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
regenerate, and commit `openapi.source` and `src/`. `--check` fails until then. The generator
also fails when a listed operation is gone from the document (mark it `unsupported` with its
reason) or when an `unsupported` one is served again (list it as generated).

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

Orbit's `docs/openapi.json` declares no `security`; every generated route authenticates the
WireGuard peer. It types every schema the listed operations use except two untyped objects in
the profile settings operations (`TODO(6200)`). `CONTRACT.md` lists what changed against
release 2214 and the routes Conn still calls that the document does not serve.
