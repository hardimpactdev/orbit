---
title: "ADR 0274: Provision routed agent clients on agent Nodes"
sidebarTitle: "0274 Routed agent clients"
description: "In progress. The agent role takes a clients input. On a Linux agent Node that already runs a registered host Conn Server, Orbit installs the selected CLIs through the Tool contracts of ORB-6246 and wires each one to the AI router with one Orbit-owned Conn instance, applied live. A change of the router's providers or of the selection applies again."
---

# ADR 0274: Provision routed agent clients on agent Nodes

When Orbit applies the `agent` role to a Node and the AI router is enabled, the CLIs the role selects are installed and wired to the router. The ai-router extension owns one mapping from a router provider to the Conn client that uses it; containers and agent Nodes both read it.

## Status

In progress.

v1, as scoped by the owner on 2026-11-28: the `clients` input, the CLI installs, the live apply with the router's client key, and the trigger (built). Pending: the Conn route of the [contract](#conn-route-contract), a Conn task; and the nested-fleet proof (ORB-6329).

Principle: [One way, one name](/mission#principles) and [Deterministic first](/mission#principles). One mapping holds each client rule, and one converge reaches every agent Node.

## Context

- Containers get their routed clients at create, from the same rules: the model environment, the Claude and Codex instances of a task copy and the Antigravity instance of a Conn container.
- Bare agent Nodes got theirs by hand. The `agent` role only recorded a fact.
- The router knows models as `{id, provider}` and its provider pools from the Valkey snapshot `orbit:ai-router:snapshot`. Its live pools are claude, codex, antigravity, grok and kimi. Conn has the drivers `claudeAgent`, `codex`, `antigravity` and `grok`; kimi has none.
- Conn Server reads `settings.json` only at start. Its `server.updateSettings` reconciles a provider-instance mutation live and moves inline secrets into its secret store.

## Decision

The ai-router extension maps each router provider to its Conn client, and a Linux agent Node gets the CLIs its role selects, installed and wired to the router live.

### R1. One mapping in the ai-router extension

`Orbit\Extensions\AiRouter\Domain\AiRouterClientMap` holds one entry per router provider that has a Conn client:

| CLI | Conn driver | Tool | Base URL | Key |
| --- | --- | --- | --- | --- |
| `claude` | `claudeAgent` | `release` package `claude-code` | `ANTHROPIC_BASE_URL`, the origin | `ANTHROPIC_AUTH_TOKEN`, a sensitive environment entry |
| `codex` | `codex` | `release` package `codex` | `model_provider="orbit"` launch arguments, `base_url` the origin with `/v1` | `ORBIT_MODEL_KEY` through the provider's `env_key`, a sensitive environment entry |
| `antigravity` | `antigravity` | `release` package `antigravity` (`agy`) | `GOOGLE_GEMINI_BASE_URL`, the origin without `/v1` | `config.apiKey`, which Conn stores as a secret |
| `grok` | `grok` | `release` package `grok` (skipped, R4) | `GROK_MODELS_BASE_URL`, the origin with `/v1` | `XAI_API_KEY`, a sensitive environment entry |

A router provider with no entry, such as kimi, is skipped and named in the profile, not an error. The key is the router's direct-client key, an entry of CLIProxyAPI's `api-keys` as hand-made agent Nodes use it in `CLIPROXY_API_KEY`. Setup stores it as the Gateway secret `ai_router.client_key` (`cliproxy_client_key`); without it the Node reports `router_client_key_missing` and nothing is written. The guard's anchor and the containers' task key never leave the Gateway this way, and Orbit issues no key of its own.

### R2. Containers read the mapping through a plug-in point

Core reaches the mapping through `App\Domain\RoutedClients\RoutedAgentClients`, which the extension binds. The container output stays byte for byte the same.

### R3. Clients input and client profile

The role-add request for `agent` takes `clients`, a list from `claude`, `codex`, `antigravity` and `grok`, kept as the Node setting `agent.clients`. The same request with `converge_existing` on the active assignment updates it, as a succeeded `node.role_converge`; removing the role drops it. A change starts the next pass (R7): a newly selected CLI installs and applies, and a deselected one has only its Orbit-owned instance disabled, its Tool still installed. Missing or empty, it selects every CLI the router routes that has a mapping entry.

`RoutedAgentClients::profile(Node)` returns `RoutedClientProfile`: the router origin, the key reference, the selected providers to apply, the CLIs to install, the Conn instances keyed by instance ID, the instances to disable, and the typed skips:

- `not_routed`: a selected CLI the router does not serve now.
- `cli_not_pinned`: a CLI the machine-software recipe does not pin.
- `grok_binary_compressed`: grok, whose release ships its binary only brotli-compressed (R4).
- `cli_unavailable_on_platform`: a Node the `release` manager does not run on.

Each instance takes its Conn driver ID as its instance ID (`claudeAgent`, `codex`, `antigravity`, `grok`), or `<driver ID>_orbit` beside an instance there that Orbit does not own (R5).

### R4. CLI installs

Every CLI installs as a `release` Tool of ORB-6246, from its pin in the recipe's agent folder: the artifact and checksum the containers' agent folder runs. The release phase checks the pin's own SHA-256 or SHA-512, unpacks into a version folder and switches `/opt/orbit-clients/bin/<bin>` with one rename. That prefix is root's and every account runs it, the Conn service's too, so an instance names `/opt/orbit-clients/bin/claude`, `codex` or `agy`, and only once its Tool is installed at the version it desires. No `vp` store is involved.

| CLI | Agent-folder pin, at the recipe's current version | Artifact | Checksum |
| --- | --- | --- | --- |
| `claude` | `claude-code` | `@anthropic-ai/claude-code-linux-x64` npm tarball, binary `package/claude` | the recipe's SHA-512 |
| `codex` | `codex` | `@openai/codex` linux-x64 npm tarball, binary `package/vendor/x86_64-unknown-linux-musl/bin/codex` | the recipe's SHA-512 |
| `agy` | `antigravity` | `agy_cli_linux_x64.tar.gz` release, binary `antigravity` | the recipe's SHA-256 |
| `grok` | `grok` 1.0.52, `node_only` | `@xai-official/grok-linux-x64` npm tarball | its published SHA-512 integrity |

Grok's pin is marked `node_only`, so the containers' agent folder leaves it out and container output does not change. Its linux-x64 package ships the binary only as `bin/grok.br`, brotli-compressed, which the `@xai-official/grok` package's postinstall unpacks with Node. A release Tool unpacks a tarball and decompresses nothing, so a selected grok is skipped with `grok_binary_compressed`. It needs either an xAI release that ships the binary itself, or a decompression step in the release phase. Its mapping row, with the environment CONN-6349 verified, waits for that.

### Release Tool manager

`release` is the ORB-6246 Tool manager for a CLI that ships only as a checksummed release tarball. Its contract:

- A package is a pin of the recipe's agent folder that has a tarball and one `bin`, such as `antigravity`. The version is that pin's version, and an admission with another version is refused, as `conn-server` refuses a release its catalog lacks.
- The Node scope is `/opt/orbit-clients`. A release unpacks into `/opt/orbit-clients/<package>/<version>`, and `/opt/orbit-clients/bin/<bin>` links to its binary. The profile names that link as the CLI's path, such as `/opt/orbit-clients/bin/agy`.
- An install or update downloads the pin's URL into a staging folder, checks its SHA-256 before it unpacks anything, unpacks into a new version folder, and switches the link with one rename. A failed check leaves the link as it was. The inventory reads the version folder the link points to.
- A removal drops the link and the version folders. Membership, ownership, the per-Node lock and the Tool converge are ORB-6246's own.
- No Node runs a script. The orchestrator chose an Ansible phase on 2026-11-27, as the Conn rollout installs its tarball: `operation-tool-release` with `get_url` and the pinned checksum, `unarchive`, a link moved with `mv -T`, and a read-back. `tool.install`, `tool.update` and `tool.remove` of a `release` Tool admit `tool.release`, and `tool:converge` hands a failed or drifted release Tool to the same phase. Moving this family onto the signed executor ([ADR 0271](/decisions/0271-run-operations-on-a-gateway-state-machine-over-nats)) is a separate migration that follows this one.

### R5. Ownership of Conn instances

The Gateway records, per Node and Conn environment, the instance IDs it applied and the digest of each applied instance (`routed_client_instances`). `RoutedClientPlan` turns the profile, Conn's current `providerInstances` and that record into `upsert` mutations:

- A profile instance is upserted when its recorded digest differs or Conn does not hold it enabled. Conn keeps a key out of the settings it returns, so the digest, not a comparison with them, says whether it is current.
- An instance Orbit has no ownership record of is never adopted, whatever it routes to: one at a profile ID stays as it is, and the managed instance goes beside it as `<id>_orbit`. The route is read only to repair an owned instance whose effective route drifted: Claude's `ANTHROPIC_BASE_URL`, Antigravity's `GOOGLE_GEMINI_BASE_URL`, and for Codex the base URL of the model provider it selects, from every spelling of its overrides.
- Every write to an owned instance keeps what the held instance has of its own: a repair, a key rotation, a profile change and a disable alike. For Codex that includes its launch arguments that are not part of the route, after the managed ones. An instance with a variable Conn shows without its value, such as a sensitive one of the user's, cannot be kept whole: an owned one is left as it is with `instance_conflict`. The key goes only into the fields the mapping's own instance names for it, never into a field kept from the user's instance, such as a `config.apiKey` a user gave Codex.
- An instance there that routes elsewhere is the user's: it stays, and the profile instance goes beside it as `<id>_orbit`, which it keeps when the user's instance goes. When that ID is taken too, the Node reports `instance_conflict`, nothing changes, and it stays pending, so the pass is not recorded.
- The record is kept per Conn environment ID, so a replacement Conn Server on the same Node starts with no owned instances. A route answer that is not a JSON object of instances, each an object, is `conn_unreadable`, before any key or Tool write and after a mutation alike.
- An owned instance whose CLI the role no longer selects, or whose provider is no longer routed, is upserted with `enabled: false`, and its record stays, so the next profile that selects and routes it restores it.
- No other instance is named. A user-made instance such as `codex_work` or `claudeMine` stays as it is.

### R6. Live apply

On a Linux agent Node that runs a registered host Conn Server, the converge applies the instances through the Conn route of the [contract](#conn-route-contract) below, with that server's admin session, with no restart. The server is the newest host registration when all of them name one address. A Conn Server without the route ends with `conn_update_required`; a Node without a registered host Conn Server ends with `conn_not_registered`; a read that is not the contract's object of instances is `conn_unreadable`. Each changes nothing. A pass with nothing to change is a no-op: `unchanged`.

### Conn route contract

Conn adds two HTTP routes beside `/api/projects/mutate`, in `conn-server/src/http.rs`. Both authenticate as that route does: a bearer admin session, checked by `authenticated`, with the error bodies Conn already returns. Both need the scope `providers:manage`.

`GET /api/settings/provider-instances`

- `200`: `{"providerInstances": {<instanceId>: <instance>}}`, the `providerInstances` of the saved settings in the client view of `server.getSettings`. A secret never appears: a secret `config` field (`settings/generated.rs` `PROVIDER_CONFIG`) and the value of a `sensitive` environment entry are left out, as the client view leaves them out.
- `401` `{"reason": "invalid_credential" | "missing_credential"}`; `403` `{"reason": "scope_required", "requiredPermission": "providers:manage"}`.

`POST /api/settings/provider-instances`

- Request: `{"mutations": [{"operation": "upsert" | "create" | "remove", "instanceId": "<id>", "instance": {...}}]}`, at most 32 mutations. Each mutation has the shape of `server.updateSettings`' `providerInstanceMutation`; `instance` is absent for `remove`.
- Conn applies the mutations in order to one copy of the settings, as `apply_provider_instance_mutation` does, then saves and reconciles once, exactly as one `server.updateSettings` call does, with no restart. Inline secrets, a secret `config` field and the value of an environment entry with `"sensitive": true`, move into Conn's secret store as `server.updateSettings` moves them. If any mutation fails, Conn saves nothing.
- `200`: `{"providerInstances": {...}}`, the client view after the save, as the `GET` returns it.
- `400` `{"reason": "invalid_mutation", "index": <n>, "message": "..."}` for an unknown operation, a missing `instanceId` or `instance`, or more than 32 mutations; `401` and `403` as the `GET`; `503` `{"reason": "engine_unavailable"}` when the server runs without its engine.
- Idempotent: an `upsert` of an instance equal to the saved one changes nothing and returns the same body. Conn logs no request body and no secret.

Follow-up: once the Conn release with these routes exists, a separate change bumps the `conn-server` pin of the machine-software recipe and the Conn host rollout version.

### R7. Trigger

`ai-router:client-converge --changed` runs each minute while the extension is enabled. It compares the digest of the snapshot's routed providers and their models, and of each agent Node's `clients` and host registrations, with the digest of the last pass that reached every agent Node. On a change, or when that pass is a day old, it converges every active Linux agent Node. A Node that fails or waits is reported and the pass is not recorded, so the next tick tries again. Without an authoritative snapshot nothing changes: a missing snapshot is no evidence that a provider left the router.

## Rejected alternatives

- **An ownership marker in Conn's settings.** Conn has no field for it, and a user who copies an instance copies the marker too. The Gateway's record is the one owner.
- **Writing `settings.json` and restarting Conn.** A restart ends running turns. The route reconciles live.
- **A WebSocket RPC client in the Gateway.** One HTTP route in Conn, which Orbit also owns, costs less than a second client stack.

## Consequences

- Applying the `agent` role with its `clients`, or adding a provider to the router, needs no hand edit on a Node that runs a registered Conn Server.
- A new Conn driver needs one mapping entry.

### Follow-ups

Out of v1, removed from this change on 2026-11-28:

- A Conn Server first install on an agent Node, its enrolment in the Conn host rollout set, and the resume and adoption of installs.
- The keyed rollout workflow `operation-fleet-conn-server-keyed`, its grant, `router_key` runs, and the batching and canary changes in `ConnServerRollout`.
- A CLIProxyAPI key per Node, its revocation, and the role and Node removal hooks.
- macOS agent Nodes.
- A `--clients` option of `orbit node:role:add`; the API request and its MCP tool take `clients`.

## Affects

- Components: apps/gateway, apps/docs
- ADRs: builds on [ADR 0212](/decisions/0212-turn-proxycli-into-the-ai-router-extension).
- Detail: [AI router](/reference/ai-router#routed-agent-clients), [Development containers](/reference/development-containers), [Tools](/reference/tools).
- Verify: Pest tests of the mapping, the unchanged container output, the profile, the `clients` input and the apply plan; a nested-fleet proof of the converge (ORB-6329).
