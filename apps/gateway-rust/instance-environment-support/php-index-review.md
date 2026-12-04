# `instance.php_index` review

## Phase 1 audit

Reviewed against mission main `f9f06d2cb1` (#4490). This section supersedes capability claims at the historical draft pin. Delegated chart approval covers the documented scoped sequence and its qualification gates.

**Scope.** Artisan refresh for an eligible running Laravel default with changed fingerprint at the same HEAD and one container seed; excludes nested volume seeds.

**Landed contracts.** Named instance and volume snapshot create/delete are landed (#4449/#4450). They do not rename a snapshot or implement stock backup/promotion and recovery. Confirm required features on the actual participating Nodes before selecting the Rust owner.

**Remaining dependencies.** Scoped Phpactor build as the guest agent, same-directory fingerprint rename as agent, snapshot rename and guarded seed promotion/recovery.

Use `orbit_nats::machine` for machine orders and receipts, `orbit_nats::subjects` for canonical bus names and `orbit_nats::events` for existing NATS notices. Preserve existing PHP event surfaces and persist the worker owner with the Operation and steps. Keep stock timeout, cancellation and reconciliation semantics.

**Stock proof.** [Swamp workflow](../swamp/instance/php_index/proof.yaml) and [fixture contract](../swamp/instance/php_index/CASE.md). Planned pending isolated fixture driver and native validation.

## Prior review

**Existing.** `docs/cli/instance/php-index.mmd` at `0517c52bf0120bfbaa7bc8259ae76aa00abf86a4`, blob `22d0f6e2c7af9bfd94bc7378d2a73a6c2e22e2a5`. `InstancePhpIndexCommand` calls `PhpSymbolIndexRefresh` and prints the Operation ID. The direct workflow `operation-instance-php-index` invokes the `php_index,seed` tags in `instance-container.yml`. `swamp/ansible/instance_php_index.py` owns the build, pending fingerprint and seeded fingerprint. The `php_index` and `seed` phases of `tasks/instance-container-phase.yml` each check HEAD against the same admitted seed commit. The seed phase quiesces units, records cleanliness when configured, retakes and promotes the seed with recovery before restarting units.

**Optimized R2.** `php-index.mmd` preserves both HEAD reads and the target hold. All required unit stops must succeed before the take. After entering the retake block, resume the same Process set even when quiescence, snapshot or promotion fails, matching the `always` section in `tasks/instance-container-phase.yml`. After both the seed and resume succeed, `instance_php_index.py seeded` runs as `agent` and replaces the recorded stamp with the pending fingerprint. Preserve pending state after an ordinary retake or resume failure. A failed stamp step also prevents success. The unchanged and skipped branches leave the seed alone.

`git.worktree.read` with a guest user and `incus.instance.read` are supported at the spike pin. A scoped Phpactor build and an agent-owned atomic pending-stamp promotion with removal of the pending name are gaps. Pinned Incus actions list or use snapshots but lack guarded take, promote and remove. Open #4449 describes single instance snapshot create/delete and does not provide rename. The selected non-nested default uses one container snapshot. A reusable seed publisher shared with deploy should own the stock ordering if approved. Count actual resource-level dispatch, including each unit and the stamp action.

**Proposed native case `php-index-retakes-same-commit-seed`.** On equivalent eligible disposable defaults with an unchanged commit and a changed index fingerprint, invoke the local Artisan command and follow the printed Operation. Verify the index resolves a known app symbol in the refreshed seed, the seed name and HEAD still identify the same commit, source worktree bytes and refs stayed intact, and the quiesced units resumed. Check the `agent`-owned recorded stamp corresponds to the new index and the pending name is gone after resumption. Compare the stock result, signed order and receipt counts and admission-to-terminal duration. The Rust leg remains blocked on the named execution and snapshot semantics. Native runs remain pending.

R1 remains at `daa30b4844d88b36d37218981d0c043023203044`, chart `51438296f6ae2d076f821154018f7622c2d5ffbd`, brief `20f21c0ec0dd1b8b44265e6bf66eb1748bec16e9`.

The pinned Orbit renderer opened all 24 numbered R2 explanations. Scratch placement passed `bin/docs-flows` and `bin/check-flows`.
