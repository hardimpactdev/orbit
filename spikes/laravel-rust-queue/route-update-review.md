# Move an existing app Route to a new hostname

**For Nick’s review.** An operator selects a new explicit domain for an active private app Route. The replacement serves the same Instance and has its own Route ID. The public PATCH accepts `domain`, `publication`, and `web_root`. Selecting a different Instance belongs to `route.target_set`, via `PUT /api/v1/routes/{route}/target`. [Request fields](../../apps/gateway/app/Http/Requests/Routes/UpdateRouteRequest.php) · [Endpoints](../../apps/gateway/routes/api/route.php) · [Controller](../../apps/gateway/app/Http/Controllers/Api/RoutesController.php)

```mermaid
sequenceDiagram
    participant C as Caller
    participant P as PHP front door
    participant R as Rust Gateway
    participant N as App-dev Node
    C->>P: PATCH the Route with the new domain
    P->>R: Authorized request from HTTP or MCP
    R->>R: Reserve pending replacement, capture plan, hold Node and bind Operation to worker
    R-->>P: Accepted with Operation ID
    P-->>C: HTTP 202 or MCP tool result
    R->>R: Recheck the plan under the hold
    R->>N: Check accounts and trust for both phases, then request a Node-local key and CSR
    N-->>R: CSR
    R->>R: Sign the CSR with the Gateway CA
    R->>N: Install the signed leaf and publish both names with a guarded Caddy reload
    R->>N: Verify TLS for the new name over WireGuard
    R->>R: Commit cutover to the replacement, mark the old Route retiring
    R->>N: Apply the lasting site, withdraw old leaves and read back the old name's absence
    R->>N: Verify a sibling over TLS if this Node serves one
    R->>R: Delete old Route, succeed Operation with replacement ID and release hold
```

**PHP reference.** `PATCH /api/v1/routes/{route}` and `POST /mcp` → `tools/call route-update` reach the same PHP kernel route with the caller’s WireGuard identity and Route access check. `RoutesController::update` calls `AdmitRouteOperationAction::update`. It reserves the replacement and captures the existing targets and publication plan through `NativeRouteAdmission`. The admitted `route.update` holds the serving Node. After commit, `StartAdmittedSwampRun` on `operation-starts` calls `StartSwampRun`. With `route.update` enabled in `ORBIT_ENGINE_KINDS` and an eligible plan and Node, it binds `RouteUpdateEngineFlow` and starts the signed engine. Otherwise the ordinary PHP workflow for Node work is `operation-route-update`. The proof below selects the signed path. [MCP dispatch](../../apps/gateway/app/Http/Mcp/ApiDispatcher.php) · [Admission](../../apps/gateway/app/Actions/Routes/AdmitRouteOperationAction.php) · [Start job](../../apps/gateway/app/Jobs/Operations/StartAdmittedSwampRun.php) · [Engine selection](../../apps/gateway/app/Infrastructure/Swamp/StartSwampRun.php)

**Worker and shared dependencies.** PHP’s `orbit:engine-consume` advances the bound steps on JetStream events and executor receipts. The proposed Rust owner uses the same durable consumer’s owner dispatch behind the PHP front door. Create and update share the Gateway’s site planning, CSR signing and TLS probe. The host steps use registered `account.read`, `file.read`, `tls.ensure_csr`, `file.ensure`, `ca.trust.ensure`, `config.apply` and, for planned pools, `systemd.unit.ensure`. Withdrawal reapplies the lasting Caddy configuration under its digest, removes the old leaf directories and reads Caddy’s admin API with `http.probe`. The two site publications must straddle the cutover. The chart groups their signed orders without changing their order or receipt requirements. The existing catalogue covers this path. Shared Rust work is the Route family’s ingress and worker binding plus the site, signing, probing and guarded Caddy helpers. [Consumer](../../apps/gateway/app/Console/Commands/EngineConsumeCommand.php) · [Owner dispatch](../../apps/gateway/app/Infrastructure/Engine/RustEngineWorker.php) · [Update flow](../../apps/gateway/app/Domain/Routes/RouteUpdateEngineFlow.php) · [Shared site steps](../../apps/gateway/app/Domain/Routes/RouteEngineFlow.php) · [Executor registry](../../apps/agent/crates/executor-core/src/action.rs) · [Executor dispatch](../../apps/agent/crates/executor/src/lib.rs)

### One native Swamp happy path

`route-update-private-hostname-serves-app` runs once against stock PHP and once against the candidate Rust owner after approval. Use equivalent, isolated fixture state on Beast 4225. Native Swamp steps own the public requests, bounded waits and assertions.

1. Start each leg with an **existing disposable Route** on one unclustered app-dev Node, explicit, active, private, with one active development target, no Route web-root override and a known file unique to that app. Use a target whose plan requires no URL, ACL, LAN or edge changes. Use two names inside the Node’s private TLD, so its existing DNS answer covers both. Require the registered host actions, `http.probe` and CSR support including `tls.csr_input`. From a private client, resolve both names to the serving address. Require trusted HTTPS on the old name to return 200 and the known bytes. Require the new name to be unclaimed in the catalog and absent from Caddy’s active sites.
2. Through the ordinary PHP address send one PATCH for the old Route ID with `{"domain":"<new-name>"}`. Require 202, kind `route.update` and an Operation ID. Poll `GET /api/v1/operations/{id}` within a fixed five-minute deadline. Require `succeeded`, `result.ready == true` and a new `result.route_id`. Record the actual handler, worker owner and signed step receipts for this ID in each leg.
3. Read the resulting Route and require the new domain, active/private state and the original target Instance ID. Require the old Route to have left the catalog and its hostname to be absent in live Caddy. From the same client use normal private DNS and the fixture CA to GET the known file **at the new hostname**, with TLS hostname verification enabled and redirect following disabled. Require HTTP 200 without a redirect and SHA-256 equal to the expected fixture digest. Keep the same assertions for both owners. This tests application content beyond the Gateway’s TLS readiness probe.
4. Record the native run ID, job and assert step, source and binary pins, resolved address, status, expected and observed digest, Route IDs and receipt identities. A final cleanup job releases each owned fixture and verifies removal of its disposable state. The historical `signed-route-domain-change` case supplies the known-page precedent. This proposed case starts with a Route already serving and invokes only the update write. [Existing cases](../../swamp/proof/route/update.cases.yaml) · [Known-page assertions](../../tools/swamp-proof-guest/route_update.py)

### Review and evidence status

Source base `0517c52bf0120bfbaa7bc8259ae76aa00abf86a4`. Public chart revision `65156a96ccdd284bcfc5358a84d3bf25352512b6` marked the PHP/Swamp design **reviewed**, blob `dbf42bd3a25f438bd21342859db37977eab658df`. The next chart revision, `49fcfaefc62093dbf8dacc9a3d0d884d901c1109`, reopened it as draft. At the source base the public chart blob is `248fe628ab4891f2101dde80ec1e0f786d5a0ee0` and the signed-engine chart blob is `4b01a3f7c83a152582d89d26658b245b5310e9e4`, both **draft**. The executor rewrite landed in `efa0f765b64d9c897d6b345574721e1d0b1baf95`. Nick’s review of this Rust Gateway design is pending. The PHP and Rust legs have zero runs for this case. [Public chart](../../docs/cli/route/update.mmd) · [Engine chart](../../docs/cli/route/engine/update.mmd)
