# Gateway bridge contract (TypeScript)

Typed calls from a Conn web panel to the Orbit Gateway through Conn's Desktop panel bridge, for
Mission Control and external consumers. The types come from the published `docs/openapi.json`;
no wire shape is written by hand.

## Scope

A panel with the `api.send` capability posts `POST <bridge>/api/send` with its bearer. The
desktop relays the request (`conn/apps/gpui/crates/conn-panel-browser/src/web_bridge.rs`) and
drops routing headers when targeting `gateway.orbit`. This package adds no permission, route or
transport. It narrows what a caller may name:

| Operation | Here | Why |
| --- | --- | --- |
| `operation-show` `GET /api/v1/operations/{id}` | eligible | Read-only, redacted compact `input`, no secret-shaped field, published `"x-orbit-http-only": false`. |
| `conn-environment-session` `GET /api/v1/conn/environments/{environment}/session` | denied | Published `"x-orbit-http-only": true`. Its `200` carries `access_token` (`Cache-Control: no-store`). Only its method and path are exported. A call is refused before any request. |
| `instance-wake` `POST /api/v1/instances/{instance}/wake` | not callable | A write. It publishes `"x-orbit-http-only": false`, but the exporter takes reads only and refuses it if listed. |
| `conn-me` `GET /api/v1/conn/me` | not callable | Publishes `"x-orbit-http-only": false`, but it is not on the allowlist. |
| anything else | not callable | Not in the export. |

`"x-orbit-http-only": false` makes an operation eligible to be listed, never exposed: only
`ELIGIBLE` in `export.mjs` exposes one, and only a `GET`.

The desktop bridge relays requests for any `api.send` panel, including the session route. This
package does not close that path: only the desktop can (see the hand-back).

## Files

- `export.mjs` slices the eligible operations' path items and the components they reference out
  of `docs/openapi.json` as JSON values. It writes `gateway-bridge.export.ts`, with no whole-document
  sha256: an edit to an operation the export does not hold leaves it as it was. It refuses an eligible operation that does not publish `"x-orbit-http-only": false`
  (absent, `true` or not a boolean), or whose answers carry a secret-shaped field or set
  `Cache-Control`, and any eligible operation that is not a `GET`. A denied operation must fail
  the same guard.
- `src/schema.ts` derives TypeScript types (`Answer`, `AnswerWith`, `PathParams`) and a runtime
  check from that export. A JSON Schema keyword it does not handle becomes a type no value
  satisfies, so a type can never quietly widen to `unknown`. A schema of annotations alone
  (`Operation.input` and `Operation.result`, which a `node.action` may answer as any JSON value)
  is `Json`, any JSON value.
- `src/bridge.ts` holds `call(bridge, id, params)`. It returns a documented answer checked against
  the schema and throws a `BridgeError` on anything else. Error messages never contain the answer.
- `tests/types.ts` is the type check: the document's examples satisfy the derived types, and
  denied and incompatible shapes fail. `tests/bridge.test.mjs` exercises `call` against a fake
  bridge with `contracts/conn-session.json`. `tests/exposure.mjs` checks that the export exposes
  `operation-show` alone and lists what the allowlist keeps out.

Plain TypeScript, with no native or Conn runtime. The only dependency is `typescript` 5.9.3, the
version the hosted panels lock, used as a dev dependency.

## Check

```sh
cd contracts/typescript
bun install --frozen-lockfile   # once
./check.sh                      # offline
node export.mjs                 # after docs/openapi.json changes
```

`check.sh` runs these steps:

1. Checks the export is current (bytes) and exposes exactly `operation-show`. It lists
   the other operations that publish `"x-orbit-http-only": false` (`instance-wake`, `conn-me`).
2. Runs `tsc`.
3. Runs the runtime tests.
4. Runs these checks on temp copies:
   - An unrelated document edit (a new path, `instance-wake`'s summary) passes `--check`, and an
     edit to `operation-show` (its summary, or its `Operation` answer schema) fails it.
   - Retyping `Operation.created_at` fails `tsc` exactly on the two document examples.
   - Adding an `access_token` makes `operation-show` ineligible.
   - Dropping `operation-show` fails the export.
   - `operation-show` without `"x-orbit-http-only": false` (absent, `true`, a string) fails the export.
   - Listing `conn-environment-session` as eligible fails the export.
   - Listing `instance-wake` as eligible fails the export as a write, although the document
     publishes it with `"x-orbit-http-only": false`.
