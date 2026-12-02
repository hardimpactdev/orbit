# Public route inventory on Instance 4225

The panel audit matches 17 named routes across Agent, CI, Copy, Doctor, Extension, GitHub and Observation. A route name in that audit establishes registered surface coverage. Caller authority and the handler decide whether it represents operator intent. The current stock PHP source for the table is worktree base `1cb521c36259c51b1402d4e42b0bc3e070b19b23`, branch `t3/cd0f3ba3`. Conn reports Codex `gpt-6.2-sol` with high reasoning effort. Git and `/etc/orbit/instance` confirm the worktree and Instance 4225. Scratch uses the disk-backed filesystem under `/home/agent`.

## Route map

All paths are relative to `/api/v1`. Laravel also registers HEAD for the GET routes. **Gateway** means an active WireGuard peer with access to the serving Gateway. **Collection** uses the active peer's available access and filters the selected Nodes as described below. An HTTP `202` in the Copy family refers to a pre-existing turn. Source route files, handlers and middleware are pinned below.

| Route name | Method and path | Authority | PHP behavior and disposition | Durable ownership or shared runtime |
| --- | --- | --- | --- | --- |
| `agent:facts` | `POST /agent/facts` | Managed, eligible Node's active peer and matching Node agent bearer | Internal synchronous ingestion. Accepts one typed observation and returns `204` even for an unchanged sample. Agent reporting stays with the observer. | Supplies stored facts to Doctor, CI and other readers. `node.base_inventory` uses related inventory state, and `node.agent_rekey` owns secret rotation. |
| `agent:watch` | `GET /agent/watch` | Same as facts | Internal read of the caller's own watch list, including role services and eligible task workspace records. | Shares the observer and Task workspace projection. |
| `ci:runners` | `GET /ci/runners` | Gateway | Distinct synchronous web/API read. Aggregates stored Nodes, facts and copy occupancy with Prometheus and GitHub read models. | Reuses Proof's places calculation and existing GitHub/metrics data sources. Proof admission and Task CI settlement have separate contracts. |
| `copy:whoami` | `GET /copy/whoami` | Task copy bearer and active peer matching its runtime Node | Internal read of the copy's Instance, Project and group IDs derived from the key. | Task workspace identity. |
| `copy:pull-request` | `POST /copy/pull-request` | Same copy authority, Tasks enabled, open group, bound running reviewer turn and eligible checked candidate, no held Project publish | Internal synchronous write of PR text on the existing check. Returns its check ID and existing turn Operation ID. | `tasks.copy_turn` owns the reviewer turn, `tasks.check` owns candidate evidence, and `tasks.publish` subsequently consumes the text. |
| `copy:handoff` | `POST /copy/handoff` | Same as PR text | Internal synchronous write of the review verdict and finding categories on the same check. Last post in the same turn counts. The review row is projected when the turn ends. | `tasks.copy_turn` owns the returned ID and consumes the receipt. `tasks.check` owns the check evidence. |
| `doctor` | `POST /doctor` | Collection. A supplied Node ID is checked explicitly against the caller's directed access. | Distinct synchronous diagnosis from stored facts and desired state, covering all accessible Nodes by default. Existing chart ID is `doctor.inspect`. | Reuses the reviewed Doctor chart and Node fact producer. The scheduled Problems writer shares comparison logic. |
| `extension:disable` | `POST /extensions/{extension}/disable` | Gateway | Distinct synchronous switch write. Refuses an enabled dependent, removes the switch and then calls teardown. | Related extension-specific teardown kinds own their own resource effects. |
| `extension:enable` | `POST /extensions/{extension}/enable` | Gateway | Distinct synchronous switch write. Requires enabled dependencies and a successful provider hook before storing enabled. | Related extension-specific setup kinds own their own resource effects. |
| `extension:list` | `GET /extensions` | Gateway | Distinct synchronous read of all registered slugs and stored switch values. | Shares the switch catalog with Enable and Disable. |
| `github:app:destroy` | `DELETE /github/app` | Gateway | Distinct synchronous deletion of Gateway-held App state. Returns App metadata with the external deletion URL for the owner. | Local credential custody shared with other App routes. |
| `github:app:install` | `POST /github/app/install` | Gateway. Browser register and callback have the same authority and bound pending state. | Distinct synchronous start of the browser workflow. Stores a pending registration or returns the registered App's install URL and observed accounts. | Browser callbacks belong to this flow. The CLI uses Show first. The operator runs Sync separately after browser installation. |
| `github:app:show` | `GET /github/app` | Gateway | Distinct synchronous read of redacted registered/pending state and stored installation observations. | Uses the same projection as Sync. |
| `github:app:sync` | `POST /github/app/sync` | Gateway | Distinct synchronous GitHub installation read and observation write. Missing App and failed provider reads have separate responses. | Installation observations are shared with Show and Install. Task and Project GitHub Operations are separate. |
| `github:token` | `GET /github/token` | Development container GitHub bearer and active peer matching its runtime Node, per-runtime rate limit | Internal credential refresh through the Node forwarder. Returns one narrowly scoped short-lived token with `no-store`. | Shares App custody. Operation-bound minting uses a separate path and participant/run/purpose binding. |
| `observation:health` | `POST /observation/maintenance/health` | Gateway plus configured dependency-detection Services Node | Internal collection. With Tasks enabled, records active-Gateway Process findings plus Gateway logs and signals. Otherwise answers `disabled`. | Shares Doctor evaluation and collector code. |
| `observation:plan` | `POST /observation/collections/{collection}/plan` | Same Services Node authority, UUID route constraint | Internal collection. With Tasks enabled, records fleet Doctor findings and collection timing plus Gateway logs and signals. The UUID is a route constraint. The implementation uses it neither as a target selector nor as a replay key. Both Observation routes reject extra request fields. | Same collector. `project.observe` runs a separate Project dependency workflow. |

