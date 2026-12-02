# Doctor Inspect R3

Draft for Beast 4225. `POST /api/v1/doctor` is a synchronous public report, outside the 132 durable calls. The reviewed CLI chart owns the operator behavior. R3 follows parent decision `a4936d83c35a1b8e30f0e25df9e026144c63704d`, review blob `ca2cb72c075a59098e73b4536bb7c8ace41a946d` at `spikes/laravel-rust-queue/doctor-inspect-r2-parent-review.md`. R2 is preserved at commit `4d7b33be210c05ec9f98be109af7dac9bdf408e5`, chart blob `f49f194115e33e499e33a3f2d5c533019f857a10`, and brief blob `13e1bd299ed413336d65276b4cf29b4a81663474`. [R3 chart](inspect-r3.mmd) · [R2 chart](inspect.mmd) · [R2 brief](inspect.md) · [Reviewed CLI flow](../../../../docs/cli/doctor/doctor.mmd)

## Public admission and candidate

PHP assigns the request ID, resolves the active WireGuard Node from `REMOTE_ADDR`, and applies `RequireNodeAccess` with `ServingNode::Collection`. Unknown peers and Collection access refusals keep their HTTP 403 responses. The stock request accepts an empty body or a strict JSON object with the supported unique keys. An explicit `node_id` is a positive JSON integer. An explicit `families` array is nonempty and contains distinct known names. Invalid input keeps the HTTP 422 `validation.failed` response. [Route](../../../../apps/gateway/routes/api/doctor.php) · [Request](../../../../apps/gateway/app/Http/Requests/Doctor/RunDoctorRequest.php)

1. `DoctorRunsController::store` uses `findOrFail` on the explicit target. Its directed-access refusal is HTTP 403 with `node_access.required`, the message `Node access is required.`, and `consumer_node` and `serving_node` details containing their IDs and names.
2. `RunDoctorAction::execute` uses `findOrFail` again and repeats the directed check. Its `AuthorizationException` follows the ordinary exception path and renders HTTP 403 with `gateway.unhandled` and empty details. A missing target at either lookup returns HTTP 404 with `http.404`, the message `Resource not found.`, and empty details.
3. The final `whereIn()->orderBy('name')->orderBy('id')->get()` observes the report Node. If the admitted Node is gone by then, return HTTP 200 with a healthy report, an empty `nodes` array and zero summary counts.

Select Rust after the third read, only when an explicit target yields one Linux Node managed for observation and the requested family list is exactly `role`. Use the final Node's fields, including its current name, for the report. The selector off state, the default accessible-Node report, mixed families, multiple Nodes, unsupported observations and the empty report use PHP. [Controller](../../../../apps/gateway/app/Http/Controllers/Api/DoctorRunsController.php) · [Action](../../../../apps/gateway/app/Actions/Doctor/RunDoctorAction.php) · [Eligibility](../../../../apps/gateway/app/Domain/Nodes/ManagedNodeEligibility.php)

## PHP captures the role evidence

Call `NodeAgentLiveness::for` once on the final Node. The stock helper first checks the subscriber timestamp against 30 seconds in the dedicated file cache under `ORBIT_HOME/cache/agent-view`. With a fresh subscriber it reads the Node entry against 15 seconds, then looks up last-seen only if needed. Keep the stock cache miss and failure handling and the UTC `since` timestamp. `unknown`, `offline` and `not-seen` are non-null markers and can accompany usable stored Units. The cached unit list serves a different purpose. [Liveness](../../../../apps/gateway/app/Domain/NodeFacts/NodeAgentLiveness.php) · [Agent-view cache](../../../../apps/gateway/app/Infrastructure/AgentView/CacheAgentStateView.php)

