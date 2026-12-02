# Manual Node Caddy build

Wave 4 exercised both owners on one serving Node with a changed regular Caddyfile. The agent reports `config.caddy_staged_publication` and uses `replace: always` for the manual build. The fixture measured the same published version and trusted HTTPS response on both legs. [Paired evidence](../swamp/route/caddy_converge/evidence/wave4cc03.json)

Draft for parent review on Beast, Orbit project 78, Instance `gateway-rust-spike` (4225). The [proposed raw chart](caddy-converge.mmd) follows one operator rebuilding a serving Node with a changed, regular Caddyfile. The design keeps the Gateway Artisan entry and the public Operation read. It moves admission and execution for a selected manual build to the Rust Gateway. The parent owns the whole-Node plan, revision guard, candidate publication and reload contract. All runtime checks, including the happy path below, await execution.

## Entry and stock worker

| Boundary | PHP at `0517c52bf0120bfbaa7bc8259ae76aa00abf86a4` |
| --- | --- |
| Caller | On the Gateway, `php artisan orbit:caddy-build NODE` looks up the Node **by name**. The public Route controller has list, create, show, update, set/clear target and destroy. It has no Caddy build action. There is no public build POST, HTTP 202, Orbit CLI build command or MCP build tool. Selecting the Route HTTP family alone cannot intercept Artisan. |
| Read-only forms | `--dry-run` writes the render verbatim. With `--diff` it issues `caddy.read-live`, emits per-site differences and the version/site count. Render problems exit 1. Diff alone, unknown Node and a failed live read each exit 1. Neither preview admits a build. |
| Admission | `CaddyBuildCommand::build` calls `NativeCaddyPublicationInput::forNode` as a preflight. It discards that render. `StartOperationAction::execute('route.caddy_converge', 'node_route_projection', node.id, node.id, ['reason' => 'Manual Caddy build'], 'console', null)` creates a versioned queued Operation. This call supplies no target lock key. The kind is outside the Route publication-hold lists. A host-level guard and the historical two-build admission expectation are separate concerns. |
| Acceptance | After commit, `SwampDispatch` queues `StartAdmittedSwampRun`. Artisan prints `Caddy publication submitted for Node [NAME]. Operation [ID].` and exits 0. Read `GET /api/v1/operations/{id}` through the usual authorized PHP Operation controller. Submission and terminal projection have separate timestamps. |
| Start | The kind has a direct workflow declaration and no PHP engine binding. The start worker builds `DirectOperation::workflowInputs` from the saved Node and the **then-current** catalog. It submits one `workflow.run` for `operation-route-caddy` with `runtimeTags.orbit_start_key=operation:ID` and binds the returned run ID. The workflow consumes one captured intent. The command's preflight version can differ from this capture. |
| Publication | Job `publication` verifies the input, SSH-execs `true`, stages stdin in `/etc/caddy/.orbit-candidate-<run.id>` as `root:caddy 0640`, validates it as `caddy` and renames it with `mv -Tf` in the same SSH call, then SSH-execs `systemctl reload caddy`. The cfgmgmt file check reads the live file **after** reload. A local assert requires `status == "compliant"`. An unchanged render still passes through reload. |
| Terminal | Root-run end dispatches `ProjectEndedNativeRun` for prompt reconciliation, with scheduled reconciliation as retry. The native selector is job `publication`, step `Check the publication`, capturing `caddy` from `Read the input`. `NativeCaddyPublicationProjection::apply` requires this step to have succeeded and a lowercase 32-hex version, then projects `{"ready":true,"result":"published","version":"…"}`. A malformed success raises `operation.invalid_result`. A failed run has no published version. |

## Interfaces the parent owns

