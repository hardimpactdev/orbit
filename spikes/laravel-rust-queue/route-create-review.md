# Create one working private Route

**For Nick’s review.** Port the ordinary `orbit route:create INSTANCE DOMAIN` path to the Rust Gateway behind the existing PHP front door. The caller supplies an active development Instance and an unused hostname under its serving Node’s private TLD. The Instance supplies the Project, scope and web root. The TLD already resolves to the Node.

```mermaid
sequenceDiagram
    participant C as Caller
    participant P as PHP front door
    participant R as Rust Gateway
    participant N as App-dev Node
    C->>P: POST /api/v1/routes
    P->>R: Authorized create request
    R->>R: Reserve pending Route and target, hold Node, commit Operation and plan
    R-->>P: Accepted with Operation ID
    P-->>C: HTTP 202
    R->>N: Read account and trust anchor
    R->>N: After checks, generate key and CSR locally
    N-->>R: CSR
    R->>R: Sign with the Gateway CA
    R->>N: Publish the site using existing executor steps
    N-->>R: Receipts through validated Caddy reload
    R->>N: Connect to Caddy by WireGuard IP and verify TLS for the hostname
    R->>R: Mark Route active, succeed Operation, release hold
```

The CLI sends this POST. The PHP MCP tool `route-create` dispatches the same request and returns the Operation with an `operation-show` poll hint. [HTTP route](../../apps/gateway/routes/api/route.php) · [MCP dispatch](../../apps/gateway/app/Http/Mcp/ApiDispatcher.php) · [MCP response](../../apps/gateway/app/Http/Mcp/ApiOperationTool.php)

Site publication is one chart phase. The executor receives separate signed orders over NATS. Following the admitted plan, it applies Caddy access and any app settings and pools, installs the signed leaf and account copies, ensures root trust, then validates and reloads the guarded Caddyfile. The leaf key stays on the Node. The Gateway owns signing, the TLS probe and the terminal database update. The existing executor catalog covers this path. The port needs Rust Gateway admission, step sequencing and result handling. [PHP admission](../../apps/gateway/app/Actions/Routes/AdmitRouteOperationAction.php) · [Engine steps](../../apps/gateway/app/Domain/Routes/RouteEngineFlow.php) · [Host inputs](../../apps/gateway/app/Domain/Routes/RouteHostSteps.php) · [Executor catalog](../../apps/agent/crates/executor-core/src/action.rs)

### One proposed native Swamp case

1. **Arrange.** Give the workflow two equivalent fresh fixtures on Beast 4225, one per owner. Use one unclustered app-dev Node per fixture with the required host, CSR and ACL features, and one active, non-Laravel checkout with a supported `public/` web root and no Route. Place a file with known fixture-specific bytes there. From a separate private client, resolve the proposed hostname through the fixture’s DNS, assert the answer is the serving Node, and establish that trusted HTTPS does not yet serve those bytes.
2. **Create once per owner.** Submit the same authorized request shape through ordinary PHP ingress, with `instance_id`, `domain` and default private publication. First select stock PHP with `route.create` enabled on its engine. Then select the candidate Rust handler in the isolated fixture. Require HTTP 202 in each. Retain the Operation ID, actual handler and worker, and the executor’s orders and receipts correlated to that Operation. Swamp drives and observes the case. The Gateways and executor do the work.
3. **Prove the result.** Poll `GET /api/v1/operations/{id}` until `succeeded`. Require `result.ready=true` and use `result.route_id` for `GET /api/v1/routes/{id}`. Match the active private hostname and target Instance. From the same client, GET the fixture file at the new hostname with normal DNS and the fixture CA. Require verified TLS, HTTP 200 without redirects, and the exact expected body digest on **both** owners. This last assertion exercises the app beyond PHP’s TLS-only readiness check.
4. **Record and clean up.** Retain native run/job/step IDs, source and binary pins, public responses, receipt identities, resolved address, HTTP status and expected/observed digests. Tear down each owned fixture in the workflow’s final job. This is a proof design awaiting execution.

### Chart provenance

Source base `0517c52bf0120bfbaa7bc8259ae76aa00abf86a4`. The public chart at `c1b06bf3692f5db002117ec93eb15987db768f13` was marked **reviewed**, Git blob `f6923a5151bd66e3b231a54e40d52c4b9d85a3b2`. The public and engine charts at the source base carry **draft** labels. Their blobs are `019b9f614a5c6214c59a9ab4cc81355c3201ce72` and `14007d6f7ef872a7b9714785cb4e2a4c0bfa146f`, respectively. This view preserves the historical decision and uses the pinned PHP engine’s current execution order. [Public chart](../../docs/cli/route/create.mmd) · [Engine chart](../../docs/cli/route/engine/create.mmd) · [PHP success projection](../../apps/gateway/app/Domain/Routes/NativeRouteConvergenceProjection.php)
