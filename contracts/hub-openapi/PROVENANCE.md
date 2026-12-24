# Provenance

`orbit-hub-openapi` is written here. It copies no other crate's code.

- Output: the owned slots of `docs/openapi.json`, as follows:
  - the path operations of `orbit-hub-shared-operations`' `OPERATIONS`
  - the component schemas of its `schema::register`
- First written by this exporter from `docs/openapi.json` sha256 `5b43ef58903e68c1580653b7a02ddaa7eeab1ffb607aeb48d409f0a0fbd14ee5` (at `e8b28986`). Its output was sha256 `d1ae2d3bc965a6309059a7d596120a6952acbf8677d589bd1747c32602754815`.
- Writer: `to_bytes` writes the document the way it was already written: `json.dumps(indent=2, ensure_ascii=True)` plus a newline. Parsing and writing an unchanged document gives back the same bytes, so a write changes only the owned slots.

## What the first write changed

Taken from `orbit-hub-openapi --check` against `5b43ef58`. Every other byte stayed the same.

- `conn-environment-session` 200: adds a `Cache-Control` header (`const: no-store`). The Gateway already sent it, but the document described it only in prose.
- `conn-environment-session` 403: the inline answer `Forbidden (node_access.required)` became `$ref: #/components/responses/Forbidden`. That answer also names `peer.identity_unknown` and `peer.origin_forbidden`, which the admission middleware sends on this route (see `../hub-shared-operations/PROVENANCE.md`).
- Both operations: add `x-orbit-http-only` (`true` for the held session, `false` for `operation-show`). The value comes from `Auth::http_only`. The Gateway's access does not change.
- `Operation.result`: `oneOf [object, null]` became `type: [object, null]` with `additionalProperties: true`. It accepts the same values.
- `Operation.progress.items`: now `required: [phase, state, seconds]`, which the Gateway always writes. It also gains descriptions.
- New descriptions, taken from the rustdoc of the wire types: `ConnHeldSession`, `Operation`, `ErrorResponse` and `ErrorResponse.error`.

## Stored shapes (`d1ae2d3b…` to `ee96d5f4…`)

`operation:show` answers every Operation the Gateway stored, and the derived schema now says so:

- `Operation.input` and `Operation.result`: annotation-only schemas (any JSON value), no longer `type: object` and `type: [object, null]`. Both stay required. A `node.action` stores any JSON value.
- `Operation.progress.items.state`: a string, no longer an enum of six. The Gateway keeps any state a node reports.

The route, its method, path, statuses, codes and `x-orbit-http-only` are unchanged.

## Dependencies

- `orbit-hub-shared-operations` with `schema`, `schemars` `=1.0.4` (MIT), `serde` and `serde_json` with `preserve_order` (MIT OR Apache-2.0). None of them reach a runtime build, because no consumer depends on this crate.
