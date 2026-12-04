<?php

declare(strict_types=1);

namespace App\Actions\Tasks;

use App\Actions\Operations\StartOperationAction;
use App\Domain\GitHub\GitHubMergeQueueEntry;
use App\Domain\Nodes\SwampNode;
use App\Domain\Operations\OperationIdempotency;
use App\Domain\Operations\OperationKinds;
use App\Domain\Operations\OperationStatus;
use App\Domain\Operations\OperationStore;
use App\Domain\Shared\ResourceOperationException;
use App\Domain\Tasks\TaskExecutionLock;
use App\Domain\Tasks\TaskOperations;
use App\Domain\Tasks\TaskPullRequestEvidence;
use App\Domain\Tasks\TaskPullRequestMergeQueueReconciler;
use App\Domain\Tasks\TaskPullRequestTarget;
use App\Domain\Tasks\TaskRustForge;
use App\Models\Operation;
use App\Models\Task;
use App\Models\TaskPullRequestMergeQueue;
use Closure;
use Illuminate\Support\Facades\DB;
use Illuminate\Support\Str;

/**
 * Admits the ready and merge steps of a task pull request. The Gateway reads GitHub with read-only tokens and records
 * the intent with the vault key name of the write token. The step asks the Gateway for the token when it runs, and Swamp calls GitHub with it.
 */
