# Create one working private Route

**For Nick’s review.** Port the ordinary `orbit route:create INSTANCE DOMAIN` path to the Rust Gateway behind the existing PHP front door. The caller supplies an active development Instance and an unused hostname under its serving Node’s private TLD. The Instance supplies the Project, scope and web root. The TLD already resolves to the Node.

[Optimized Orbit command-flow source](route-create/create.mmd) · [Existing public flow](../../docs/cli/route/create.mmd) · [Existing engine flow](../../docs/cli/route/engine/create.mmd)

The CLI sends this POST. The PHP MCP tool `route-create` dispatches the same request and returns the Operation with an `operation-show` poll hint. [HTTP route](../../apps/gateway/routes/api/route.php) · [MCP dispatch](../../apps/gateway/app/Http/Mcp/ApiDispatcher.php) · [MCP response](../../apps/gateway/app/Http/Mcp/ApiOperationTool.php)

The executor receives separate signed orders over NATS. Following the admitted plan, it applies Caddy access and any app settings and pools, installs the signed leaf and account copies, ensures root trust, then validates and reloads the guarded Caddyfile. The leaf key stays on the Node. The Gateway owns signing, the TLS probe and the terminal database update. The account and trust-anchor reads can start together, as PHP’s dependency graph already permits. Both checks precede the first mutation. The existing executor catalog covers this path. The port needs Rust Gateway admission, step sequencing and result handling. [PHP admission](../../apps/gateway/app/Actions/Routes/AdmitRouteOperationAction.php) · [Engine steps](../../apps/gateway/app/Domain/Routes/RouteEngineFlow.php) · [Host inputs](../../apps/gateway/app/Domain/Routes/RouteHostSteps.php) · [Executor catalog](../../apps/agent/crates/executor-core/src/action.rs)

### One proposed native Swamp case

1. **Arrange.** Give the workflow two equivalent fresh fixtures on Beast 4225, one per owner. Use one unclustered app-dev Node per fixture with the required host, CSR and ACL features, and one active, non-Laravel checkout with a supported `public/` web root and no Route. Place a file with known fixture-specific bytes there. From a separate private client, resolve the proposed hostname through the fixture’s DNS, assert the answer is the serving Node, and establish that trusted HTTPS does not yet serve those bytes.
2. **Create once per owner.** Submit the same authorized request shape through ordinary PHP ingress, with `instance_id`, `domain` and default private publication. First select stock PHP with `route.create` enabled on its engine. Then select the candidate Rust handler in the isolated fixture. Require HTTP 202 in each. Retain the Operation ID, actual handler and worker, and the executor’s orders and receipts correlated to that Operation. Swamp drives and observes the case. The Gateways and executor do the work.
3. **Prove the result.** Poll `GET /api/v1/operations/{id}` until `succeeded`. Require `result.ready=true` and use `result.route_id` for `GET /api/v1/routes/{id}`. Match the active private hostname and target Instance. From the same client, GET the fixture file at the new hostname with normal DNS and the fixture CA. Require verified TLS, HTTP 200 without redirects, and the exact expected body digest on **both** owners. This last assertion exercises the app beyond PHP’s TLS-only readiness check.
4. **Record and clean up.** For each owner, count signed orders by action and record elapsed time on the same workflow clock from HTTP 202 to first observed terminal response (including the poll interval). Retain native run/job/step IDs, source and binary pins, public responses, receipt identities, resolved address, HTTP status and expected/observed digests. Tear down each owned fixture in the workflow’s final job. This is a proof design awaiting execution.

### Chart provenance

Source base `0517c52bf0120bfbaa7bc8259ae76aa00abf86a4`. The public chart at `c1b06bf3692f5db002117ec93eb15987db768f13` was marked **reviewed**, Git blob `f6923a5151bd66e3b231a54e40d52c4b9d85a3b2`. The public and engine charts at the source base carry **draft** labels. Their blobs are `019b9f614a5c6214c59a9ab4cc81355c3201ce72` and `14007d6f7ef872a7b9714785cb4e2a4c0bfa146f`, respectively. This view preserves the historical decision and uses the pinned PHP engine’s current execution order. [Public chart](../../docs/cli/route/create.mmd) · [Engine chart](../../docs/cli/route/engine/create.mmd) · [PHP success projection](../../apps/gateway/app/Domain/Routes/NativeRouteConvergenceProjection.php)

The first Rust review sketch is preserved at commit `0e364ffac2990dc6201a3f4072f1e3255496a0c2`, document blob `96d3fd6bacd66ef1dc410a0167f594ec67304b0c`. Both proposals await chart review.

## Nick's Caddy Converge and Target Set decisions

Nick explicitly approved both designs below for isolated implementation and separate native Swamp PHP comparisons on Beast 4225. The chart and brief pins remain the reviewed source.