Of the 17 routes, nine are distinct operator contracts and eight are service endpoints or lifecycle callbacks. None admits a new durable Operation in the pinned PHP source. Chart IDs in this directory identify migration drafts. They do not add entries to the durable registry.

## Exact reuse pins

- **Copy callbacks.** Reuse the `tasks.copy_turn` pair at `2d2209d2cafc3f9e76b0b7f84181275c9f04b499`, chart blob `2bc4141ffd260f4472829159f5a13f73d2451d5c`, under `spikes/laravel-rust-queue/conn-project-tasks-design/tasks/copy-turn.mmd`. The current first slice is implementer-only. Any reviewer slice must carry both PHP callback writes and their ownership by the original turn. Reuse `tasks.check` at `b61491da849ba8e1a33a4e854c87f98165f9fc52`, chart `715e40916a9eb610126c49c35baeb0bbe4cb0d77`, for checked-candidate authority, and `tasks.publish` at `cad6028b9d404e5dfd571daaadc9317d8c162216`, chart `a7b4562af4c004425b09ba19637fa762bc41c376`, for using the text when publishing. The exact owner index is `1dd9198cba608ea3da8c2832563b000d3b29a649`. No additional Copy-owned writer is needed.
- **Agent and Doctor.** Keep facts and watch on their existing observer ingress. Use the reviewed `docs/cli/doctor/doctor.mmd` as the behavioral source for the migration draft. `docs/reference/node-agent.md` is blob `70cc26c679e0ef063e0936535f7cb945b1db02c8`. Rekey and base inventory remain with the Node charts `docs/cli/node/agent-rekey.mmd` (`21028ec6a414609180e03b31ae834a0be9e5d1fc`) and `docs/cli/node/base-inventory.mmd` (`e724f7cbf9f4f3e0df1ea744dc66271aa6f36ed5`).
- **Observation.** Reuse `RunDoctorAction` at blob `ba0b4e71291db15a393abf00e1f928d15fc30e26` for the shared comparison and writer boundary. The five-minute Gateway scheduler calls `scheduled()` directly. It shares `collectDoctor` and omits the request-only log and signal collection. The shared writer `ProblemCollector.php` is blob `3ab757e3ef98767ec8cf909e436a3c160fcb3e80`. The distinct `project.observe` design remains pinned at `def095dcca9e66a5c734a71ebe93682ff1206e9e`, chart `9a9ddc3ca36614503b20251cb9afe34c2ce4c3b3`.
- **Container GitHub token.** Keep the container-key issuer and rate limit at the Instance boundary. `docs/reference/development-containers.md` is blob `693ca5f88f6c778ce1971b69bb540d06bbabb3c2`. Operation-bound mint at `POST /direct-operations/{operation}/github-token` stays with each declaring kind and GitHub issuer. The Services Project dependency token has its own Project scope.
- **Inventory provenance.** The audit blob is `1f1c9142e9bc082c3a30aab7e215c5a46504ccaa` and records panel source `2fdece380f431f9a2018857dd5a3c6695593e2d8` and spike source `3b5fde0ecd0ab6326e0f9ba877071c352e892931`. Relevant controllers, actions, requests and route declarations match the spike source. The checked-in route code owns the table. The audit's generated MCP manifest is historical evidence. The checked-in OpenAPI generator labels Agent facts/watch, Copy, Observation and container token as internal at blob `d91da192a384ae3fd76684645b3f0f55fc4b1e5c`. The stock Operation kind registry is blob `8a373e342e272c7895f205362898e1df7d48ac7d`.

