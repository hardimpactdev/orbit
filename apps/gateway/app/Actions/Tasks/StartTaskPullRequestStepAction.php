<?php

declare(strict_types=1);

namespace App\Actions\Tasks;

use App\Actions\Operations\StartOperationAction;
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
    ) {}

    public function ready(Task $group, string $head, string $mode, string $caller, string $request): Operation
    {
        return $this->admit(OperationKinds::TasksPrReady, $group, 'pr-ready', $caller, $request,
            fn (): TaskPullRequestTarget => $this->evidence->ready($group, $head, $mode),
            ['head_sha' => $head, 'mode' => $mode, 'reviewer' => TaskPullRequestEvidence::reviewer()]);
    }

    public function merge(Task $group, string $head, string $caller, string $request): Operation
    {
        return $this->admit(OperationKinds::TasksPrMerge, $group, 'pr-merge', $caller, $request,
            fn (): TaskPullRequestTarget => $this->evidence->merge($group, $head), ['head_sha' => $head]);
    }

    /**
     * @param  Closure(): TaskPullRequestTarget  $read
     * @param  array<string, mixed>  $extra
     */
    private function admit(string $kind, Task $group, string $prefix, string $caller, string $request, Closure $read, array $extra): Operation
    {
        $this->extension->execute();
        if (($existing = $this->idempotency->replay($kind)) !== null) {
            return $kind === OperationKinds::TasksPrMerge ? $this->mergeQueue->reconcileOperation($existing) : $existing;
        }

        return app(TaskExecutionLock::class)->synchronized($group->id, function () use ($kind, $group, $prefix, $caller, $request, $read, $extra): Operation {
            if (($existing = $this->idempotency->replay($kind)) !== null) {
                return $kind === OperationKinds::TasksPrMerge ? $this->mergeQueue->reconcileOperation($existing) : $existing;
            }
            $group->refresh();
            $this->groups->requireOpenExternal($group);
            if ($kind === OperationKinds::TasksPrMerge) {
                $reconciled = $this->mergeQueue->reconcileGroup($group, (string) $extra['head_sha']);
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
            // Only the vault key name is admitted. The step mints its token when it runs ({@see TaskGitHubTokens}).
            $secrets = ['write_token' => ['vault' => 'orbit-control-inputs', 'key' => $prefix.'-write-'.Str::uuid()]];

            return DB::transaction(function () use ($kind, $group, $target, $intent, $secrets, $caller, $request): Operation {
                Task::topLevel()->whereKey($group->id)->lockForUpdate()->firstOrFail();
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
                        'head_sha' => (string) $intent['head_sha'],
                        'base_ref' => (string) $target->pull->baseRef,
                        'status' => TaskPullRequestMergeQueue::Pending,
                    ]);
                }

                return $operation;
            });
        });
    }
}