With a non-null agent marker, keep the stock `node_facts` SELECT for Host, Units and Ufw and its Eloquent cast and `mapWithKeys` traversal. This touches all returned rows and can fail before the roles query. Transfer only the relevant stored Units observation. Read the roles from the final Node relationship in one SELECT ordered by ID. Preserve the lifecycle pass's field access and cast order before any service catalog work. A non-active assignment can produce a lifecycle finding even when the agent marker is null. [FactDoctor](../../../../apps/gateway/app/Domain/Doctor/FactDoctor.php) · [Fact model](../../../../apps/gateway/app/Models/NodeFact.php) · [Role model](../../../../apps/gateway/app/Models/NodeRole.php)

Derive services only when the Node is managed for observation, Linux and has a non-null agent marker. Traverse the active roles by ID and call stock `NodeRoleServiceCatalog::forRole` once at each reached role, keeping the returned service order and empty lists. The Gateway role can reach the release layout check. Only a containerized layout reaches ownership resolution, and only the owning Gateway reaches the filesystem inventory. Keep any serving-host setting and active-Gateway fallback lookup attributed to that PHP catalog branch. [Catalog](../../../../apps/gateway/app/Infrastructure/Nodes/NodeRoleServiceCatalog.php) · [Gateway release host](../../../../apps/gateway/app/Domain/GatewayReleases/GatewayReleaseHost.php)

Keep the two fact error stages distinct. The eager cast and mapping of returned fact rows precedes roles. The lazy `ValidatedData::object` check on an array-valued Units observation belongs at the first reached service, after that role's catalog and before a later role's catalog. An integer key at the top level throws `InvalidArgumentException`. Let the stock exception escape through the ordinary HTTP 500 rendering. Preserve a reached catalog failure ahead of that check and skip the check if all reached catalogs produce zero services. A missing row, null or other non-array fact takes the stock `UnexpectedValueException` path inside a service check. An empty fact array passes the object check. A missing or non-array `units` member, or an array without a usable exact match, yields missing evidence at that service. The request keeps evaluating later services and catalogs after ordinary missing evidence. PHP checks the top-level shape at the stock reach point while assembling the single request, so a fatal fact shape keeps its precedence over later catalogs. [Inspection rules](../../../../apps/gateway/app/Domain/Doctor/DoctorFamilyInspection.php) · [Object validation](../../../../apps/gateway/app/Support/ValidatedData.php) · [Exception rendering](../../../../apps/gateway/bootstrap/app.php)

## Private evaluation and public projection

Use the existing `firewall_ingress::serve` transport with peer forwarding, a `0700` owner-only directory and a `0600` Unix socket. Mount the selected evaluator only on the private listener and require trusted `PhpIngress`. PHP derives the peer and request ID on admission and sends them with the final Node context, liveness, copied role rows in ID order, ordered per-role service lists and the relevant Units observation. The private envelope must preserve the order of the PHP array values used for unit iteration, including duplicates. Keep unused facts and cache data out of the envelope. A capture exception ends the PHP request before the private exchange. A malformed private envelope is a typed private error. A rejected, invalid or unavailable private reply follows the selected PHP error path with the ordinary public envelope and request-ID header. [Pinned private listener](../../src/firewall_ingress.rs)

Rust replaces the `FactDoctor` role evaluation with one evaluation of the copied inputs. It makes zero role, database, cache or Gateway layout rereads. Emit all lifecycle findings first in role order. Then visit service lists in role and service order, incrementing `checked` per attempted service, including an attempt with missing evidence. Skip malformed unit entries. The first array entry with exact `systemd` runtime, exact `<service>.service` name and string `state` wins. A string `load` is used as stored. When `load` is absent or unusable, use `not-found` for a `not-found` state and `loaded` otherwise. A matched unit whose state differs from `active` produces `role.services_inactive`. Emit one `role.inspection_failed` for the Node at the first missing or unusable service and continue later checks without adding another copy. Preserve the issue codes, resource IDs and names, expected and observed values, and stock strings and truncation. [Role rules](../../../../apps/gateway/app/Domain/Doctor/FactDoctor.php) · [Issue construction](../../../../apps/gateway/app/Domain/Doctor/DoctorFamilyInspection.php)