## Draft chart pairs

The briefs specify the first candidate scope and one ordinary paired comparison each. These commits leave the shared migration handoff and panel untouched.

| Contract | Latest pair commit | Chart blob | Brief blob |
| --- | --- | --- | --- |
| Extension List · [chart](extension/list.mmd) · [brief](extension/list.md) | `98472c851ea0c8d272b914fea32cb0a95ec3128e` | `421ad1ec8bd948a8612b21888b954369f3aa4577` | `e00e91dcf7ed690c3268fda6fb2e529d04ccc15d` |
| Doctor inspection · [chart](doctor/inspect.mmd) · [brief](doctor/inspect.md) | `b168e724d2b8def3063b6bdb57d7f8995dc38722` | `70587819b27898a528505473aab28bbab9e1d2fe` | `f1769e5689ba6151a78ba8f4000e562f8f466c5c` |
| CI runner view · [chart](ci/runners.mmd) · [brief](ci/runners.md) | `f55e635db1ae7de997efefef5676c673244e69f4` | `9f6bb93a05b4439a4bd7bc00674f71aef47b5d0c` | `883395f32358b0948a79c64e93d622a94756deb0` |
| Extension Enable · [chart](extension/enable.mmd) · [brief](extension/enable.md) | `e3ddbf378c4556c25e46a7157c49f5b1dff669a2` | `4370066dc71020046de3b35b904ca349fa55e7cf` | `04ca60324322e7d94d43f2cb1c638aaf2a72db64` |
| Extension Disable · [chart](extension/disable.mmd) · [brief](extension/disable.md) | `801b4bd91507693a534c3494ac452a74e37a674b` | `e21fe12b7c088882652801c40256dd3c33fb4b71` | `6601e61672229820620249c2718430f6092dc05e` |
| GitHub App Show · [chart](github/app-show.mmd) · [brief](github/app-show.md) | `a9c2638cf5f6c38a16ffc62f65ad1ad4eddb1dff` | `dd4a4bff9755b518572058994b8b93002d0d4060` | `9da7bc4e4a56a8a54f611da9b236c400b4077795` |
| GitHub App Sync · [chart](github/app-sync.mmd) · [brief](github/app-sync.md) | `463039640c6b6e334dd3a41577ed917fa4bf786c` | `512cde71f6e04dd8fc45498d055f0538b2eebfec` | `2b4c5ecd957326286429547a9af5a30293919a96` |
| GitHub App Install · [chart](github/app-install.mmd) · [brief](github/app-install.md) | `77ed0cd3c4c748980812fc4c5b490a602b58c56e` | `0b717f6f1b5fdbdff83b3fa81cc819dbe344b5c2` | `eb4c23fa2a3a71665e1ed993e12fe0edfdf1f4de` |
| GitHub App Destroy · [chart](github/app-destroy.mmd) · [brief](github/app-destroy.md) | `2fbeaa35b381949c56a76c245183f6c88fcb4e94` | `bb3b665882385cd4fbb7c294ecdd15a1ec77878f` | `a047e063751b6aaace54612f675bca2abcb1127a` |

## Chart checks

The repository flow checker accepted all nine drafts in a scratch docs tree, using existing placements where available and scratch placements for existing pages that lacked them. The canonical renderer opened all 59 numbered panels in a local DOM harness. The route and source pin checks used Git objects and static route declarations. No build, product proof or comparison ran.

## Route and authority source blobs

Paths resolve at `1cb521c36259c51b1402d4e42b0bc3e070b19b23`.