| Interface | Inputs and outputs |
| --- | --- |
| Whole-Node render | `CaddyPublicationPlan::forNode(Node)` returns `node_id, user, agent_sha256` plus either `caddy:{content,version,listen_addresses,unserved}` or `error_code:caddy.render_failed, stage:render`. `NodeCaddyfileRenderer::render` includes ordered core and contributed site sources and checks conflicting addresses. The managed first line is `# Managed by Orbit: Node Caddy build`. Version is the first 32 lowercase hex characters of SHA-256 of the exact bytes, including newlines. The guard and end check use full 64-hex digests. |
| Stock dispatch envelope | `forOperation(Operation)` wraps `forNode` under `intent.caddy_publication` via the projection. Its fields are `node_id,user,caddy,control_node_id,host_keys,connection`. The control Node is 209. Connection holds `nodeHost,nodePort,nodeUser,nodeIdentityFile,become:true`. The workflow also requires `kind,node_id,operation_id,execution_secrets:{}`. No `agent_sha256` or key contents travel in this envelope. Stock preflight can refuse `caddy.render_failed`, `swamp.ssh_target_unavailable`, `swamp.ssh_identity_unavailable` or `caddy.connection_unavailable`. Pending host-key enrollment can yield null pins from PHP while the standalone workflow requires a nonempty array. Keep that discrepancy open. |
| Guard read | Signed `file.read {"path":"/etc/caddy/Caddyfile"}` returns an `output` with `state:absent` or `state:present,type,uid,gid,mode` and a whole `sha256` for a regular file. Record the observed digest as `from_sha256`. Under the write lock the live file must still match it or already contain the wanted bytes. An absent guard permits absence or wanted bytes. An existing symlink is a distinct state. Reviewed replacement must preserve its referent and the old link until candidate validation succeeds. |
| Shared write | The existing PHP constructor is `RouteHostSteps::caddy(string $content, ?string $from): array`. It sets `lock=/etc/caddy/.orbit-publish.lock`, `recovery_dir=/var/lib/orbit/executor/config-recovery/caddy`, one file at `/etc/caddy/Caddyfile` with `owner:{user:root,group:caddy,mode:"0640"}`, optional `from_sha256`, `validators:[{kind:caddy,config:/etc/caddy/Caddyfile,user:caddy}]` and `units:[{unit:caddy.service,load:reload}]`. The Gateway converts `content.blob.content` into `content.blob.sha256` via the Node-scoped content store. A fenced `config.apply` answers `applied` with a change count or a failure receipt. |
| End check | A second signed `file.read` after reload must match regular file, full digest, uid 0, caddy gid and mode `0640`. The ordinary packaged account has primary group `caddy`. An independent `account.read {"user":"caddy"}` supplies its group name and gid, which `file.read` reports numerically. The case requires this arrangement. An installation with a different primary group needs the named group's gid from the shared interface before this comparison generalizes. |

**Parent decision on publication semantics.** Current `config.apply` installs the live file, reads back bytes and ownership, validates at the live path and then loads the unit. It restores the prior state on validation failure. On a load failure it also attempts to reload the prior configuration in reached units. PR #3461 requires staging and validating before any live replacement, removing an invalid candidate, keeping the validated bytes after a reload failure, and detecting drift after reload. The executor's internal read-back precedes both validate and reload. The parent needs to specify the shared primitive semantics, capability selection and failure-to-step mapping before enabling the proposed worker. The chart budgets one configuration order for that interface. No Caddy-specific executor action or feature name is assumed.

## Operational changes and counts

The candidate forwards the real console invocation through a private handler, stores `state.engine.owner=rust` with the run and steps, then publishes the start after commit. It keeps both stock capture points. The existing PHP durable consumer delivers the start, deadlines and receipts to that owner, including after a routing rollback. Rust correlates the authenticated Node, Operation and step, records the receipt and returns 204 before the consumer acknowledges. A reconciliation nudge or redelivery uses the bound worker. PHP continues to serve the Operation read. This is a proposed console routing hook and worker for this kind.

| Count on one changed regular file, no retries | Stock PHP | Proposed Rust |
| --- | --- | --- |
| Node-facing dispatches | **5**. Four `@swamp/ssh.exec` calls for connection, stage, validate + rename, reload. One `@swamp/cfgmgmt/file.check` call. | **4**. One guard `file.read`, one `account.read`, one shared configuration apply and one post-reload `file.read`. The first chart arrow to the Node represents two independent orders. |
| Work behind the rows | Seven workflow steps total. Input verification and the terminal assertion run on Swamp. Validate and rename are already a single remote invocation. | Three outbound chart arrows to the Node. Read, apply and post-check are serial phases. Guard and identity reads can overlap. Apply groups stage, validate, rename and reload behind the proposed contract. Three `output` receipts and one `applied` receipt return. |
| Other traffic | Queue admission, one workflow start, history/terminal reads and public polls. The cfgmgmt invocation count does not establish how many SSH commands its transport issues. | Control-plane start, content upload and any executor blob fetch, durable deliveries, acknowledgments, deadlines and public polls. Count their actual messages and any redeliveries separately. |

The five and four are source and design counts at the Node-dispatch boundary. Actual wire calls, reload count and elapsed time are unmeasured. The config worker introduces a stale-revision refusal (`owned_revision_conflict`); the stock manual workflow has no comparable live-digest guard. A whole-file digest guards concurrent file changes after the read. It does not serialize catalog snapshots between competing builds. The reviewed two-build case remains open.

## One proposed native Swamp case

Use the historical **Publish** case once per owner, in a disposable nested Swamp under its own identity. Restore the same fixture before each leg. This keeps Node ID, hostname, private CA, Caddy account and committed catalog identical, so the complete expected file and version can be compared byte for byte.