Return the checked count and ordered findings for PHP's regular `DoctorIssueData`, family, Node and report projection. Family status precedence is `unverifiable`, `drift`, then `healthy`. PHP retains its aggregate issue counts and public Node liveness. Internal collector metadata stays hidden. Findings return HTTP 200 in `data` with `meta.request_id` and `X-Orbit-Request-Id`. The CLI exits 0 for a healthy report and 1 for an unhealthy report or request failure. [Report DTO](../../../../apps/gateway/app/Data/Doctor/DoctorReportData.php) · [CLI](../../../../apps/cli/app/Commands/Doctor/DoctorCommand.php)

## Source accounting and ordinary comparison

For the explicit managed Linux Node with a non-null marker, stock and selected PHP each perform three target Node SELECTs for Doctor admission and report observation, one facts SELECT and one ordered roles SELECT. The selected path uses the same one PHP liveness observation and reached catalog calls and adds one Gateway-local request and reply. Count peer and access-authority SQL separately. The `doctor` POST still gets a running Activity insert and terminal update. Activity resolves the caller at insert time and its `CommandActivityTargetResolver` looks up the explicit integer `node_id` during finalization. Count those SELECTs under Activity. Created and changed Activity notices use the configured realtime path after the response. Account for notice lookup and delivery separately. [POST Activity](../../../../apps/gateway/app/Http/Middleware/RecordCommandActivity.php) · [Activity target resolver](../../../../apps/gateway/app/Infrastructure/Activity/CommandActivityTargetResolver.php) · [Record notices](../../../../apps/gateway/app/Domain/Broadcasting/RecordEventBroadcaster.php)

Problem collection and recording remain separate through `collect` and `collectDoctor`. The stock Node-family branch can issue `EngineBus::nodeClock`, a JetStream direct KV GET for a managed Node. The selected role request has zero clock calls, signed orders, durable Operations or product Swamp calls. These counts describe the source and proposed boundary. Measurements are withheld. [Collector](../../../../apps/gateway/app/Actions/Doctor/RunDoctorAction.php) · [Clock read](../../../../apps/gateway/app/Infrastructure/Engine/EngineBus.php)

Propose one ordinary `orbit doctor --node=ID --family=role --json` per leg through the normal WireGuard Gateway as the same authorized peer. Use equivalent already-observed state for one explicit managed Linux non-Gateway Node with a non-null agent marker and role assignments without a Gateway role. Give the fixture lifecycle and active roles, matched services and missing-unit evidence so the pair can compare the ordered findings, service-attempt count, liveness and summary. Compare public status and request ID, CLI exit and report, the Activity and configured notices, and facts and Problem state before and after. Attribute the Doctor SELECTs and candidate exchange independently from authorization, Activity and fixture setup. Record zero selected clock reads and durable effects. The comparison remains proposed.

R3 renders 22 numbered panels. The ordinary selected path visits 17 distinct panels through the public response, plus the conditional Activity-notice panel. The catalog panel can repeat per active role. R2's seven-panel selected path omitted several retained steps. The historical panel audit records 130 durable kinds and no matching Doctor kind in blob `1f1c9142e9bc082c3a30aab7e215c5a46504ccaa`. The driver's later handoff records 132 durable calls in blob `113657651a40f05a70c3d7ec92c656ff14f34014` at the pinned parent decision. [Historical public audit](../../swamp/evidence/panel-family-audit-4225.json)

## Exact source pins

The PHP, CLI, SDK and documentation pins below resolve at stock `1cb521c36259c51b1402d4e42b0bc3e070b19b23`. The PHP, CLI and SDK entries also match the Metrics PHP source `12e31ef8ce39ace868fe9f44cd52f7fceba54c3a`. The private listener pin resolves at `14c3cb29ca0b9101d8733bc1a7384fc4470b145e`.

