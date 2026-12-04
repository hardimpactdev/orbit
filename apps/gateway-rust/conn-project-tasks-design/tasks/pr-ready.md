# tasks.pr_ready

Phase 1 scope reviewed. [Numbered chart](pr-ready.mmd) · chart blob `4ee4612e6b791042807fbb7177fab59711163d02`.

## Phase 1 stock review

Stock baseline `3c2770a9d8422540e6dfd48c8af2491ee4e4cd96`. Landed executor and NATS review through `f9f06d2cb1917ed750371897a5805e0af5b797fe`.

Stock requires the configured merge check to pass on the watched PR’s exact head during admission. The workflow rechecks open and head before the optional draft mutation, requests a review only in manual mode, reads back the result, and retires the grant. The deferred typed GitHub adapter is Gateway work. This scope needs zero executor actions.

## Scope and ownership

Select a same-repo draft with stable admitted head and the mode that leaves reviewer requests untouched. The typed GitHub worker needs PR read, ready GraphQL mutation, lease revoke and verified result types. GitHub ready is PR-ID bound and lacks an expected-head CAS. Require exclusive fixture writers and a supported controlled repository policy for this scope. Before effects, an unsupported mode or transport goes to PHP. A head change after the write is reconciliation evidence retained with the owning Operation. Current PHP may request a reviewer and uses a run-bound write token. These effects have separate claims and stay stock.

## One ordinary PHP comparison

Use one ready-only request per leg on equivalent disposable eligible drafts. Excluding read-only admission and independent reads, expect two PR reads, one mark-ready mutation, zero reviewer POSTs, one write grant/revoke and zero Node orders. Assert with an independent PR read that the number and SHA match, draft is false and the reviewer list is unchanged. Check the same terminal result.

Comparison proposed and unrun.

The internal gate action also admits ready (automatic and manual paths), keyed by group, phase and head. Keep manual reviewer request on stock before effects. GitHub’s mutation acts on PR ID. The candidate must prove a controlled head-writer policy as an eligibility condition. An immediate read and post-write check alone leave a race and do not qualify arbitrary repositories.

## Source pins

Stock files at `3c2770a9d8422540e6dfd48c8af2491ee4e4cd96`.

- `6979318d110f5ad2b6852d67d2d50a18e1ee8d1c` `docs/cli/task/pr-ready.mmd`
- `d334aae5a8fbaf6fc2da8ae5e8693973a44ce601` `apps/gateway/routes/api/tasks.php`
- `9bff6bc7d1fe31e869f7a9d457b9e9b208d237f0` `apps/gateway/app/Http/Controllers/Api/TaskPullRequestController.php`
- `2f9d83c9110d979ed052acea77eaf2fe15b022a4` `apps/gateway/app/Actions/Tasks/StartTaskPullRequestStepAction.php`
- `dc2a85abbf2e088d12b8a24c11e7d4725c67da22` `apps/gateway/app/Domain/Tasks/TaskPullRequestEvidence.php`
- `ac88ed338a1ebde86f1134b0b6bb58f426d55ab7` `apps/gateway/app/Domain/Tasks/TaskPullRequestReadyProjection.php`
- `be37df3974c94917e6199e9da0914ef1aceaa951` `apps/gateway/app/Domain/Tasks/TaskGitHubTokens.php`
- `184116678258da375d6fbc2392038319fb1ec83f` `swamp/workflows/workflow-operation-task-pr-ready.yaml`
- `8a373e342e272c7895f205362898e1df7d48ac7d` `apps/gateway/app/Domain/Operations/OperationKinds.php`
- `2a6de7d441da131aa61c496b570336f4f55b2aad` `apps/gateway/app/Infrastructure/Swamp/StartSwampRun.php`
- `cdaa47f4e042cbf7e80b8454fba796fa8ddc1ae7` `apps/gateway/app/Actions/Operations/CancelOperationAction.php`
- `9d32535286de9084b67c04cce33581f6d786d3fb` `apps/gateway/app/Jobs/Operations/ReconcileSwampOperations.php`
- `af554e903c087322d879ee1b62a1e46bc67bcb11` `apps/gateway/app/Domain/Engine/Engine.php`
- `985bed64ebbdf4af97f268264dcf3c0bfed5c40a` `docs/reference/executor.md`
- `f53c54a8ce829e7db5797acca7602909b6c09129` `apps/gateway/app/Actions/Tasks/RunTaskPullRequestGateAction.php`
- `5b9e36fc86fb197d881b48cc063b575144090f42` `apps/gateway/app/Http/Requests/Tasks/TaskPullRequestReadyRequest.php`
