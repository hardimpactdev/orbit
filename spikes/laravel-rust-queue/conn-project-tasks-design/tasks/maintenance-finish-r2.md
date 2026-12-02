# tasks.maintenance_finish R2

Draft for owner review on Beast 4225, `t3/f189966d`. [R2 numbered chart](maintenance-finish-r2.mmd) · chart blob `c6821140addc5e760e368ab0a0c5074106b4bfc3`. [R1 chart](maintenance-finish.mmd) · [R1 brief](maintenance-finish.md) · pair commit `a791f05be0eadcf8487fbf136647fcab44e8fc46` · chart blob `7b56648dba64731d5cdc7d2559d1cd792fbe0b14` · brief blob `861dd2ac7042df40d1f1b1b281300b978497adfa`.

## Transaction and refusal order

The selected entry is the ordinary PHP projection of a successful `project.observe` result for one workspace-free group whose current published PR has just ended. `ProjectMaintenanceProjection::apply` owns the outer transaction for the observation, any nested group ending, the rest of `admit`, and the observe Operation projection. It locks and skips an already terminal Operation. It validates the result Project ID, then matches the current maintenance setting, repository, default branch and configured check to the admitted Project. It locks the top-level group in that Project, compares the current watch URL and captured prior watch state, validates the PR number and observed state, then writes the new watch number and state.

The ending gate sees that new state. It requires a maintenance group with an exact group PR/watch URL match, an observed `merged` or `closed` state, completed subtasks, no pre-existing completion hold and no open Assistance. A stale watch is skipped before update. A matching watch that fails the ending gate can still record its observation. On an eligible attempt PHP derives `maintenance-finish:<group-id>:<publish-operation-id>` and uses its SHA-256 as the key fingerprint. The closure under that key writes `status=settling` and `watched_pr_completion` before calling `finishMaintenance`. That key identifies the finish without a `parent_operation_id` binding to the observe Operation.

PHP checks the Tasks extension and keyed replay before trying the group flock. It takes the flock with `wait:false` and rechecks replay inside it. In stock order, it then checks for any Operation holding `task_group:<id>`, including one already terminal with a retained fence, an open `tasks.cancel` or `tasks.maintenance_finish` for the group, and a nonterminal root under `exceptCancelWait`. That scope excludes the `tasks.cancel` kind from this last query only. The existing lock and open-ending checks remain authoritative. Flock contention is `tasks.workspace_waiting`. Busy refusals retain the stock `operation.target_busy` details, including a destroy Operation ID when the open cancellation is waiting for its copy destroy.

Under the flock and nested PHP transaction, `TaskCancelIntent::capture` locks the current top-level group again. The finish eligibility rule requires maintenance data, the settling status, completed subtasks and the check linked by `maintenance.check_operation_id`. That Operation must be `tasks.check` scoped to this group, succeeded and reporting `outcome=passed`. The ended-PR branch requires the `tasks.publish` Operation linked by `maintenance.publish_operation_id` to target the same group, have succeeded, and have a result URL equal to this group's published PR. The group PR must equal its watch URL and the current watch state must be merged or closed. The separate no-change/no-PR eligibility branch stays on PHP. Failed eligibility maps to `tasks.not_settling` before workspace validation. A non-null `taskable_id` then yields `tasks.workspace_ownership_refused`, including an obsolete or unreadable workspace identity.

On success PHP uses `StartOperationAction::record` with the usual version and Node checks, idempotency and unique lock-key handling. The terminal result is `{group_id, instance_id: null, released: true}`. PHP calls `TaskGroupEnding::settle` only for a newly created row, completing the group, clearing the workspace association and reservation/capacity wait, and keeping the completed subtasks. Normal Task and Operation event hooks still run. The nested transaction stays under the enclosing PHP transaction. Keep the flock's existing extent through nested admission and settlement.

When the keyed finish attempt throws `ResourceOperationException`, its nested transaction rolls back any finish writes and the outer projection applies `TaskAssistance::apply(RemovalFailure)` with `Maintenance cleanup admission refused: <error_code>`. The outer writes already reached, including watch and settling/completion stamps, can still commit with the Assistance and observe result. A typed reducer verdict follows the same refusal path and precedence. An uncaught failure still unwinds the outer transaction and its nested writes. A later delivery follows the existing observe terminal guard and keyed replay. It adds no pending finish worker or cancellation protocol.

## Proposed reducer boundary

PHP retains all admission, database reads and writes, flock, idempotency, domain exception construction, observation and Assistance. Within the locked nested capture, PHP derives six booleans from trusted same-connection reads for the selected ended-PR branch. The reducer evaluates only their conjunction and refusal order. It returns `not_settling` if any of the first five are false, then `workspace_ownership_refused` if workspace absence is false, otherwise `eligible`.

| Copied fact | Derived in PHP from the locked snapshot |
| --- | --- |
| `maintenance_present` | Maintenance data exists |
| `settling` | Current group status is settling |
| `subtasks_completed` | The stock incomplete-subtask query has no row |
| `exact_ended_published_pr` | The linked publish Operation satisfies the kind, group, success and result URL filters, the group PR matches its watch, and that watch is merged or closed |
| `linked_check_passed` | The linked check Operation satisfies the kind, group, success and passed-result filters |
| `workspace_absent` | The locked group's `taskable_id` is null |

Select the boundary only for the known ended-PR invocation with a configured trusted local endpoint and compatible protocol. Use a single private Unix request and reply with a fixed version, correlation ID and the six booleans. A proposed initial cap is 1 KiB per frame and 25 ms total for connect, write and response under the flock. These are design limits, with no measured latency claim. The contract carries no secrets, raw provider data, database path, SQL or descriptors. Use a Gateway-private socket accessible only to the authenticated local service and Gateway caller. The reducer can neither query SQLite nor apply an effect. PHP maps a valid reply to the existing eligibility outcome. An absent, invalid or late reply uses the identical local predicate over the same captured facts before the finish record and ignores any later response. Out-of-scope callers take the stock PHP predicate. This preserves the outcome across transport failure and avoids a new Assistance or Operation result solely because the reducer is unavailable.