| Blob | Path |
| --- | --- |
| `e5654473abe534e4fc2dfd8b4ca26c8c6f816b73` | `apps/gateway/routes/api/doctor.php` |
| `f038c207e2d13e502c5bf95e9079c335fdb9fbf7` | `apps/gateway/app/Http/Controllers/Api/DoctorRunsController.php` |
| `4839be1f70990a49161eaf5434c2099715e08ee8` | `apps/gateway/app/Http/Requests/Doctor/RunDoctorRequest.php` |
| `ba0b4e71291db15a393abf00e1f928d15fc30e26` | `apps/gateway/app/Actions/Doctor/RunDoctorAction.php` |
| `fc653e97dceab9e0c17633a48059376caa4daf67` | `apps/gateway/app/Domain/Doctor/FactDoctor.php` |
| `4e849f2899813252f437c66d8e0c0811688f652c` | `apps/gateway/app/Domain/Doctor/DoctorFamilyInspection.php` |
| `bf67ef5c716da889f62f5af0b81fbbeea461fb6a` | `apps/gateway/app/Domain/NodeFacts/NodeAgentLiveness.php` |
| `a707fb2aa6dcd7584af7167d65fe3ffb7a0348b9` | `apps/gateway/app/Infrastructure/Nodes/NodeRoleServiceCatalog.php` |
| `345295e6898e40e18369cfff328661bf38467d26` | `apps/cli/app/Commands/Doctor/DoctorCommand.php` |
| `0c312d176e385fd77a0c4665955d34b508d2e667` | `docs/cli/doctor/doctor.mmd` |
| `7c331e2ab4958ee99e568ed39e0387f6a7e83551` | `docs/cli/doctor/doctor.mdx` |
| `70cc26c679e0ef063e0936535f7cb945b1db02c8` | `docs/reference/node-agent.md` |
| `7531b1a76b6f79876850ab65388ffc024ffb9a8b` | `apps/gateway/app/Infrastructure/AgentView/CacheAgentStateView.php` |
| `245515f0ffb20d73d27e6b381e34c2ba0eb08265` | `apps/gateway/app/Providers/Domains/AgentViewServiceProvider.php` |
| `309da8ac832dd49ecffbe20a2b0342b8697dda61` | `apps/gateway/app/Domain/Nodes/ManagedNodeEligibility.php` |
| `6cd468337bb499db17be4400a73567a383f418ac` | `apps/gateway/app/Domain/GatewayReleases/GatewayReleaseHost.php` |
| `d38b5688f38f5336e7422318fdf04d5ff71232c1` | `apps/gateway/app/Infrastructure/GatewayReleases/FilesystemGatewayReleaseObserver.php` |
| `2c077c2fd18040db86874384ef4cbd19ea2471df` | `apps/gateway/app/Infrastructure/Engine/EngineBus.php` |
| `1a08007d0cc138fe37765ea690b4d4cf57370555` | `apps/gateway/app/Providers/Domains/EngineServiceProvider.php` |
| `a964990a1bb2484b259c55bb081fd94a8c64020a` | `apps/gateway/app/Http/Middleware/RecordCommandActivity.php` |
| `a62ea5ce1f08493062127134ac98b05975004170` | `apps/gateway/app/Http/Authorization/ServingNodeResolver.php` |
| `080f33a1c44ac6a786a41fece5987b3f4ca163b2` | `apps/gateway/app/Domain/Nodes/NodeAccessAuthorizer.php` |
| `65010d7e45a909b77f404a720524c1b7ee96fee1` | `apps/gateway/app/Domain/AgentView/AgentStateView.php` |
| `29ea426c790328728e93dbab5a8d06c76861fce9` | `apps/gateway/app/Domain/GatewayReleases/GatewayReleaseLayout.php` |
| `e13b1d8dd8393c4bfd3e355393ba409ef8dcef5c` | `apps/gateway/app/Models/NodeFact.php` |
| `6255bafe4fd45d384eff43477606a94d82a9dd81` | `apps/gateway/app/Support/ValidatedData.php` |
| `09b32cfdfeb7c9157b681758a75b7f1654c3e274` | `apps/gateway/app/Data/Doctor/DoctorIssueData.php` |
| `60f2c7e57ac357c13626813f07e9cd9f4b00e54f` | `apps/gateway/app/Data/Doctor/DoctorFamilyReportData.php` |
| `3de1a0d81563e8521533e71aa4703464941dbfad` | `apps/gateway/app/Data/Doctor/DoctorNodeReportData.php` |
| `9c9df715f49aa27b8106676930f7a974671e5949` | `apps/gateway/app/Data/Doctor/DoctorReportData.php` |
| `26b2ab3fa17e4b8eb8847e7d823588d375d568ec` | `apps/gateway/app/Http/Middleware/EnsureRequestId.php` |
| `82983984f965e270b68c8c6c309e397739b26ffd` | `apps/gateway/app/Domain/Activity/ActivityBroadcastObserver.php` |
| `a50b7631a54074fc6e5dbf17bbc3acf7ece0de42` | `apps/gateway/app/Http/Middleware/RequireActiveWireGuardPeer.php` |
| `373804d2c929db6ab5d784bf02a4fc04a3d10d30` | `apps/gateway/app/Http/Middleware/RequireNodeAccess.php` |
| `118a894df5aa766712fa944b0189161238504ecf` | `apps/gateway/app/Http/Middleware/NormalizeErrorDetails.php` |
| `f399acde8b2289ffea390084a57ee4f38e786215` | `apps/gateway/app/Http/Requests/TopLevelJsonObjectInspector.php` |
| `1c82c37d3098eb05d6e69e869eb8447abee832f5` | `apps/gateway/app/Http/Responses/ApiErrorResponse.php` |
| `083217288edfdbe0b2534011a99c7f60a623d325` | `apps/gateway/app/Infrastructure/Logging/GatewayExceptionStatus.php` |
| `bd2561ec48e1ba3d1a9f3804a1aaf0bbf51ad01d` | `apps/gateway/app/Infrastructure/Activity/CommandActivityTargetResolver.php` |
| `a65f0ccf5d705bd942c462b9465b5f48ee4f8eae` | `apps/gateway/app/Domain/Activity/ActivityBroadcaster.php` |
| `71101e429e7edcc9edb3a8a9b8b4c49d2563be12` | `apps/gateway/app/Domain/Broadcasting/RecordEventBroadcaster.php` |
| `7423be594b851f0af52e552dfaebc988ce12eb36` | `apps/gateway/app/Domain/Broadcasting/RealtimeConnection.php` |
| `3cf863d30355308f60ddddeace5edfcc21b486cc` | `apps/gateway/app/Domain/Doctor/RoleDoctorIssueCode.php` |
| `f8c86c6fa596a06b00e3a1a5b48ba5702102260d` | `apps/gateway/app/Domain/Doctor/DoctorIssueCodeCatalog.php` |
| `812082831ed4231967f3d3522fb18ce01c84c71d` | `apps/gateway/app/Domain/Gateway/GatewayServingHost.php` |
| `778adf1650c40438838830b54b6c0086acc92d66` | `apps/gateway/app/Models/Node.php` |
| `5fdccb8de365d7f8ecf32c1c03cbf1143f8dc4e7` | `apps/gateway/app/Models/NodeRole.php` |
| `008e7d7fe6c0f79ddb627e1aa06ebbb79f994629` | `apps/gateway/app/Data/Nodes/NodeAgentData.php` |
| `d5c5c368689132b9dc2e5c1bfd6baeebedf12bde` | `apps/gateway/bootstrap/app.php` |
| `0818c7495fbde4cc79046b4f08dcff9721c604af` | `packages/php-sdk/src/Requests/Doctor/RunDoctorRequest.php` |
| `e87c002c0ce6380d4b28c4e4a42d026c527fc3af` | `packages/php-sdk/src/Responses/Doctor/DoctorReportResponse.php` |
| `9429f34d0c931f64429a3cb199e34c2640e7aab9` | `packages/php-sdk/src/Responses/Doctor/DoctorNodeResponse.php` |
| `daaf42ac97d971d172cbfdba54fe2ca162e5d985` | `spikes/laravel-rust-queue/src/firewall_ingress.rs` |
