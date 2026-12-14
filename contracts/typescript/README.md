# Gateway bridge contract (TypeScript)

Typed calls from a Conn web panel to the Orbit Gateway through Conn's scoped Desktop bridge, for
Mission Control and external consumers. The types come from the published `docs/openapi.json`;
no wire shape is written by hand.

## Scope

A panel with the `orbit.gateway` capability posts `POST <bridge>/api/send` with its bearer. The
desktop forwards only `https://gateway.orbit/api/v1/*`, without redirects, and drops routing
headers (`conn/apps/gpui/crates/conn-panel-browser/src/web_bridge.rs`). This package adds no
permission, route or transport. It narrows what a caller may name:

| Operation | Here | Why |
| --- | --- | --- |
| `operation-show` `GET /api/v1/operations/{id}` | eligible | Read-only, redacted compact `input`, no secret-shaped field, published `"x-orbit-http-only": false`. |
| `conn-environment-session` `GET /api/v1/conn/environments/{environment}/session` | denied | Published `"x-orbit-http-only": true`. Its `200` carries `access_token` (`Cache-Control: no-store`). Only its method and path are exported. A call is refused before any request. |
| anything else | not callable | Not in the export. |

The desktop bridge still forwards the session route to any `orbit.gateway` panel. This package
does not close that path: only the desktop can (see the hand-back).

## Files

- `export.mjs` slices the eligible operations' path items and the components they reference out
  of `docs/openapi.json` as JSON values. It writes `gateway-bridge.export.ts` with the document's
  sha256. It refuses an eligible operation that does not publish `"x-orbit-http-only": false`
  (absent, `true` or not a boolean), or whose answers carry a secret-shaped field or set
  `Cache-Control`. A denied operation must fail the same guard.
- `src/schema.ts` derives TypeScript types (`Answer`, `AnswerWith`, `PathParams`) and a runtime
  check from that export. A JSON Schema keyword it does not handle becomes a type no value
  satisfies, so a type can never quietly widen to `unknown`. A schema of annotations alone
  (`Operation.input` and `Operation.result`, which a `node.action` may answer as any JSON value)
  is `Json`, any JSON value.
- `src/bridge.ts` holds `call(bridge, id, params)`. It returns a documented answer checked against
  the schema and throws a `BridgeError` on anything else. Error messages never contain the answer.
- `tests/types.ts` is the type check: the document's examples satisfy the derived types, and
  denied and incompatible shapes fail. `tests/bridge.test.mjs` exercises `call` against a fake
  bridge with `contracts/conn-session.json`.

Plain TypeScript, with no native or Conn runtime. The only dependency is `typescript` 5.9.3, the
version the bundled panels lock, used as a dev dependency.

## Check

```sh
cd contracts/typescript
bun install --frozen-lockfile   # once
./check.sh                      # offline
node export.mjs                 # after docs/openapi.json changes
```

`check.sh` runs these steps:

1. Checks the export is current (digest and bytes).
2. Runs `tsc`.
3. Runs the runtime tests.
4. Runs six negative checks on temp copies:
   - A changed document fails the digest.
   - Retyping `Operation.created_at` fails `tsc` exactly on the two document examples.
   - Adding an `access_token` makes `operation-show` ineligible.
   - Dropping `operation-show` fails the export.
   - `operation-show` without `"x-orbit-http-only": false` (absent, `true`, a string) fails the export.
   - Listing `conn-environment-session` as eligible fails the export.
