# instance.migrate

## Phase 1 audit

Reviewed against mission main `f9f06d2cb1` (#4490). This section supersedes capability claims at the historical draft pin. Delegated chart approval covers the documented scoped sequence and its qualification gates.

**Scope.** Default development host checkout to a fresh container with first seed; retain the old checkout only after readiness and cutover. Non-default T3 registration is outside the proof scope.

**Landed contracts.** Named snapshot creation and independent instance readback are available (#4449). #4442/#4466/#4476/#4478 cover export evidence; #4454 covers guest dotenv and #4451 covers host manager reload. Confirm required features on the actual participating Nodes before selecting the Rust owner.

**Executor contracts.** `incus.image.read` resolves the admitted local container alias to its full fingerprint and checks the referenced image. `incus.instance.launch` initializes a stopped container from that fingerprint and verifies its creation identity, storage and NIC fields. `directory.retire` moves the checked checkout inode to the prepared private retention directory. Focused executor tests cover all three.

**Checkout phases.** The worker binds the image fingerprint, source inode, archive digest and installed guest inode. The executor exchanges the digest-verified archive with the image's checked empty workspace through the held guest root and verifies the installed tree. The staged archive stays on the Node and is removed by inode. The worker compares Git evidence, prepares and reads back the first seed, publishes the staged Caddy candidate, then repeats the archive digest before retirement. The private retention root records the manifest and original checkout. Recovery binds restoration of the host Process and Caddy to the same receipt plan.

Use `orbit_nats::machine` for machine orders and receipts, `orbit_nats::subjects` for canonical bus names and `orbit_nats::events` for existing NATS notices. Preserve existing PHP event surfaces and persist the worker owner with the Operation and steps. Keep stock timeout, cancellation and reconciliation semantics.

**Stock proof.** [Swamp workflow](../swamp/instance/migrate/proof.yaml) and [fixture contract](../swamp/instance/migrate/CASE.md). Planned pending isolated fixture driver and native validation.

## Prior review

R2 draft for parent review. Historical approval status at the draft pin. [Optimized sequence](migrate.mmd).

**Placement and dependencies.** The pinned admission accepts development host checkouts. It reserves a runtime on the same Node, so source and guest orders reach one executor with different scopes. An attached server database stays in place. A SQLite source must be inside the checkout. The named Project default may still own the common repository of another checkout. Retirement eligibility is recomputed against live Git identities immediately before moving anything. The production-container alternate is a design document outside the pinned admission. Pass shared create/complete/server work to the parent for coordination. No independent create, complete, sleep, wake or start Operation arises from the stock migration phases.

**Lineage and calls.** With a public-source default checkout, no optional mail and one Route, stock has one root run, eight successful tagged playbook invocations (`container`, `node-runtime`, `quiesce`, `workspace`, `files`, `processes`, `seed`, `retire`) and one `route-mutation-forward` workflow child on the migrate ID. Count separately worker-local input, any credential staging, finish, acceptance and cleanup, each playbook's actual target tasks and Route child work. On a non-default replace seed with agent, T3, session capture and server registration as guarded in the workflow. Failure can add `route-mutation-restore` and the restore play. The native selector is `migrate/finish`, cross-checked with moved/ready, target ID and commit. Unknown output has its own recovery limit and can retain the runtime reservation. Rust orders are counted per resource, including two distinct readiness reads per moved running Process and repeated reads at quiesce/retire. Neither tag count nor diagram rows establishes a signed call total.

**Capability boundary.** Pinned `incus.instance.ensure` copies a snapshot locally or converges running/stopped/absent. A fresh image launch is a different input. The stock guest transfer includes the exact stash reflog/index/untracked and ignored tree, symlink checks and identity-bound atomic retention, beyond `git.bundle.ensure` of one ref or `file.ensure` of one path. Missing work also includes the fresh guest's runtime preparation and verified snapshot creation. Main #4441 adds Git init/file config/detach/linked worktree inputs, #4442/#4466 add and bind export scans to the object set, and #4451 adds manager reload. Open #4476 confines an export scan to an admitted root. A scan supplies evidence, not the copy or atomic retirement. Open #4449 supplies a single instance snapshot and #4454/#4464 address guest dotenv. The selected default case is blocked first at image launch. Before changing the guest or quiescing any host writer, qualify exact checkout transfer and comparison, verified seed creation, the forward/reverse publisher and identity-bound retirement on the participating Nodes. Quiesce still requires fresh mutable-source and runtime checks. Only the default takes and reads back the first seed. A non-default instead installs its agent before starting Processes, then starts T3 and captures sessions. Its worker registration needs the observed environment, distinct authenticated sessions, Gateway scopes, protected handles and a server result bound to this Instance. The Route joins Process readiness with the selected branch’s result. Count guest orders separately from worker-local registration. [Stock registration](../../../swamp/extensions/behaviors/operations/instance-t3/mod.ts) The Route target-set draft records the remaining general validated Caddy candidate promotion requirement. [Git additions](https://github.com/hardimpactdev/orbit/pull/4441) · [Export](https://github.com/hardimpactdev/orbit/pull/4466) · [Root-bound scan](https://github.com/hardimpactdev/orbit/pull/4476) · [Instance snapshot](https://github.com/hardimpactdev/orbit/pull/4449) · [Guest dotenv](https://github.com/hardimpactdev/orbit/pull/4464)

**One proposed native case.** On each isolated leg use an active default development host checkout, no dependent worktrees, one Route, a running Process serving a marker, one unpushed branch, one stash, a staged file, an ignored file and an untracked marker. Keep everything within the admitted checkout. Submit ordinary PHP migrate with CLI downtime consent. Require its successful Operation and same Instance ID, running guest, expected seed commit/snapshot and independently serving trusted hostname. Compare source-before and guest-after local refs, stash/index and all marker digests, including the ignored file. Read back the known retained checkout at the recorded path and timestamp, host source path absence, active guest Process and its preserved definition linkage. Verify the Route no longer sends requests to the old checkout.

In stock admission, `OperationStore::create` checks Node work admission and records the version, child versions, caller/request identity and target. `StartOperationAction` checks overlapping engine Route writers before admitting Route holds. An overlap with a fenced engine Route update/removal can refuse immediately. Other held publication Nodes can leave the Operation waiting until promotion. Membership in the captured participant list alone grants no permission to mutate every resource on those Nodes. [Admission](../../../apps/gateway/app/Actions/Operations/StartOperationAction.php) · [Store](../../../apps/gateway/app/Domain/Operations/OperationStore.php) · [Write fence](../../../apps/gateway/app/Domain/Operations/RouteWriteNodes.php) · [Publication holds](../../../apps/gateway/app/Domain/Operations/RoutePublicationHolds.php)

## Raw sources and history

R1 commit `aed29c2a60dee0df957da6b5c2b6ac317a054d21`, chart `fe8f80c13bd526ae138840102ac532acc4f1ab7f`, brief `26a4352f4bb0dc81f7046b9c10c7adfd124d3b7f`.

Stock PHP and charts at `0517c52bf0120bfbaa7bc8259ae76aa00abf86a4`. Existing sources remain at their original paths. The current label on each raw chart is recorded below.

- [migrate.mmd](../../../docs/cli/instance/migrate.mmd) · `4d72b3421c8bd79c516b13143a7bb5ba74f278e0` (draft)
- [migrate-production.mmd](../../../docs/cli/instance/container/migrate-production.mmd) · `82b231d2a2d91183210bba3e10105066be76c6ac` (draft)


The last stock edit to the primary raw chart is `ea73468e1b6567b61b0a6199f6d25993baadafa9` · `4d72b3421c8bd79c516b13143a7bb5ba74f278e0`. This kind has no separate PHP engine binding at the stock pin.

PHP implementation and native execution at `0517c52bf0120bfbaa7bc8259ae76aa00abf86a4`.

- [StartInstanceMigrateAction.php](../../../apps/gateway/app/Actions/Instances/StartInstanceMigrateAction.php) · `fc857a8be73abb26fa97f84241156976aee4e3e9`
- [InstanceMigrateProjection.php](../../../apps/gateway/app/Domain/InstanceMigration/InstanceMigrateProjection.php) · `e36b185505926696ce72bdc52d0ab3dadae6270d`
- [InstanceMigrationRoute.php](../../../apps/gateway/app/Domain/InstanceMigration/InstanceMigrationRoute.php) · `b114131048845e6a613962af900c4882d3bd7ac4`
- [instance-migrate.yml](../../../swamp/ansible/instance-migrate.yml) · `9ed29996380f8d85ce7ed5902ccb70d1dd3a5ae4`
- [instance-migrate-retire.yml](../../../swamp/ansible/tasks/instance-migrate-retire.yml) · `568d712bd0c88cf3ed86ca4e7f4769c801642150`
- [workflow-operation-instance-migrate.yaml](../../../swamp/workflows/workflow-operation-instance-migrate.yaml) · `1f1f5e2c159071617bdd038f5967f6d0110376be`

Executor comparison uses `2a8fecfcc3090e996cd60df88af48b29e6522399`, action catalog blob `aec3d59b7150ed5d7ed63412c2cccde20aa4f755`. The isolated branch began at the parent inventory `b18b3ea16b43c90e869173f6111710377258dc62`. Local main `589776b56b5e5853f1667364c08dfb16febde56b` predates the [upstream main inspected here](https://github.com/hardimpactdev/orbit/tree/3aba384349d2bb6c848e1dc2b8aba528b18d943f). Source availability and open PRs do not establish a deployed Node feature report. [Spike catalog](../../../apps/agent/crates/executor-core/src/action.rs) · [Common inventory](../instance-review.md)

For the proposed case, use equivalent disposable placements under stock PHP and the candidate behind ordinary PHP ingress. Swamp drives and observes both legs. Retain the native run and child IDs, immutable inputs, Operation IDs and versions, worker and executor build/feature reports, actual signed sends (including retries), matched receipts, skipped steps and terminal resource observations. Time admission and terminal polling separately on one clock. Count PHP workflow and target invocations independently from JetStream calls. This draft contains no run or timing measurements.
