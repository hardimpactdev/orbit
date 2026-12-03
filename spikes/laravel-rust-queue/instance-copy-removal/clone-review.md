# instance.clone

## Phase 1 audit

Reviewed against mission main `f9f06d2cb1` (#4490). This section supersedes capability claims at the historical draft pin. Delegated chart approval covers the documented scoped sequence and its qualification gates.

**Scope.** Fresh app-prod clone from an active candidate with a private same-Node preview. SQLite and Vite+ branches require separate qualification.

**Landed contracts.** Git init and repository-local config (#4441), assigned account and standalone group (#4453), and host manager reload (#4451) are landed. MySQL/PostgreSQL snapshots (#4432) do not cover SQLite. Confirm required features on the actual participating Nodes before selecting the Rust owner.

**Remaining dependencies.** App-prod publisher with staged Caddy validation and exact inode promotion, scoped production environment and credential custody, member and root-mount qualification, recursive submodule and origin observations, optional SQLite and Vite+ contracts.

Use `orbit_nats::machine` for machine orders and receipts, `orbit_nats::subjects` for canonical bus names and `orbit_nats::events` for existing NATS notices. Preserve existing PHP event surfaces and persist the worker owner with the Operation and steps. Keep stock timeout, cancellation and reconciliation semantics.

**Stock proof.** [Swamp workflow](../swamp/instance/clone/proof.yaml) and [fixture contract](../swamp/instance/clone/CASE.md). Planned pending isolated fixture driver and native validation.

## Current contract check

The stock admission, clone projection, provisioning intent and root workflow match `origin/main` at the slice base. The staged Caddy publisher now validates as caddy, promotes the validated inode when the installed file differs, and verifies the installed inode after reload. The Clone plan still needs to qualify production account access, the private environment and the same-Node preview before binding Rust.

The candidate child issues five Git commands for branch, commit, status, recursive submodules and origin. One qualified `git.worktree.read` receipt can carry the first three and two additional typed observations for gitlinks and redacted origin. Join those checks before the first destination change. The existing receipt exposes the branch, HEAD and dirt counts.

The stock source child writes a missing `remote.origin.url` as the production account and fetches `refs/heads/*` into `refs/remotes/origin/*`. The current `git.config.file` option removes keys. The current `git.fetch` and `git.checkout` forms take a guest account or the executor's host identity. A host clone needs to run these calls as the allocated production account. Qualify how the destination's tracking refs and origin are written and read back.

The terminal report refuses a changed candidate when the fetched source has the candidate's branch and a different commit. The guest Process installer checks its required mount paths before a running member's install. Keep that guard with the member branch that supplies those paths.

The scoped environment path can reuse the volatile `file.ensure` account-file delivery, followed by metadata convergence to `orbit-env` and a digest/owner/group/mode read. Clone's Git credential needs an independent private delivery contract. The existing credential blob for `git.fetch` follows the regular executor cache.

## Prior review

R2 draft for parent review. Historical approval status at the draft pin. [Optimized sequence](clone.mmd).

The ordinary writer creates an initial production **checkout** on an isolated app-prod placement. InstanceClonesController is the production admission caller of StartInstanceCloneAction at this pin. Its Process/Schedule capture happens inside that admission. Each member reuses the clone ID. A running seeded development default can supply the candidate. A candidate with database targets refuses, and the container variant also refuses an explicit SQLite snapshot. The stock `clone/Report the result` selector projects the Route, target and member records together. It creates no deployment or release record.

**Execution and call accounting.** Stock starts one `operation-instance-clone`. For a fresh host candidate with one web preview leaf, no SQLite, no runtime members and no Vite install, the selected first-level workflow children are candidate, source, environment, runtime, CSR, sign, site and check (eight launches), plus the local report. Candidate alone runs five target reads (branch, commit, status, submodules, origin). The source child includes account, layout, credential, fetch and checkout invocations. The site child expands further. Each Process adds an `operation-process-create` child and each Schedule an `operation-schedule-create` child of `instance-clone-runtime`. These use clone-owned members. Signing carries the parent clone run ID. SQLite adds snapshot, install and cleanup children. None is a separate durable Operation. Count every child invocation and its host calls in history, including guarded/skipped work separately. One pinned `git.worktree.read` can cover branch, HEAD and dirty counts. Qualify separate observations for the recursive submodule list and host origin, and join them before the first destination change. Count the assigned account, each directory/marker, Git inputs, group, ACL, protected file, link, member, leaf and readback by the signed orders actually sent. Gateway signing is local. A grouped row has no fixed NATS price.

**Capability boundary.** The spike's `instance.clone` executor action copies a development container from its default. It cannot perform this public Operation. Pinned Git reads and fetch, account reads, file/ACL edits and TLS CSR cover individual resources. On a fresh target the first blocked write is allocation of the production system account and primary group. The bound plan also needs normal non-bare initialization in `releases/initial`, file-scoped Git configuration, standalone `orbit-env` allocation and, for new units, manager reload. Before selecting Rust, qualify the full host environment write to the admitted home. Publish rendered bytes under the destination Node’s content key, bind `file.ensure` to that digest, path, owner, group and mode 0640, and account separately for the home traversal ACL and release link. The existing-file key editor alone cannot install this file. [Node-scoped content](../../../apps/gateway/app/Domain/Engine/EngineContent.php) · [File input](../../../apps/agent/crates/host/src/file.rs) Main adds `git.fetch.init` and `git.config.file` (#4441), `account.ensure_assigned` (#4453) and `systemd.manager.ensure` (#4451). The pinned Process member review is commit `6b122bc8e5644978fee4a2e0e23e55343ca42749`, chart blob `8b8e40cf3c4a1b732d39a57677b4deee188b368f`. The pinned installer also lacks stat of the root mount in the applicable member check. No signed Vite+ manager/install+inventory or SQLite backup/install contract was identified. Open #4432 covers MySQL/PostgreSQL snapshots. The proven private Route publisher's app-dev gate excludes app-prod. The case stays ineligible until the whole production site plan qualifies, including its access, pool, leaf, validation, reload and trusted HTTPS check. The terminal transaction activates the preview before the target. The general Caddy path still needs validation as caddy followed by promotion of that exact staged inode. [Git changes](https://github.com/hardimpactdev/orbit/pull/4441) · [Accounts](https://github.com/hardimpactdev/orbit/pull/4453) · [Manager reload](https://github.com/hardimpactdev/orbit/pull/4451) · [Database snapshot proposal](https://github.com/hardimpactdev/orbit/pull/4432) · [Publisher](../route-create-review.md)

**One proposed native case.** Use two disposable app-prod-role Nodes and equivalent clean host candidates with a public repository, fixed branch/commit, non-Laravel web root, no Vite inputs, members or attached DB, and a fresh private preview under each Node TLD. Submit one clone per owner through the normal PHP API with the required preview name. Poll its target Operation. Read back the candidate and new target, check the candidate still serves its original commit, the target is active at `releases/initial`, the application links to the protected home environment, the private preview serves the fixture bytes over trusted HTTPS, and no release was recorded. Assert the new Operation targets the reserved ID on the destination and that the preview became active before the target.

In stock admission, `OperationStore::create` checks Node work admission and records the version, child versions, caller/request identity and target. `StartOperationAction` checks overlapping engine Route writers before admitting Route holds. An overlap with a fenced engine Route update/removal can refuse immediately. Other held publication Nodes can leave the Operation waiting until promotion. Membership in the captured participant list alone grants no permission to mutate every resource on those Nodes. [Admission](../../../apps/gateway/app/Actions/Operations/StartOperationAction.php) · [Store](../../../apps/gateway/app/Domain/Operations/OperationStore.php) · [Write fence](../../../apps/gateway/app/Domain/Operations/RouteWriteNodes.php) · [Publication holds](../../../apps/gateway/app/Domain/Operations/RoutePublicationHolds.php)

## Raw sources and history

R1 commit `9872bc0758e7596da57a13c8583f42d2ff730152`, chart `3860ecd63e20309e6193a25aa439690ac0a7f62b`, brief `e5525032a2197ef175b13c5fc4776e895e09ef7a`.

Stock PHP and charts at `0517c52bf0120bfbaa7bc8259ae76aa00abf86a4`. Existing sources remain at their original paths. The current label on each raw chart is recorded below.

- [clone.mmd](../../../docs/cli/instance/clone.mmd) · `435a0aed48bb1afc47c8309323b8757af46d1cd5` (draft)
- [create-production.mmd](../../../docs/cli/instance/container/create-production.mmd) · `ad2ffc2faecbe37778f9c34265374e2cab92b2ba` (draft)

Earlier public **reviewed** clone chart: `c054cbe926c617a5968a916c2a7dcf4440121303` · `354ecdff0388104fac5e9bfcfa1bc64ee9e56906`. The alternate production-container chart is a target design. The review at `bd4eed98bbb986708e8ac522ad9d2cd7e7586def` · `32622ea923a8b1ae3e1a477c5026268006d141a1` concerns development instance.create.

The last stock edit to the primary raw chart is `33dc6b684beb2a1d2ca2ce5bcaa12c1b64cd9201` · `435a0aed48bb1afc47c8309323b8757af46d1cd5`. This kind has no separate PHP engine binding at the stock pin.

PHP implementation and native execution at `0517c52bf0120bfbaa7bc8259ae76aa00abf86a4`.

- [StartInstanceCloneAction.php](../../../apps/gateway/app/Actions/Instances/StartInstanceCloneAction.php) · `d9c745db6e834a0cd63379c546212096f4ce4442`
- [NativeInstanceProvisioningIntent.php](../../../apps/gateway/app/Domain/Instances/NativeInstanceProvisioningIntent.php) · `224c94224ebaecdca2bce0775100c2009e74ee8b`
- [InstanceCloneProjection.php](../../../apps/gateway/app/Domain/Instances/InstanceCloneProjection.php) · `8545dabf7ac727b911a5a9a731d6d3180ca3ef6f`
- [workflow-instance-clone-runtime.yaml](../../../swamp/workflows/workflow-instance-clone-runtime.yaml) · `3ce4465c897276fb72cf44d9abb6fc4117d29ec9`
- [workflow-operation-instance-clone.yaml](../../../swamp/workflows/workflow-operation-instance-clone.yaml) · `20bbe4c9b916de79e9b8b818cc63cb6230416448`

Executor comparison uses `2a8fecfcc3090e996cd60df88af48b29e6522399`, action catalog blob `aec3d59b7150ed5d7ed63412c2cccde20aa4f755`. The isolated branch began at the parent inventory `b18b3ea16b43c90e869173f6111710377258dc62`. Local main `589776b56b5e5853f1667364c08dfb16febde56b` predates the [upstream main inspected here](https://github.com/hardimpactdev/orbit/tree/3aba384349d2bb6c848e1dc2b8aba528b18d943f). Source availability and open PRs do not establish a deployed Node feature report. [Spike catalog](../../../apps/agent/crates/executor-core/src/action.rs) · [Common inventory](../instance-review.md)

For the proposed case, use equivalent disposable placements under stock PHP and the candidate behind ordinary PHP ingress. Swamp drives and observes both legs. Retain the native run and child IDs, immutable inputs, Operation IDs and versions, worker and executor build/feature reports, actual signed sends (including retries), matched receipts, skipped steps and terminal resource observations. Time admission and terminal polling separately on one clock. Count PHP workflow and target invocations independently from JetStream calls. This draft contains no run or timing measurements.