The diagram expands R1's three main-path rows into eight stock rows. The selected candidate adds a request and reply for ten main-path rows. It removes zero database reads or writes and zero runtime workflows compared with stock. Credit covers only the eligibility arithmetic. PHP remains the sole writer and owner of the durable kind.

## Exact writer gap

The Cancel writer at `95cb4c59cf11650b564a2f5da32775e2d35ea2a9` is scoped to `tasks.cancel` and its own PHP qualification requires `transactionLevel() === 0`. The transferred `SCM_RIGHTS` descriptor represents the group flock. It carries no PDO transaction or visibility of uncommitted changes. The peer opens a separate SQLite connection, begins `BEGIN IMMEDIATE`, and commits or rolls back its own writes even if the request socket closes. Here PHP has already written the watch and settling/completion state. Its open write transaction blocks that independent writer and keeps those writes invisible to it. Moving the finish after commit would split the observe and finish writes and change failure and replay semantics. Full writer credit requires ownership of the enclosing observe transaction on one connection with equivalent admission, Assistance and projection semantics. That path remains open.

The loaded direct declaration `operation-task-cancel` and `TaskCancelProjection` handle historical run records. The selected `StartOperationAction::record` path may retain workflow metadata on the row, but dispatches no runtime run and binds no Swamp run ID.

## One planned ordinary PHP comparison

Use equivalent existing disposable fixtures. Deliver one ordinary controlled successful observe result through the current PHP projection on each leg. The bound Project and initial watch must match, with a completed-subtask group able to enter settling, no workspace or held work, the exact linked passed check and a successful matching publication for the PR observed merged or closed. The stock leg takes the local predicate. The candidate leg uses the private reducer, and traces must show that PHP consumed its valid reply. Keep the containing observe result equivalent and free of other group admissions.

Independently read the observe Operation, group, subtasks, linked check and publication and the finish Operation after the outer commit. Assert the exact watch number and ended state, completion stamp and completed status, retained completed subtasks, matching derived key and fingerprint, and one succeeded finish with `released=true`, `instance_id=null`, no run ID and no retained lock. Match the finish input and target to the group and Project. Re-deliver the same observe result and check independently that the finish ID and content, completed group and retained links persist, and that the row count does not rise. The stock leg expects zero reducer exchanges. The candidate expects exactly one bounded request/reply on first delivery and zero on re-delivery. Both expect one outer commit for the initial projection, zero finish Swamp submissions, zero provider calls from the finish and zero signed Node orders. Count the native runner or pre-existing observe lifecycle separately. The comparison remains unrun.

## Source pins

Stock PHP and historical declarations at `e41b21770bcdcebab1299b8476b61246484a48c5`.

- `d1a4f4865376f68ff5ae260bf43d8cb81e6caac5` `apps/gateway/app/Domain/Projects/ProjectMaintenanceProjection.php`
- `5d5668a43c4c2204796f74e0f6e838cd4b76ad1a` `apps/gateway/app/Domain/Tasks/TaskCancelIntent.php`
- `85e939233054c3331c9e498e72f1f6d218d1470f` `apps/gateway/app/Domain/Tasks/TaskExecutionHold.php`
- `4e15dfae50bd0a1ba20cb425743f4aa18ba91d0b` `apps/gateway/app/Infrastructure/Tasks/NativeTaskExecutionLock.php`
- `5ca7f3bd4d6d8018c0ca6834486a2eabbde0cac2` `apps/gateway/app/Domain/Tasks/TaskWorkspaceWaiting.php`
- `3c0d0f7cfb45cd5996f11645fb3328a6611e218b` `apps/gateway/app/Domain/Tasks/TaskAssistance.php`
- `ca577ad4d63ec2b4ed332b69839bf4b781296848` `apps/gateway/app/Domain/Tasks/TaskGroupEnding.php`
- `5d650fab6cd11fd2af91660403288ed0e426f6f7` `apps/gateway/app/Domain/Operations/OperationIdempotency.php`
- `b8215651c5405561eb09ce51327f4b948564eed4` `apps/gateway/app/Models/Operation.php`
- `e5a75b8e4ccc452114c049d4adeaa7196fa9f5ff` `apps/gateway/app/Domain/Operations/OperationStore.php`
- `73aa746b9211fd84094b6bd7ec30e925358f3ecf` `apps/gateway/app/Actions/Operations/StartOperationAction.php`
- `ffd445618ac5045dd3a8c83278c57faa48579dc6` `apps/gateway/app/Domain/Tasks/TaskCancelProjection.php`
- `593b825573e041ad512b96de5a03c83d58297600` `apps/gateway/app/Domain/Tasks/direct-operations.php`
- `064ee9217858bad6fca9c1a87709968853ea6eff` `swamp/workflows/workflow-operation-task-cancel.yaml`

Public Cancel writer reference at `95cb4c59cf11650b564a2f5da32775e2d35ea2a9`.

- `111ed1db5d4a99bd8adb87b758ae2a4de537289b` `apps/gateway/app/Infrastructure/Tasks/RustTaskCancel.php`
- `a61e404565dee449c7ce5fe9a164d2afe718f35d` `apps/gateway/app/Infrastructure/Processes/PrivateUnixDescriptorExchange.php`
- `fc526bd4956237358e558d78f550f96fde8facef` `spikes/laravel-rust-queue/src/task_cancel.rs`