| Blob | Path |
| --- | --- |
| `d5c5c368689132b9dc2e5c1bfd6baeebedf12bde` | `apps/gateway/bootstrap/app.php` |
| `31629bd1977c89a4b560e87b8dd583e4ced4f02d` | `apps/gateway/routes/api.php` |
| `98016ee4b731015faf121e5de5275e223f106dbf` | `apps/gateway/routes/api/agent.php` |
| `fa67edae41e285d5b723219f9d08a72f4547b0f4` | `apps/gateway/routes/api/ci.php` |
| `9c896d3175babaee7d9c816548437c4b119d85ab` | `apps/gateway/routes/api/copy.php` |
| `e5654473abe534e4fc2dfd8b4ca26c8c6f816b73` | `apps/gateway/routes/api/doctor.php` |
| `f598dfae257e5a132a72862a4e4746f409ba5031` | `apps/gateway/routes/api/extension.php` |
| `67bd07e2c7a57ac3499978f34bd00401cbc22251` | `apps/gateway/routes/api/github.php` |
| `5306b6b250618174b313c9871c12f39e39677f00` | `apps/gateway/routes/api/github-token.php` |
| `3c14013d50e1220d1332ff62507c7bf2dabaa763` | `apps/gateway/routes/api/observation.php` |
| `ce4431b2edddf23c862c2a3563bfb8819d62c311` | `apps/gateway/routes/api/operation.php` |
| `35b3917140f80e61b70b901172a44ca312f7f6cd` | `apps/gateway/app/Http/Controllers/Api/AgentRealtimeController.php` |
| `0c1814171dd2a328fceb18df6ebfbb48b3fe9ca5` | `apps/gateway/app/Http/Controllers/Api/CiRunnersController.php` |
| `f511ccde9c32c5e622c1fac52d2fdb526b1c0ed4` | `apps/gateway/app/Http/Controllers/Api/TaskController.php` |
| `f038c207e2d13e502c5bf95e9079c335fdb9fbf7` | `apps/gateway/app/Http/Controllers/Api/DoctorRunsController.php` |
| `b42e0d0b8cfa6fd0ec1a76d4b0d626d649cf7a15` | `apps/gateway/app/Http/Controllers/Api/ExtensionsController.php` |
| `f06222cffb04c1b16ae30f4ace58651b519d4d25` | `apps/gateway/app/Http/Controllers/Api/GitHubAppController.php` |
| `5e82b34ccb6d041c6e1fb4baba5a5943c0ffd6e6` | `apps/gateway/app/Http/Controllers/Api/InstanceGitHubTokenController.php` |
| `dd14465febcc26894627ba903f60919427720fb9` | `apps/gateway/app/Http/Controllers/Api/DirectGitHubTokenController.php` |
| `c8dd85d7188e93013c633a42b4a03e48e5af1eee` | `apps/gateway/app/Http/Controllers/Api/ObservationController.php` |
| `a50b7631a54074fc6e5dbf17bbc3acf7ece0de42` | `apps/gateway/app/Http/Middleware/RequireActiveWireGuardPeer.php` |
| `373804d2c929db6ab5d784bf02a4fc04a3d10d30` | `apps/gateway/app/Http/Middleware/RequireNodeAccess.php` |
| `e16c0d9c9690bf9fac913d57b389f236dd87397c` | `apps/gateway/app/Http/Middleware/RequireNodeAgentSecret.php` |
| `94516fbc38e414e38b1125ed7e03959ba3ea8ed6` | `apps/gateway/app/Http/Middleware/RequireTaskKey.php` |
| `ad4a387119d2c070f0cf4a9ebe3a15938c6e976b` | `apps/gateway/app/Http/Middleware/RequireInstanceGitHubKey.php` |
| `c4d2f713dbf1810da126d7d82ed1e9277da3a702` | `apps/gateway/app/Http/Requests/Observation/ObservationRequest.php` |
| `358600c45e83e7cd0fbd674e067ebe9c0125a0af` | `apps/gateway/app/Actions/Tasks/RecordTaskPullRequestTextAction.php` |
| `6e854a84064a670805bcd3c66c945f785487f4fe` | `apps/gateway/app/Actions/Tasks/RecordTaskReviewReceiptAction.php` |
| `f61ee6e538f8a1eee63270dcaf60b4343690cfb3` | `apps/gateway/app/Domain/Tasks/TaskGroupDone.php` |
| `066d76f12b368da7f6160984cd232be2643b1f9f` | `apps/gateway/app/Domain/Instances/PublicGitHubReadToken.php` |