final readonly class StartTaskPullRequestStepAction
{
    public function __construct(
        private RequireTasksExtensionAction $extension,
        private StartOperationAction $operations,
        private OperationIdempotency $idempotency,
        private TaskOperations $groups,
        private TaskPullRequestEvidence $evidence,
        private TaskPullRequestMergeQueueReconciler $mergeQueue,
        private TaskRustForge $forge,
    ) {}

    public function ready(Task $group, string $head, string $mode, string $caller, string $request): Operation
    {
        return $this->admit(OperationKinds::TasksPrReady, $group, $head, 'pr-ready', $caller, $request,
            fn (): TaskPullRequestTarget => $this->evidence->ready($group, $head, $mode),
            ['head_sha' => $head, 'mode' => $mode, 'reviewer' => TaskPullRequestEvidence::reviewer()]);
    }

    public function merge(Task $group, string $head, string $caller, string $request): Operation
    {
        return $this->admit(OperationKinds::TasksPrMerge, $group, $head, 'pr-merge', $caller, $request,
            fn (): TaskPullRequestTarget => $this->evidence->merge($group, $head), ['head_sha' => $head]);
    }

    /**
     * @param  Closure(): TaskPullRequestTarget  $read
     * @param  array{head_sha:string, mode?:string, reviewer?:string}  $extra
     */
    private function admit(string $kind, Task $group, string $head, string $prefix, string $caller, string $request, Closure $read, array $extra): Operation
    {
        $this->extension->execute();
        if (($existing = $this->idempotency->replay($kind)) !== null) {
            return $kind === OperationKinds::TasksPrMerge ? $this->mergeQueue->reconcileOperation($existing, $head) : $existing;
        }

        return app(TaskExecutionLock::class)->synchronized($group->id, function () use ($kind, $group, $head, $prefix, $caller, $request, $read, $extra): Operation {
            if (($existing = $this->idempotency->replay($kind)) !== null) {
                return $kind === OperationKinds::TasksPrMerge ? $this->mergeQueue->reconcileOperation($existing, $head) : $existing;
            }
            $group->refresh();
            $this->groups->requireOpenExternal($group);
            if ($kind === OperationKinds::TasksPrMerge) {
                $reconciled = $this->mergeQueue->reconcileGroup($group, $head);
                if ($reconciled instanceof Operation) {
                    return $this->idempotency->bind($reconciled);
                }
            }
            if (Operation::query()->exceptCancelWait()->where('target_type', OperationKinds::TaskGroupTarget)->where('target_id', $group->id)
                ->whereNotIn('status', OperationStatus::terminalValues())->exists()) {
                throw new ResourceOperationException('operation.target_busy', 'Another Task Operation owns this group.', 409);
            }
            $target = $read();
            $intent = [
                ...$target->intent($group),
                ...$extra,
                ...($kind === OperationKinds::TasksPrMerge ? ['merge_mode' => $target->mergeMode, 'base_ref' => $target->pull->baseRef] : []),
                'node_id' => SwampNode::id(),
            ];
            if ($target->mergeMode === 'squash' && $this->forge->selects($kind, $group, $target, $extra['mode'] ?? null)) {
                return DB::transaction(fn (): Operation => $this->forge->admit($kind, $group, $target, $intent, $caller, $request));
            }
            // Only the vault key name is admitted. The step mints its token when it runs ({@see TaskGitHubTokens}).
            $secrets = ['write_token' => ['vault' => 'orbit-control-inputs', 'key' => $prefix.'-write-'.Str::uuid()]];

            return DB::transaction(function () use ($kind, $group, $head, $target, $intent, $secrets, $caller, $request): Operation {
                Task::topLevel()->whereKey($group->id)->lockForUpdate()->firstOrFail();
                if ($kind === OperationKinds::TasksPrMerge && $target->mergeMode === 'enqueue' && $target->queueEntry instanceof GitHubMergeQueueEntry) {
                    // Adopt preexisting GitHub merge-queue entry for this approved head without dispatching a duplicate enqueue write.
                    $entry = $target->queueEntry;
                    $now = now();
                    $operation = Operation::query()->create([
                        'kind' => $kind,
                        'target_type' => OperationKinds::TaskGroupTarget,
                        'target_id' => $group->id,
                        'node_id' => SwampNode::id(),
                        'lock_key' => OperationStore::lockKey(OperationKinds::TaskGroupTarget, $group->id),
                        'idempotency_key' => $this->idempotency->kind === $kind ? $this->idempotency->key : null,
                        'idempotency_fingerprint' => $this->idempotency->kind === $kind ? $this->idempotency->fingerprint : null,
                        'input' => $intent,
                        'status' => OperationStatus::Waiting,
                        'sequence' => 1,
                        'attempts' => 1,
                        'triggered_by' => $caller,
                        'request_id' => $request,
                        'started_at' => $now,
                        'result' => [
                            'pull_request_number' => $target->number,
                            'head_sha' => $head,
                            'merged' => false,
                            'queued' => true,
                            'queue_entry_id' => $entry->entryId,
                            'queue_state' => $entry->state,
                            'adopted' => true,
                        ],
                    ]);
                    TaskPullRequestMergeQueue::query()->create([
                        'operation_id' => $operation->id,
                        'project_id' => $group->project_id,
                        'task_id' => $group->id,
                        'repository' => $target->repository->owner.'/'.$target->repository->name,
                        'pr_number' => $target->number,
                        'head_sha' => $head,
                        'base_ref' => (string) $target->pull->baseRef,
                        'status' => TaskPullRequestMergeQueue::Pending,
                        'queue_entry_id' => $entry->entryId,
                        'reconciled_at' => $now,
                    ]);

                    return $operation;
                }

                $operation = $this->operations->execute($kind, OperationKinds::TaskGroupTarget, $group->id,
                    SwampNode::id(), [...$intent, 'execution_secrets' => $secrets], $caller, $request,
                    lockKey: OperationStore::lockKey(OperationKinds::TaskGroupTarget, $group->id));

                if ($kind === OperationKinds::TasksPrMerge && $target->mergeMode === 'enqueue') {
                    TaskPullRequestMergeQueue::query()->create([
                        'operation_id' => $operation->id,
                        'project_id' => $group->project_id,
                        'task_id' => $group->id,
                        'repository' => $target->repository->owner.'/'.$target->repository->name,
                        'pr_number' => $target->number,
                        'head_sha' => $head,
                        'base_ref' => (string) $target->pull->baseRef,
                        'status' => TaskPullRequestMergeQueue::Pending,
                    ]);
                }

                return $operation;
            });
        });
    }
}