1. **Arrange and gate.** Provide a serving Caddy Node, its pinned control SSH path and a private hostname with a valid certificate. For the candidate, require the parent publication contract and a fresh executor capability report. Configure a managed proxy Route pointing at fixture backend A. From a separate private client require verified HTTPS 200 and body A. Change only the disposable catalog target to healthy backend B, without publishing it. Use the stock dry run to capture the desired bytes and full digest. Require that the regular live file has a different digest and still serves A. Freeze the fixture catalog through the build.
2. **Submit and time.** Use native `@swamp/ssh` to invoke the Gateway Artisan command once. Capture stdout and its exit code. On one observer clock record acceptance when the line with the ID is received, or at command return if output is buffered. Use the same boundary for both legs. Begin a bounded authorized Operation poll with the same cadence and timeout. Record every timestamp and response. Compute milliseconds from acceptance to first observed terminal response, including queue wait after acceptance and polling delay. Retain the last nonterminal time if seen and the separate command-start time.
3. **Assert effects on both owners.** Require exit 0, matching Node/Operation identity, terminal `succeeded`, `ready=true`, `result=published` and `version=expected_sha256[0:32]`. Use a native file check and independent digest/stat read on the Node for exact bytes, regular type, root:caddy and 0640. From the same client, perform a trusted HTTPS GET using normal DNS, require HTTP 200 without redirects and exact body B. Observe the actual service reload on the Node, correlated to the build. A TLS handshake alone cannot distinguish the two backends.
4. **Account and clean up.** Retain outer run/job/step IDs, expressions and outputs, PHP and Rust/agent/workflow pins, Operation IDs, selected handlers and worker owners. For stock retain child run history, the four SSH invocations and the cfgmgmt transport calls. For Rust retain each unique signed step, every delivery attempt, receipt, blob transfer and the terminal public read. Record proof-only probes and polls separately. A final job on either outcome tears down the owned fixture and verifies removal. Preserve failed native history. No runtime evidence or timing is attached to this design.

## Chart validation

In a scratch export of the PHP reference, the Route index placed the existing reviewed source and the draft as a same-kind subchart. `bin/docs-flows` generated both entries and `bin/check-flows` reported “all flows ok” (three existing kinds pending). The pinned `docs/flow.js` rendered three lanes and 13 rows for each chart. Opening each draft row displayed its corresponding title and detail bullets, 13 of 13. These results cover chart format and rendering only.

## Review history and pins

The clean Conn worktree on branch `t3/7c03cd3a` began at `528b2f6274d897b2e0dad98db5cf705a35e89e0c`. Its merge base with the requested PHP reference is the reference itself, `0517c52bf0120bfbaa7bc8259ae76aa00abf86a4`. Two intervening route.create review commits are ancestors of this draft. Their raw chart and review at the worktree base have blobs `050aa7a140d8d106f47dc02a3839c4bda197edfb` and `522df856c3f20fce89f4d6091faca19cde493deb`.

| Existing chart history | Commit | Raw chart blob |
| --- | --- | --- |
| Initial draft | `a007f44997208a18ce347a3e0a2b95202efd62c1` | `55fb78ebc8566a0db3bf7d7b4096c90009817b6d` |
| Draft, #2592 | `405924758b665c4e18b6f032ef4f021ade819f13` | `f17c43528a34ab3a3797ef627406b1c0d97c6ddc` |
| Reviewed, #2645 | `7ef9752ade1025fbfc086c32b73be17d6005b666` | `73690657d05834769ec6d4bc66729f2902083287` |
| Reviewed, #3461 and PHP reference | `4220ecb7f1cbd7c1c7ddc80bac8c66df5e10885e` | `3c174bcf09be434036a1c92f73fa52f48ed8681e` |

The [existing chart](../../../docs/cli/route/caddy-converge.mmd) is the same reviewed blob at the PHP reference and worktree base. There is no separate Caddy-converge engine chart. The #2645 case map was `swamp/proof/route/caddy-converge.cases.md`, blob `c85e99b56d4bf87b67313f8ae1d73ae11952273f`. Commit `d27e9b7e34a394f776f49e8c57173ab21134a56e` removed that file. #3461 superseded the old invalid-candidate disk expectation. The single proposed Publish case leaves the historical symlink, unchanged, validation/reload/end-check failures, unreachable/unknown Node, render/SSH refusals, unserved Node, preview/diff, concurrent builds, cancellation/interruption/timeout and failure result cases unexecuted. In particular `unserved` is captured but does not gate the manual workflow.

The following source blobs match at the PHP reference and the Conn worktree base.