| Operation | Revision | Commit | Chart blob | Brief blob |
|---|---|---|---|---|
| `route.caddy_converge` | R1 | `87ab37ea09be705e00f0a7cdd9766e9787e81abc` | [fe655ff1c2624d12f2812d4a51b9be8249f05a5f](/home/agent/.t3/userdata/worktrees/workspace/t3-7c03cd3a-b6622f8663044aec/spikes/laravel-rust-queue/route-caddy-converge/caddy-converge.mmd) | [98e00286dc0f4f36fd5eccd5d52d71930465ec70](/home/agent/.t3/userdata/worktrees/workspace/t3-7c03cd3a-b6622f8663044aec/spikes/laravel-rust-queue/route-caddy-converge/review.md) |
| `route.target_set` | R2 | `cdf48875bbe3b78cf920a070e5556b876df8ce60` | [00b84b583eecde3762699bcccbe9901600d731e2](/home/agent/.t3/userdata/worktrees/workspace/t3-2c11b494-1b9200515beb566b/spikes/laravel-rust-queue/route-target-set/target-set.mmd) | [3de4a50ac94935bd1398cbc21f1e0e30b3866813](/home/agent/.t3/userdata/worktrees/workspace/t3-2c11b494-1b9200515beb566b/spikes/laravel-rust-queue/route-target-set-review.md) |

Target Set R1 remains superseded at commit `431bfedfb2bac3bcf4302553154b1210ec0bca6c`, chart blob `c71881c1d0eccb51777382019a523067dd13770b` and brief blob `d4bc5a01ebe64a187ceaaa5651115666bf7e89fc`. Its reviews remain in that history. Both new native comparisons await execution.

### Shared Caddy publication dependency

The checked-out executor and upstream main `3727df106cd8d6056ad61ac657777cf690c1dc3a` lack a compatible Caddy action. At upstream main, `config_apply` calls the staged `validate_sudoers` at line 213, writes live files, then runs the remaining validators at line 237. #4452 staged validation covers sudoers. The open PR and active-owner checks found no Caddy publication owner. [Spike config apply](../../apps/agent/crates/host/src/config.rs) · [Upstream source](https://github.com/hardimpactdev/orbit/blob/3727df106cd8d6056ad61ac657777cf690c1dc3a/apps/agent/crates/host/src/config.rs#L213)

The Caddy Converge implementation owner owns the experimental shared capability and common Route build integration. Both variants guard the revision under the publication lock, stage a sibling with final `root:caddy 0640` metadata, validate as caddy before any live replacement, reload after publication, keep the validated file on reload failure, and verify live state after reload. Manual Converge promotes the exact validated candidate. Target Set can retain a matching regular inode and reloads in either case. Feature eligibility precedes effects. The existing `config.apply` contract and stock PHP are the references for their respective paths.

| Operation | Isolated worktree | Scope |
|---|---|---|
| Caddy Converge R1 | [t3/3d91046f](/home/agent/.t3/userdata/worktrees/workspace/t3-3d91046f-07eb29e23071404a) | Sole shared publisher, Gateway integration and matched Gateway/executor release build owner. Owns the manual Artisan comparison. |
| Target Set R2 | [t3/58a07c63](/home/agent/.t3/userdata/worktrees/workspace/t3-58a07c63-48a83a331de3e376) | Owns the operation-specific Rust module and public PUT comparison. Stages the matched release from the shared owner. |

Both Codex runs record `gpt-6.2-sol` with `high` effort. The two stock PHP comparisons proceed independently. The owners exchange the publisher interface, Target Set source commit and matched release manifest under `/tmp/route-caddy-4225.I7mw73gg/`. The common Route integration has a separate commit boundary for eventual reconciliation with the independently built Process branch.

### Target Set module and stock attempts

Target Set's scoped implementation is `c5ab734e10bea91efc5906a34b3334fc89772aae`. The module blob is `a576e2c061d5c5fef9fd1227abf79f092b99db26` and the focused test source blob is `1eb4abfd379fda1c8e3bba337b5951d6e4800666`. The owner manifest records the shared publisher and durable-worker hooks. Focused integration tests and native comparison credit await the matched build and passing runs. [Module](/home/agent/.t3/userdata/worktrees/workspace/t3-58a07c63-48a83a331de3e376/spikes/laravel-rust-queue/src/route_target_set.rs) · [Source manifest](/tmp/route-caddy-4225.I7mw73gg/target-source.json)

- Stock attempt `d3faaea0-f634-4180-a344-070c877a3893` failed at `setup / launch`. The PUT was skipped. Native cleanup and its assertion passed. [Swamp verdict](/tmp/route-caddy-4225.I7mw73gg/target-stock1-native.json)
- Stock attempt `7f22a4ad-53fe-4977-b819-965e8ae46acc` (`wr-rt-stock2`) was cancelled during setup before the PUT. Its `cleanup / down` execution was cancelled and its cleanup assertion skipped. A separate read-only check on `nested-gateway` at 23:02:47 UTC found the exact run directory and scope cgroup absent, systemd `LoadState=not-found`, and zero matching processes or named network namespaces. The fixture is clean by that observation. The native verdict remains cancelled. [Swamp verdict](/tmp/route-caddy-4225.I7mw73gg/target-stock2-native.json) · [Scoped cleanup observation](/tmp/route-caddy-4225.I7mw73gg/target-stock2-cleanup-check.json)

Both attempts stopped in fixture setup. The current Target Set owner retains the single stock retry and candidate proof.
