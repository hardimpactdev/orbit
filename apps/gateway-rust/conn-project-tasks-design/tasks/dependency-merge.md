# tasks.dependency_merge

Phase 1 scope reviewed. [Numbered chart](dependency-merge.mmd) · chart blob `c404a0f08f3ac68a5a22dab0d6eef6618b568a22`.

## Phase 1 stock review

Stock baseline `3c2770a9d8422540e6dfd48c8af2491ee4e4cd96`. Landed executor and NATS review through `f9f06d2cb1917ed750371897a5805e0af5b797fe`.

Stock refuses Task-copy publications and same-repository Task-copy PR provenance. The native flow validates the exact head before minting write authority and projects the squash receipt only after cleanup. Typed GitHub, registry and provenance adapters and ambiguous write reconciliation are Gateway work. This scope needs zero executor actions.

## Scope and ownership

Hold until the existing dependency policy and typed repository, registry and provenance adapters have solution parity. Pin paginated reads and source SHA, use the same deterministic pre-write decision, and issue write token only once the verified plan qualifies. Stock mints two run-bound tokens and follows its cleanup DAG. Candidate binds the grant scope, pending write claim, exact SHA and reconciliation owner before it can affect GitHub. Cancellation before the conditional merge blocks the write. A timeout after it requires readback and prevents stock fallback. Keep a single confirmed merge path and independent reads for output evidence.

## One ordinary PHP comparison

Use equivalent ordinary authorized PRs for one admitted dependency batch and one exact package version under a disposable repository. Expect one logical batch validation, two scoped credential classes and one SHA-guarded squash. Record repo, blob, registry and check API counts separately because pagination and policy paths affect them. Zero signed Node orders. Independently assert exact admitted head and resulting base merge commit, allowed file/content diff and matching bound Operation result.

Comparison proposed and unrun.

## Source pins

Stock files at `3c2770a9d8422540e6dfd48c8af2491ee4e4cd96`.

- `4c16aa199a23451956caf50705ad544ab1ca2d79` `docs/cli/task/dependency-merge.mmd`
- `d334aae5a8fbaf6fc2da8ae5e8693973a44ce601` `apps/gateway/routes/api/tasks.php`
- `d8a0c1cc87b92a75c3bfdf5aec477ab96c0ce01c` `apps/gateway/app/Http/Controllers/Api/DependencyBatchMergeController.php`
- `31f36e8193742ad6d6d1b82262b6125c6a611e9b` `apps/gateway/app/Actions/Tasks/StartDependencyBatchMergeAction.php`
- `c901d039c750f61be94cf97e6547417356e43f81` `apps/gateway/app/Domain/Tasks/DependencyBatchMergeGuard.php`
- `f2ca6bae1b6218ed686722e6c31a4d69c0013365` `apps/gateway/app/Domain/Tasks/DependencyMergeProjection.php`
- `be37df3974c94917e6199e9da0914ef1aceaa951` `apps/gateway/app/Domain/Tasks/TaskGitHubTokens.php`
- `82b5cf1e19ff0d2badd187a9b1174a9144b45650` `swamp/workflows/workflow-operation-dependency-merge.yaml`
- `8a373e342e272c7895f205362898e1df7d48ac7d` `apps/gateway/app/Domain/Operations/OperationKinds.php`
- `2a6de7d441da131aa61c496b570336f4f55b2aad` `apps/gateway/app/Infrastructure/Swamp/StartSwampRun.php`
- `cdaa47f4e042cbf7e80b8454fba796fa8ddc1ae7` `apps/gateway/app/Actions/Operations/CancelOperationAction.php`
- `9d32535286de9084b67c04cce33581f6d786d3fb` `apps/gateway/app/Jobs/Operations/ReconcileSwampOperations.php`
- `af554e903c087322d879ee1b62a1e46bc67bcb11` `apps/gateway/app/Domain/Engine/Engine.php`
- `985bed64ebbdf4af97f268264dcf3c0bfed5c40a` `docs/reference/executor.md`
