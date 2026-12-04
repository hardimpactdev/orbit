# instance.seed_copy

## Phase 1 audit

Reviewed against mission main `f9f06d2cb1` (#4490). This section supersedes capability claims at the historical draft pin. Delegated chart approval covers the documented scoped sequence and its qualification gates.

**Scope.** Independent after-commit seed copy triggered by ci-runner role convergence, one eligible CI target, container and inner volume; preserve partial-copy and claim precedence.

**Landed contracts.** Named base snapshot deletion is landed via incus.snapshot.ensure and incus.volume.snapshot.ensure (#4449/#4450). Confirm required features on the actual participating Nodes before selecting the Rust owner.

**Rust path.** The worker reads the published listener identity on each destination and verifies it from the source before mutation. The source stages a private Incus client configuration for each TLS probe and copy. A copy uses the existing local client identity without copying its private key or changing the root client's remote list. Qualifying and observing each half independently keeps partial results visible. The instance and custom volume rename actions verify creation time before and after the write.

Use `orbit_nats::machine` for machine orders and receipts, `orbit_nats::subjects` for canonical bus names and `orbit_nats::events` for existing NATS notices. Preserve existing PHP event surfaces and persist the worker owner with the Operation and steps. Keep stock timeout, cancellation and reconciliation semantics.

**Stock proof.** [Swamp workflow](../swamp/instance/seed_copy/proof.yaml) and [fixture contract](../swamp/instance/seed_copy/CASE.md). Planned pending isolated fixture driver and native validation.

## Prior review

R2 draft for parent review. Historical approval status at the draft pin. [Optimized sequence](seed-copy.mmd).

**Actual caller and lineage.** The selected parent-side Operation is `node.role_converge`, through the public role-add command with `--converge` on an existing assignment. See [the pinned caller chart](../../../docs/cli/node/role-converge.mmd). A proven ci-runner role add/converge updates `seed_sender_id` and proof-place facts in `NodeRoleDirectProjection`, then calls `ProofSeeds::admit('node_role', node: $converged)` after commit. A successful roles phase in Node converge can trigger `node_converge`. The release of a deployment seed claim calls `admit('seed')`. After a copy, `admitAfter` can start another for an updated seed or as-yet-untried Nodes. The copy has its own durable ID, seeded default target and source Node. The normal callback passes neither `parent` nor a request ID. Never synthesize a parent_operation_id or expose an extra public endpoint. A newly eligible named Node is retained when the budget truncates the cohort. Once an eligible copy starts, a failed target preserves its previous `proof_seeds` row, if any. Its physical holder may already have a renamed snapshot or a refreshed volume alongside an old or incomplete container. Passed siblings can advance independently. A deployment claim has precedence over chaining another copy.

**Execution and call accounting.** Stock starts one `operation-instance-seed-copy` run. It has no child workflow and no child Operation per target. The successful tagged playbook carrier count is `3T + 2` for T targets (certificate, copy, check per target, then release and report), plus worker-local input, result and cleanup. Two real Incus pushes per target with an inner volume, one without, plus remote management, snapshot reads, conditional renames/deletes and failure-specific retries. For the proposed singleton, two successful pushes and two verification reads are required before retries, remote management or release work are counted. The source base inventory can be shared across the cohort within the bound seed window. Target listener observations can overlap it. With a base, the target instance and applicable volume inventories fan out independently. Count conditional renames per matched snapshot, one volume push when selected, one container push per target, and one fresh read per applicable half after a completed copy. The final source inventories and each named delete belong to release. Local comparisons and SQL projection send zero orders. The stock selector is `seed-copy/result`. A missing target report is failed. An overall failure can still publish successful targets' seed rows.

**Capability boundary.** At the spike, `incus.instance.read` and `incus.volume.read` are eligible local snapshot observations. The first missing write is management of the source’s TLS-bound remote. Before setting up even the first remote, check all bound Nodes for every contract reachable in this plan, including per-half renames, remote pushes, readback and authorized release deletes. An ineligible cohort sends no mutation. Runtime failure of an already qualified target has the partial-copy semantics above. Local copy from snapshot in `incus.instance.ensure` / `incus.volume.ensure` lacks a remote, destination project, WireGuard TLS pin, push/refresh mode and the remapped NIC/volume devices on that remote. No signed resource actions maintain the remote, rename either half's snapshot preserving creation time, or delete one named base snapshot independently of its owner. Current upstream main still lacks these remote push contracts. Open #4449 and #4450 propose single snapshot create/delete for an instance and custom volume respectively. Both explicitly exclude rename. They could cover individual base deletions after integration and Node feature reporting. Neither implements seed transport. [Instance proposal](https://github.com/hardimpactdev/orbit/pull/4449) · [Volume proposal](https://github.com/hardimpactdev/orbit/pull/4450) · [Incus instance input](../../../apps/agent/crates/incus/src/instance.rs) · [Volume input](../../../apps/agent/crates/incus/src/volume.rs)

**One proposed native case through the real caller.** Give each isolated owner an active nested proof default with one known seed and inner volume, and exactly one behind CI Node eligible once its ci-runner role converges. Exercise ordinary `node:role:add NODE ci-runner --converge` for that assignment. Wait for the role's successful native projection and capture its after-commit admission and the separate seed copy ID. Poll that copy. Require the exact default, source Node, target list, trigger, commit/taken_at, released lock, passed singleton and empty failed list. Independently inspect the stopped holder, its NIC/inner-volume mapping, the same seed snapshot in both halves, a marker from each half, and the proof-place seed row's operation_id. Confirm the parent/caller stays successful and no extra seed Instance has been created. Retain the distinct role and seed run histories.

## Raw sources and history

R1 commit `a8bfd5f39a33ea87bd12ce4755f3c16fb58862c5`, chart `100b95d4d770fc38acc9b0c129720473f02b16b6`, brief `f337733da2b0c2031f2f9f5ccc3b7ed52e44a2e2`.

Stock PHP and charts at `0517c52bf0120bfbaa7bc8259ae76aa00abf86a4`. Existing sources remain at their original paths. The current label on each raw chart is recorded below.

- [seed-copy.mmd](../../../docs/cli/instance/seed-copy.mmd) · `169cfd5583557e83dad6c02a6789398d8cfb0123` (draft)

The raw Existing chart is internal. Its command metadata names the triggers. There is no separate public or PHP engine chart for this kind.

The last stock edit to the primary raw chart is `233fd2cfd395ab9631cf5306d693b06a71183a89` · `169cfd5583557e83dad6c02a6789398d8cfb0123`.

PHP implementation and native execution at `0517c52bf0120bfbaa7bc8259ae76aa00abf86a4`.

- [NodeRoleDirectProjection.php](../../../apps/gateway/app/Domain/Nodes/NodeRoleDirectProjection.php) · `d018594c7f722c99b869accadfae59274dcd21d2`
- [ProofSeeds.php](../../../apps/gateway/app/Domain/Proof/ProofSeeds.php) · `8aba7a89d96d86df8809fb2684962a0b63f6b909`
- [ProofSeedCopyProjection.php](../../../apps/gateway/app/Domain/Proof/ProofSeedCopyProjection.php) · `d43d2ffb7420fa2e6001b9341b2a42c611ec96bb`
- [proof-seed-copy.yml](../../../swamp/ansible/proof-seed-copy.yml) · `736518b7ed9bbe7a52d135c54caff97a043e5909`
- [workflow-operation-instance-seed-copy.yaml](../../../swamp/workflows/workflow-operation-instance-seed-copy.yaml) · `9ddcd89f320fe5d4f149255e388195042a4f5e9a`

Executor comparison uses `2a8fecfcc3090e996cd60df88af48b29e6522399`, action catalog blob `aec3d59b7150ed5d7ed63412c2cccde20aa4f755`. The isolated branch began at the parent inventory `b18b3ea16b43c90e869173f6111710377258dc62`. Local main `589776b56b5e5853f1667364c08dfb16febde56b` predates the [upstream main inspected here](https://github.com/hardimpactdev/orbit/tree/3aba384349d2bb6c848e1dc2b8aba528b18d943f). Source availability and open PRs do not establish a deployed Node feature report. [Spike catalog](../../../apps/agent/crates/executor-core/src/action.rs) · [Common inventory](../instance-review.md)

For the proposed case, use equivalent disposable placements under stock PHP and the candidate behind ordinary PHP ingress. Swamp drives and observes both legs. Retain the native run and child IDs, immutable inputs, Operation IDs and versions, worker and executor build/feature reports, actual signed sends (including retries), matched receipts, skipped steps and terminal resource observations. Time admission and terminal polling separately on one clock. Count PHP workflow and target invocations independently from JetStream calls. This draft contains no run or timing measurements.