| Source | Git blob |
| --- | --- |
| [apps/gateway/app/Console/Commands/CaddyBuildCommand.php](../../../apps/gateway/app/Console/Commands/CaddyBuildCommand.php) | `800554213472f7466a203b35704fe05ade8682f8` |
| [apps/gateway/routes/api/route.php](../../../apps/gateway/routes/api/route.php) | `4cbc6961fec6567cf41c8776f37ad475bd168046` |
| [apps/gateway/app/Http/Controllers/Api/RoutesController.php](../../../apps/gateway/app/Http/Controllers/Api/RoutesController.php) | `3c2accd18fb48a03b1ee5ba417eba0e0c708f262` |
| [apps/gateway/app/Actions/Operations/StartOperationAction.php](../../../apps/gateway/app/Actions/Operations/StartOperationAction.php) | `73aa746b9211fd84094b6bd7ec30e925358f3ecf` |
| [apps/gateway/app/Domain/Routes/direct-operations.php](../../../apps/gateway/app/Domain/Routes/direct-operations.php) | `58372a241269573846617127021ebb64dec67bbd` |
| [apps/gateway/app/Domain/Routes/NativeCaddyPublicationInput.php](../../../apps/gateway/app/Domain/Routes/NativeCaddyPublicationInput.php) | `11cf70428049896fabc7a360799fcaa7d1dea676` |
| [apps/gateway/app/Domain/Routes/CaddyPublicationPlan.php](../../../apps/gateway/app/Domain/Routes/CaddyPublicationPlan.php) | `6242cac5924dfc147fee849c33e9f7ffaedb8423` |
| [apps/gateway/app/Infrastructure/Caddy/Build/NodeCaddyfileRenderer.php](../../../apps/gateway/app/Infrastructure/Caddy/Build/NodeCaddyfileRenderer.php) | `368225295e95cfbb33a63637755a95ee8e4cd02f` |
| [apps/gateway/app/Jobs/Operations/StartAdmittedSwampRun.php](../../../apps/gateway/app/Jobs/Operations/StartAdmittedSwampRun.php) | `b41a3811ddf5cd9c01969cb1e8820dcb8e02c3bb` |
| [apps/gateway/app/Infrastructure/Swamp/StartSwampRun.php](../../../apps/gateway/app/Infrastructure/Swamp/StartSwampRun.php) | `9fbc68c5c955a55b9c5aea57b334f8657096f29b` |
| [swamp/workflows/workflow-operation-route-caddy.yaml](../../../swamp/workflows/workflow-operation-route-caddy.yaml) | `9d07c9d57c37109dea896398aecacf67c819eff7` |
| [swamp/extensions/behaviors/operations/routes/caddy-input.ts](../../../swamp/extensions/behaviors/operations/routes/caddy-input.ts) | `919e48317a672ccafc2692c588b79f6011ab8f57` |
| [apps/gateway/app/Domain/Routes/NativeCaddyPublicationProjection.php](../../../apps/gateway/app/Domain/Routes/NativeCaddyPublicationProjection.php) | `3c15e262989c6b7bfc7d3843f170f8e1173b8440` |
| [apps/gateway/app/Domain/Routes/RouteHostSteps.php](../../../apps/gateway/app/Domain/Routes/RouteHostSteps.php) | `0eb60da54d5d1e770889757bddeed4f6258629b4` |
| [apps/gateway/app/Domain/Engine/EngineContent.php](../../../apps/gateway/app/Domain/Engine/EngineContent.php) | `b4274a5bcc5e2cc08292fca7b71a1685f6b75e4e` |
| [apps/gateway/app/Infrastructure/Engine/RustEngineWorker.php](../../../apps/gateway/app/Infrastructure/Engine/RustEngineWorker.php) | `140e7ae18bd902611b06e30bbb26bbead64d2c64` |
| [apps/agent/crates/executor-core/src/action.rs](../../../apps/agent/crates/executor-core/src/action.rs) | `aec3d59b7150ed5d7ed63412c2cccde20aa4f755` |
| [apps/agent/crates/host/src/config.rs](../../../apps/agent/crates/host/src/config.rs) | `28d74ff34525f165050806d42949d311b7a4dc2a` |
| [apps/agent/crates/host/src/read.rs](../../../apps/agent/crates/host/src/read.rs) | `cb2e16fb5c9a5c21c2016e97bbdac964cbad16d8` |
| [apps/agent/crates/host/src/account.rs](../../../apps/agent/crates/host/src/account.rs) | `1ae10a319b3a5c65d68a36c1280b8083f3356657` |
| [docs/flow.js](../../../docs/flow.js) | `aba4257e38b09c1762fc8e9864c60f5c0c38d635` |
| [bin/check-flows](../../../bin/check-flows) | `b46cd8493bfa5919033d54d122f593f0e773e65f` |
