# Conn during the two-Gateway rollout

Conn desktop and iPhone use both Gateways until cutover. Fetch each Gateway's Instance pages separately, using its own API and cursor. Merge the rows for display. Store the source Gateway with each row and key it by `(gateway, instance_id)`. Two rows with ID `42` are distinct if one came from old Orbit and one from Omega. Use the row's Gateway for details, session holds and other Instance actions. Keep Project choices and Operation IDs tied to their source too. [Slice 4 card and decisions](https://github.com/hardimpactdev/orbit-omega-panel/blob/main/data/slice-4.json)

## Identity and errors

Route Omega HTTP API requests under `/api/v1` and MCP requests to `POST /mcp` over WireGuard. The Gateway looks up the connection's source IP. It does not use a forwarded address or an API bearer token. The iPhone is an enrolled operator node, like the Mac. An Instance container acts as its host node. Requests with a forbidden browser origin get 403 `peer.origin_forbidden`. [api/mod.rs](../crates/gateway/src/api/mod.rs) · [access.rs](../crates/gateway/src/access.rs) · [Architecture Charter, Decision 9](../docs/design/architecture-charter.md#9-unified-nats-websocket-auth-for-hud--conn-slices-34--ext-4)

HTTP API errors have `error.code` and `error.message`. Some have `error.details`. Match on the code. An unknown address gets 403, for example on `GET /api/v1/instances` with no body. A node without the required grant gets 403 with the consumer and serving node names. `serving_node` can be null for a collection. [api/mod.rs](../crates/gateway/src/api/mod.rs) · [api/node_access_tests.rs](../crates/gateway/src/api/node_access_tests.rs) · [OpenAPI](../docs/openapi.json)

```json
{"error":{"code":"peer.identity_unknown","message":"Active WireGuard peer identity required."}}
```

```json
{"error":{"code":"node_access.required","message":"Node access is required.","details":{"consumer_node":{"name":"polar"},"serving_node":{"name":"app-dev"}}}}
```

Collection reads need any access grant or Gateway authority. An Instance detail read needs access to its host or Gateway authority. Create, Operation detail, GitHub token and realtime calls require Gateway authority. An operator node gets it through a grant to the Gateway node. A node with an active `gateway` role or the Gateway's own host already has it. Session holds have a separate direct check below. [access.rs](../crates/gateway/src/access.rs)

MCP uses the same peer and Gateway access checks, including the 403 refusal codes above. Send a JSON-RPC 2.0 body with `jsonrpc`, `id`, `method` and `params` to `POST /mcp`. The client flow below uses HTTP. This MCP example shows a tool-level 404 in an HTTP 200 response. [api/mod.rs](../crates/gateway/src/api/mod.rs) · [api/node_access_tests.rs](../crates/gateway/src/api/node_access_tests.rs) · [api/operations.rs](../crates/gateway/src/api/operations.rs) · [OpenAPI](../docs/openapi.json)

```json
{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"operation-show","arguments":{"id":"a73d66a9-6dd1-4398-8ff0-ab83a596dad1"}}}
```

```json
{"jsonrpc":"2.0","id":1,"result":{"isError":true,"content":[{"type":"text","text":"{\"status\":404,\"error\":{\"code\":\"not_found\",\"message\":\"operation a73d66a9-6dd1-4398-8ff0-ab83a596dad1 not found\"}}"}]}}
```

## List and show Instances

`instance:list` is `GET /api/v1/instances` with no body. Optional query fields are `project` (slug), `node` (name), `limit` (1–200, default 50) and `cursor`. Example request `GET /api/v1/instances?project=shop&limit=50`. Results are sorted by ID. Pass back the opaque `meta.next_cursor` until it is null. An unknown Project filter gets 404 `not_found`. A malformed query, limit or cursor gets 422 `validation.failed`. [api/instances.rs](../crates/gateway/src/api/instances.rs) · [api/mod.rs](../crates/gateway/src/api/mod.rs) · [OpenAPI](../docs/openapi.json)

`instance:show` is `GET /api/v1/instances/{instance}` with no body. Use the numeric Instance ID, for example `GET /api/v1/instances/42`. It returns 200 with a single Instance in `data`, using the same record as the list. A missing or invalid ID gets 404 `not_found` for a caller with Gateway authority. [api/instances.rs](../crates/gateway/src/api/instances.rs) · [access.rs](../crates/gateway/src/access.rs) · [OpenAPI](../docs/openapi.json)

Both responses always include the `conn` field. It is null if there is no Conn Server record. When a node port is assigned and the server has yet to report its ID, it is `{"environment_id":null,"url":"http://10.44.0.5:3801"}`. Enable Connect when the Instance is active and both Conn fields are present. `conn.url` is the server on the node's private address and port. The top-level `url` is the app's Route. [api/instances.rs](../crates/gateway/src/api/instances.rs) · [api/instances/tests.rs](../crates/gateway/src/api/instances/tests.rs) · [db/conn.rs](../crates/gateway/src/db/conn.rs)

Example 200 list page.

```json
{
  "data": [{
    "id": 42, "project": "shop", "project_id": 7, "node": "app-dev",
    "name": "checkout-2", "default": false, "status": "active",
    "branch": "feature/checkout", "root": null, "effective_root": "public",
    "domain": null, "url": null, "container": "instance-42",
    "address": "10.253.0.21", "web_port": 8080, "checkout_path": "/srv/workspace",
    "starting_commit": "abc4567", "source_instance_id": 31, "seed": null,
    "kind": "development", "candidate_instance_id": null, "release": null,
    "deployment_branch": null, "selected_branch": "feature/checkout",
    "shared_paths": null, "auto_deploy": null, "power": "awake",
    "conn": {"environment_id": "env-checkout", "url": "http://10.44.0.5:3801"},
    "created_at": "2026-12-08T12:00:00Z", "updated_at": "2026-12-08T12:00:10Z"
  }],
  "meta": {"next_cursor": null}
}
```

Example 200 show response with fields omitted for brevity. The full record has every field shown on the list row.

```json
{"data":{"id":42,"node":"app-dev","status":"active","conn":{"environment_id":"env-checkout","url":"http://10.44.0.5:3801"}}}
```

## Hold a Conn Server session

`conn:environment:session` is `GET /api/v1/conn/environments/{environment}/session` with no body. Use the URL-encoded `conn.environment_id` from the row, for example `GET /api/v1/conn/environments/env-checkout/session`. Only the Instance's own node or a consumer with a direct grant to that node can hold this session. A grant to the Gateway by itself does not meet the direct check. A missing environment gets 404 `not_found` for a caller with Gateway authority. An inactive Instance gets 409 `conn.environment_unavailable`. A hold that changes during the read can get 409 `conn.session_pending`. Read again in that case. [api/conn.rs](../crates/gateway/src/api/conn.rs) · [api/conn_tests.rs](../crates/gateway/src/api/conn_tests.rs) · [access.rs](../crates/gateway/src/access.rs) · [OpenAPI](../docs/openapi.json)

The first GET returns 202 while the hold runs. Repeated GETs during that hold return the same Operation. Follow its UUID with `operation:show` using the delay in `poll_after_seconds`. When the Operation succeeds, GET the session again. A caller with only a direct host grant can use the session endpoint, but `operation:show` returns 403 `node_access.required`. Use a Gateway grant for the full Conn flow on current main. [api/conn.rs](../crates/gateway/src/api/conn.rs) · [api/conn_tests.rs](../crates/gateway/src/api/conn_tests.rs) · [access.rs](../crates/gateway/src/access.rs)

```json
{
  "data": {
    "id": "a73d66a9-6dd1-4398-8ff0-ab83a596dad1", "node": "app-dev",
    "kind": "conn.session_hold", "input": {"held_id": 3, "instance_id": 42, "consumer": "polar"},
    "status": "running", "result": null, "error": null,
    "created_at": "2026-12-08T12:01:00Z", "finished_at": null, "poll_after_seconds": 2
  }
}
```

A held session returns 200 and `Cache-Control: no-store`. Use `Authorization: Bearer <access_token>` on requests to the Conn Server at the returned `url`. Keep the token out of logs and caches. `expires_at` is null. The hold lasts until revoked. [api/conn.rs](../crates/gateway/src/api/conn.rs) · [api/conn_tests.rs](../crates/gateway/src/api/conn_tests.rs) · [operations/conn.rs](../crates/gateway/src/operations/conn.rs)

```json
{"data":{"environment_id":"env-checkout","url":"http://10.44.0.5:3801","token_type":"Bearer","access_token":"example-held-token","expires_at":null}}
```

If Conn loses the HTTP response, repeat the session GET. If the Gateway restarts during a hold, the Operation fails with `operation.interrupted: the Gateway restarted while this Operation ran; run it again`. Repeat the session GET to start a new hold. The Gateway revokes any session left by the interrupted hold before it issues another. Other hold failures appear in the Operation's `error` string, for example `conn.environment_asleep: instance 42 is frozen`. [operations/interrupt.rs](../crates/gateway/src/operations/interrupt.rs) · [operations/conn.rs](../crates/gateway/src/operations/conn.rs) · [api/conn_tests.rs](../crates/gateway/src/api/conn_tests.rs)

Removing the direct grant stops the Gateway from returning the token at commit. It also revokes the session at the Conn Server, which closes its open sockets. When Conn loses the socket, discard the token and recheck the session GET. A 403 ends the reconnect attempt until access returns. An administrator removes a grant with `DELETE /api/v1/nodes/{serving}/access/{consumer}`, no body, for example `DELETE /api/v1/nodes/app-dev/access/polar`. It returns 200 after revocation. A failed revoke, such as when a server is asleep, returns 502 `node_access.revoke_failed`. The grant stays removed. Repeating the DELETE retries the revoke. [api/node_access.rs](../crates/gateway/src/api/node_access.rs) · [operations/conn.rs](../crates/gateway/src/operations/conn.rs) · [api/conn_tests.rs](../crates/gateway/src/api/conn_tests.rs) · [OpenAPI](../docs/openapi.json)

```json
{"data":{"consumer_node":{"name":"polar"},"serving_node":{"name":"app-dev"},"already_absent":false,"self_lockout":false}}
```

## Read branches and open pull requests

`github:token` is `GET /api/v1/github/token?project=shop`, with the required Project slug in `project` and no body. It returns 200 and `Cache-Control: no-store`. The token works on the named GitHub repository with `contents: read` and `pull_requests: read`. `expires_at` is an RFC 3339 UTC timestamp. The Gateway can reuse a mint for up to 45 minutes. The limit is 12 eligible requests per rolling hour per Project, across callers. Cache hits and mint failures count. A 429 includes `Retry-After` in seconds. [api/github_token.rs](../crates/gateway/src/api/github_token.rs) · [api/github_token_tests.rs](../crates/gateway/src/api/github_token_tests.rs) · [github/token.rs](../crates/gateway/src/github/token.rs) · [OpenAPI](../docs/openapi.json)

```json
{"data":{"token":"ghs_example","expires_at":"2026-12-08T13:00:00Z","repository":"acme/shop","permissions":{"contents":"read","pull_requests":"read"}}}
```

| Status | Code and reason |
| --- | --- |
| 403 | `peer.identity_unknown`, `peer.origin_forbidden`, or `node_access.required` from admission |
| 403 | `source.github_app_denied` if the App is missing from this repository or lacks access |
| 404 | `not_found` if the Project slug is unknown |
| 422 | `validation.failed` for a missing or invalid query |
| 422 | `github_token.repository_unavailable` if the Project has no eligible `github.com` repository using `github_app` |
| 429 | `github_token.rate_limited` after 12 requests |
| 503 | `github_token.unconfigured` if the Gateway has no App, or `github_token.unavailable` if minting fails for another reason |

```json
{"error":{"code":"github_token.unconfigured","message":"no GitHub App is recorded on the Gateway"}}
```

Use the token as `Authorization: Bearer <token>` only on GitHub. Split `repository` into `owner` and `repo`. Issue the GETs below with no body, follow GitHub's `Link` header for more pages and read the branch names and PR head refs. These examples show the fields Conn needs from GitHub's array responses. For PRs from forks, check `head.repo.full_name` against the Project's repository before using `head.ref` for create. The create call fetches a branch of the Project's own repository. [GitHub branches API](https://docs.github.com/en/rest/branches/branches#list-branches) · [GitHub pull requests API](https://docs.github.com/en/rest/pulls/pulls#list-pull-requests) · [operations/instances.rs](../crates/gateway/src/operations/instances.rs)

```http
GET https://api.github.com/repos/acme/shop/branches?per_page=100
GET https://api.github.com/repos/acme/shop/pulls?state=open&per_page=100
```

```json
[{"name":"feature/checkout","commit":{"sha":"abc4567"}}]
```

```json
[{"number":12,"title":"Add checkout","html_url":"https://github.com/acme/shop/pull/12","head":{"ref":"feature/checkout","repo":{"full_name":"acme/shop"}},"base":{"ref":"main"}}]
```

## Start a dev Instance for a branch

1. Call `project:list` with `GET /api/v1/projects` on Omega, no body. Optional query fields are `node`, `limit` and `cursor`. For example, `GET /api/v1/projects?limit=50`. The optional node filter finds generic Projects about that node. The 200 response is sorted by name, then ID. Read the selected repository Project's `slug`. Find its active default Instance in the Instance list to get the serving `node`. That node must have an active `app-dev` role and the default must have a ready seed. [api/projects.rs](../crates/gateway/src/api/projects.rs) · [db/projects.rs](../crates/gateway/src/db/projects.rs) · [api/instances.rs](../crates/gateway/src/api/instances.rs) · [OpenAPI](../docs/openapi.json)

   ```json
   {
     "data": [{
       "id": 7, "name": "Shop", "slug": "shop", "code": "SHP", "type": "laravel-app",
       "repository_url": "https://github.com/acme/shop.git", "source_access": "github_app",
       "default_branch": "main", "root": "public", "node": null, "instructions": null,
       "created_at": "2026-12-08T11:00:00Z", "updated_at": "2026-12-08T11:00:00Z"
     }],
     "meta": {"next_cursor": null}
   }
   ```

2. Call `instance:create` with `POST /api/v1/instances` and a JSON body. Required strings are `project` (slug), `node` and `name`. Send the selected Git `branch` as a separate field. The name can use 1–63 lowercase letters, digits and inner hyphens. Avoid `default` and the Project's default branch name, which both select the default. The other optional fields are `root`, `domain`, `databases` (up to 16 slugs or objects with `slug` and optional `prefix`) and `seed_archive` (`name`, `sha256`, `bytes`, for creating a default). The branch flow can omit those four. [api/instances.rs](../crates/gateway/src/api/instances.rs) · [OpenAPI](../docs/openapi.json)

   ```json
   {"project":"shop","node":"app-dev","name":"checkout","branch":"feature/checkout"}
   ```

   On 409 `instance.placement_conflict` or `instance.removal_conflict` for a taken name, retry with a fresh name, for example `checkout-2`, and the same branch. An exact matching create can replay the existing Instance's Operation as 202, even if it is already done. If using the optional `Idempotency-Key` header, keep the same key on a transport retry of the same request and use a new key after changing the name. A changed input under a used key gets 409 `operation.idempotency_conflict`. Other conflicts, such as `instance.default_missing`, `instance.default_seed_in_flight`, `instance.default_elsewhere`, `instance.host_unavailable` or `conn.port_unavailable`, need their own handling. A name change cannot resolve those. [api/instances.rs](../crates/gateway/src/api/instances.rs) · [api/idempotency.rs](../crates/gateway/src/api/idempotency.rs) · [api/instances/tests.rs](../crates/gateway/src/api/instances/tests.rs)

   ```json
   {"error":{"code":"instance.placement_conflict","message":"Instance placement is immutable."}}
   ```

   Example 202 for the accepted retry. Its Operation UUID is `data.id`. Its Instance ID is `data.input.instance_id`. A copy's input also names its default as `data.input.seed_instance_id` (here `7`). The create holds that default's seed until it ends, so no deploy of the default replaces the seed while the copy is made.

   ```json
   {
     "data": {
       "id": "20151c37-5570-4bfe-b479-a138af090d41", "node": "app-dev",
       "kind": "instance.create",
       "input": {"instance_id": 42, "project": "shop", "name": "checkout-2", "seed_archive": null, "seed_instance_id": 7},
       "status": "running", "result": null, "error": null,
       "created_at": "2026-12-08T12:00:00Z", "finished_at": null, "poll_after_seconds": 2
     }
   }
   ```

3. Call `operation:show` on the same Gateway with `GET /api/v1/operations/{id}`, using the UUID and no body. Example `GET /api/v1/operations/20151c37-5570-4bfe-b479-a138af090d41`. On 200 it uses the same Operation fields as the 202 response, with compact scalar `input` and a `progress` array of `{phase, state, seconds}`. While `status` is `running`, wait `poll_after_seconds` before each poll. The delay starts at 2 seconds and caps at 15. Stop on `failed` and use the `error` string. Success is `succeeded` and the delay is null. A bad or unknown UUID gets 404 `not_found`. The successful hold result has `instance_id`, `consumer` and `session_id`. The create result has the fields shown below. [api/operations.rs](../crates/gateway/src/api/operations.rs) · [operations/progress.rs](../crates/gateway/src/operations/progress.rs) · [operations/conn.rs](../crates/gateway/src/operations/conn.rs) · [operations/instances.rs](../crates/gateway/src/operations/instances.rs) · [OpenAPI](../docs/openapi.json)

   ```json
   {
     "data": {
       "id": "20151c37-5570-4bfe-b479-a138af090d41", "node": "app-dev",
       "kind": "instance.create",
       "input": {"instance_id": 42, "project": "shop", "name": "checkout-2", "seed_archive": null, "seed_instance_id": 7},
       "status": "succeeded", "error": null, "created_at": "2026-12-08T12:00:00Z",
       "finished_at": "2026-12-08T12:00:10Z", "poll_after_seconds": null,
       "progress": [{"phase": "checkout", "state": "done", "seconds": 1.5}],
       "result": {
         "instance_id": 42, "container": "instance-42", "address": "10.253.0.21",
         "branch": "feature/checkout", "commit": "abc4567", "from": "seed-abc1234",
         "seed": null, "steps": [], "units": [], "processes": [], "databases": [],
         "conn": {"environment_id": "env-checkout", "url": "http://10.44.0.5:3801"},
         "schedules": 0, "route": null, "phases": {"schedules":{"state":"done","seconds":0.2}},
         "seconds": 10
       }
     }
   }
   ```

4. Fetch `GET /api/v1/instances/42` and confirm `data.status` is `active`. Read `data.conn` from that record, then use the held-session flow. `active` is the Instance status. The Operation status is `succeeded`. [api/instances.rs](../crates/gateway/src/api/instances.rs) · [operations/instances.rs](../crates/gateway/src/operations/instances.rs)

## Live events

Discover the listener with `GET /api/v1/realtime`, no query or body. The 200 response has `url`, `subject` and the advertised `events` array. Use the returned URL from `ORBIT_REALTIME_URL` when it is a `ws://` or `wss://` listener. A null URL means no listener is configured. A plain NATS URL cannot be used with this grant. [api/realtime.rs](../crates/gateway/src/api/realtime.rs) · [realtime.rs](../crates/gateway/src/realtime.rs) · [main.rs](../crates/gateway/src/main.rs) · [OpenAPI](../docs/openapi.json)

```json
{
  "data": {
    "url": "wss://gateway.omega.test:4223",
    "subject": "omega.events.>",
    "events": ["node.created", "node.updated", "node.deleted",
      "instance.created", "instance.updated", "instance.deleted",
      "route.created", "route.updated", "route.deleted",
      "process.created", "process.updated", "process.deleted",
      "operation.created", "operation.updated", "activity.created"]
  }
}
```

Call `POST /api/v1/realtime/auth` with no query or body and with the same WireGuard source IP the WebSocket will use. The 200 response has `Cache-Control: no-store`, `data.token` and `data.expires_at` (Unix seconds, 900 seconds after minting). The caller must have Gateway access. An unknown peer, forbidden origin or missing grant gets the corresponding 403 above. [api/realtime.rs](../crates/gateway/src/api/realtime.rs) · [api/mod.rs](../crates/gateway/src/api/mod.rs) · [nats_auth.rs](../crates/gateway/src/nats_auth.rs) · [OpenAPI](../docs/openapi.json)

```json
{"data":{"token":"example-nats-grant","expires_at":1796732100}}
```

Open the returned WebSocket URL and pass the grant as the NATS CONNECT token, for example `connect({servers: "wss://gateway.omega.test:4223", token: grant.token})` with a NATS WebSocket client. Subscribe to the returned `subject` only, for example `subscribe("omega.events.>")`. The grant has no publish permission. Mint before every initial connect and reconnect, including reconnects after network changes. Replace the connection and resubscribe before `expires_at`. NATS closes it at expiry. Configure reconnect handling so it cannot reuse a stale token. [nats_auth.rs](../crates/gateway/src/nats_auth.rs) · [realtime.rs](../crates/gateway/src/realtime.rs) · [Architecture Charter, Decision 9](../docs/design/architecture-charter.md#9-unified-nats-websocket-auth-for-hud--conn-slices-34--ext-4)

Each message on `<prefix>.events.<type>` has `type`, `id` (number or string), `at` (UTC timestamp) and `data` (the committed record snapshot). The Instance event snapshot has no `conn` field. Fetch `instance:show` for Conn details when a row changes. Operation events can prompt a refresh. Read the result through `operation:show`. There is no replay. Refresh from the Gateway after reconnecting. [realtime.rs](../crates/gateway/src/realtime.rs) · [OpenAPI](../docs/openapi.json)

```json
{
  "type": "instance.updated", "id": 42, "at": "2026-12-08T12:00:10Z",
  "data": {"id": 42, "project": "shop", "project_id": 7, "node": "app-dev",
    "name": "checkout-2", "status": "active", "branch": "feature/checkout",
    "domain": null, "url": null, "container": "instance-42", "kind": "development",
    "power": "awake", "starting_commit": "abc4567",
    "created_at": "2026-12-08T12:00:00Z", "updated_at": "2026-12-08T12:00:10Z"}
}
```

## Old Gateway and retired paths

Keep profiles, panels, settings and push on the old Gateway during the rollout. Extension 4 moves profiles and settings. Push is deferred. Keep the existing adapter for old-Gateway Instances, including production and the `orbit` and `orbit-omega` Projects while they stay there. [Slice 4 decisions](https://github.com/hardimpactdev/orbit-omega-panel/blob/main/data/slice-4.json)

Do not call pairing endpoints, `conn:environment:list`, `conn:project:branches`, reservation or name-check endpoints, or Conn-only create/list endpoints on Omega. The held-session request, core Instance endpoints and direct GitHub reads cover the flow. The Conn thread index is dropped. [Slice 4 card and decisions](https://github.com/hardimpactdev/orbit-omega-panel/blob/main/data/slice-4.json)
