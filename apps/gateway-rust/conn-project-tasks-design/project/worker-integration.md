# Project worker integration

The Project module exposes one engine handler for `project.detect`, `project.observe`, `project.pr_merge` and `project.routine`. The parent needs `mod project;` outside the test gate and `project::ENGINE_HANDLER` in `conn_tasks::ENGINE_HANDLERS`. The baseline already has both entries. PHP admits the requests and the worker uses the private engine socket. The public Project family socket selects the complete public Project route group and stays unset for this rollout.

## Ownership and provider results

Add the kinds being exercised to `ORBIT_ENGINE_KINDS` and configure `ORBIT_RUST_ENGINE_SOCKET` on PHP. PHP pins version 1 and either binds the local routine plan at admission or records a provider marker before dispatching the existing native run. Project routes retain their ordinary authorization and idempotency.

| Kind | Provider and handoff | Rust projection |
| --- | --- | --- |
| Detect | The existing inspection run reads the pinned head and tree using the scoped read grant. The PHP projector binds a successful selector capture for an unchanged inspection with fresh registry evidence and no open request. | Updates the stored manifest and commit, retains registry and package fields, and rechecks Project settings for the result. |
| Observe | The scheduled intent captures the groups and watched URLs. PHP binds the authenticated result only for groups without maintenance and a completed refresh receipt carrying the published findings revision or the no-index verdict. | Reconstructs ordered observations from the typed readings and checks the captured URL and state before writing each task row. |
| PR merge | PHP admits the repository, PR number, expected head and base, then takes the Project lock. The stock native run mints, uses and revokes its scoped write grant. PHP binds the successful squash receipt after cleanup. For a terminal squash timeout with successful cleanup, it reads the admitted PR with a repository read grant and requires the expected head and base and a valid merge commit. | Validates the receipt or readback against admitted identity while the Project lock is held, then records the result and releases the lock in the same commit. |
| Routine | PHP qualifies a keyed manual request with the current UTC schedule marker on a completed group and matching Project policy. | Settles the fulfilled weekly slot with zero group requests from the captured intent. |

The provider retains the native run binding until PHP reads its terminal result. PHP asserts the recorded run ID under the Operation lock and writes the credential-free receipt, provider timestamps and Rust ownership in one commit. The resulting `engine-<id>` run retains the original native run ID in private state. Release of a PR lock follows Rust settlement. The reconciler republishes a pending local start after an interrupted wake. A provider receipt that met its original deadline may settle after a delayed wake.

## Proof scope

The [Routine worker pair](../../swamp/project/routine/worker-pair.yaml) exercises the keyed PHP API route, stock Swamp selector, stock PHP projection and actual Rust worker against disposable SQLite. The [native provider pair](../../swamp/project/provider-pair.yaml) uses the Detect and PR merge API routes and the scheduled Observe admission action. It feeds synthetic terminal results into stock and candidate PHP projections, compares their durable results after Rust settlement, and checks the successful PR timeout readback against a synthetic GitHub response.

The [TLS forge pair](../../swamp/project/forge-pair.yaml) runs the real head, tree, watched PR, expected-head squash and revocation commands against a disposable loopback forge. It calls the ordinary Project and mint routes, reads the persisted result, and checks both timeout outcomes. Run `PROJECT_PROOF_GH=/path/to/gh swamp/project/run-public-pair REVISION WORKER NATS project-forge-pair` from the spike checkout.

The [live Project pair](../../swamp/project/live/run) uses an isolated Swamp serve and worker, the Gateway execution vault, the native terminal subscriber and JetStream. It compares unchanged Detect, Observe with an existing findings publication, and a successful expected-head squash. Run `swamp/project/live/run REVISION WORKER NATS GH` from the spike checkout with the Rust Gateway binary, NATS Server 2.15.2 binary and GitHub CLI. The [sanitized evidence](../../swamp/project/evidence/wave7-native-pair.json) records both owners’ native run IDs.
