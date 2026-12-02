<?php

declare(strict_types=1);

namespace App\Actions\Tasks;

use App\Data\Tasks\UpdateTaskGroupData;
use App\Domain\Proof\ProofGroup;
use App\Domain\Shared\ResourceOperationException;
use App\Domain\Tasks\TaskAgent;
use App\Domain\Tasks\TaskBriefContract;
use App\Domain\Tasks\TaskExecutionLock;
use App\Domain\Tasks\TaskGroupGuard;
use App\Domain\Tasks\TaskGroupStatus;
use App\Domain\Tasks\TaskMode;
use App\Domain\Tasks\TaskNodeCapacity;
use App\Domain\Tasks\TaskPrModeChoice;
use App\Domain\Tasks\TaskStatusMoves;
use App\Models\Node;
use App\Models\Operation;
use App\Models\ProofWarmCopy;
use App\Models\Task;
use Closure;
use Illuminate\Support\Collection;
use Illuminate\Support\Facades\DB;

final readonly class UpdateTaskGroupAction
{
    public function __construct(
        private RequireTasksExtensionAction $requireExtension,
        private TaskExecutionLock $execution,
    ) {}

    public function execute(Task $group, UpdateTaskGroupData $data): Task
    {
        $this->requireExtension->execute();
        if ($data->status === TaskGroupStatus::Todo && $group->status === TaskGroupStatus::Backlog) {
            self::leavesBacklog($data->brief ?? $group->brief, $group->tasks()->get());
        }
        $enteringInMotion = $data->status !== null
            && in_array($data->status, TaskNodeCapacity::InMotionStatuses, true)
            && ! in_array($group->status, TaskNodeCapacity::InMotionStatuses, true);
        $targetNodeId = $enteringInMotion ? TaskNodeCapacity::targetNodeId($group) : null;

        $run = fn (): Task => DB::transaction(static function () use ($group, $data): Task {
            $locked = Task::topLevel()->with('tasks')->lockForUpdate()->findOrFail($group->id);

            if (($data->title !== null || $data->brief !== null) && $locked->status !== TaskGroupStatus::Backlog) {
                throw TaskGroupGuard::notInBacklog();
            }

            if ($data->status !== null && $data->status !== $locked->status) {
                TaskStatusMoves::group($locked, $data->status);

                if (in_array($data->status, TaskNodeCapacity::InMotionStatuses, true)
                    && ! in_array($locked->status, TaskNodeCapacity::InMotionStatuses, true)) {
                    $nodeId = TaskNodeCapacity::targetNodeId($locked);
                    if ($nodeId !== null) {
                        $node = Node::query()->lockForUpdate()->findOrFail($nodeId);
                        TaskNodeCapacity::assertRoom($node, excludingGroupId: $locked->id);
                    }
                }

                if ($data->status === TaskGroupStatus::Todo) {
                    self::leavesBacklog($data->brief ?? $locked->brief, $locked->tasks);
                    // A group that leaves backlog now runs with the handoff gates (docs/reference/tasks.md#handoffs).
                    $locked->handoffs_gated = $locked->handoffs_gated || $locked->status === TaskGroupStatus::Backlog;
                }

                $locked->status = $data->status;
            }

            if ($data->preview !== null) {
                if (in_array($locked->status, TaskGroupStatus::endedStatuses(), true)) {
                    throw new ResourceOperationException('tasks.preview_closed', 'Preview cannot change after a task group has ended.', 409);
                }
                $locked->preview = $data->preview;
            }
            if ($data->prMode !== null && $data->prMode !== $locked->pr_mode) {
                TaskPrModeChoice::refuseLocked($locked);
                $locked->pr_mode = $data->prMode;
            }
            if ($data->mode !== null) {
                if ($data->mode === TaskMode::Automatic && self::isProofOwned($locked)) {
                    throw new ResourceOperationException('tasks.proof_mode_locked', 'Proof tasks must remain in manual mode.', 409);
                }
                $locked->mode = $data->mode;
            }
            if ($data->agents !== []) {
                TaskAgent::assertChangeable($locked, $data->agents);
                $locked->fill(TaskAgent::groupColumns($data->agents));
                TaskAgent::assertGroupHonours($locked, $data->agents);
            }
            $locked->title = $data->title ?? $locked->title;
            $locked->brief = $data->brief ?? $locked->brief;
            if ($locked->isDirty()) {
                // The work row of a task with no subtask repeats the task's title and brief (TaskType::Work).
                if ($locked->isDirty(['title', 'brief'])) {
                    $locked->work()->first()?->update(['title' => $locked->title, 'brief' => $locked->brief]);
                }
                $locked->save();
            }

            return $locked;
        });

        // The row lock makes a status move and a scheduler claim exclusive: whichever commits second sees the other's status.
        $updated = $this->execution->synchronized($group->id, static fn (): Task => $targetNodeId !== null
            ? TaskNodeCapacity::lock($targetNodeId, static fn (): Task => $run())
            : $run(), wait: false);

        return $updated->fresh(['project', 'tasks', 'taskable']) ?? $updated;
    }

    /**
     * Applies UPDATE to the work of a task with no subtask. A task in backlog with no subtask and no work opens its work here, in
     * one transaction with UPDATE, so a refused update leaves the task as it was (docs/reference/tasks.md#a-task-with-no-subtask).
     *
     * @param  Closure(Task): Task  $update
     */
    public function work(Task $group, Closure $update): Task
    {
        $this->requireExtension->execute();
        // An existing work takes its update as a subtask does, with its repository reads outside any transaction.
        $existing = $group->work()->first();
        if ($existing instanceof Task) {
            return $update($existing);
        }

        return DB::transaction(static function () use ($group, $update): Task {
            $locked = Task::topLevel()->whereKey($group->id)->lockForUpdate()->firstOrFail();
            $work = $locked->work()->first();
            if ($work instanceof Task) {
                return $update($work);
            }
            if ($locked->status !== TaskGroupStatus::Backlog) {
                throw TaskGroupGuard::notInBacklog();
            }
            if (Task::query()->where('parent_id', $locked->id)->exists()) {
                throw TaskGroupGuard::deliverablesLocked();
            }

            return $update(CreateTaskGroupAction::openWork($locked, []));
        });
    }

    /**
     * The rule of a task that leaves backlog, read from its brief and rows: its work, or its subtasks (TaskGroupGuard::leavesBacklog).
     *
     * @param  Collection<int, Task>  $rows
     */
    public static function leavesBacklog(string $brief, Collection $rows): void
    {
        [$ownDeliverables, $subtasks] = TaskBriefContract::fromRows($rows);
        TaskGroupGuard::leavesBacklog($brief, $ownDeliverables, $subtasks);
    }

    private static function isProofOwned(Task $group): bool
    {
        return ProofWarmCopy::query()->where('task_id', $group->id)->exists()
            || Operation::query()
                ->where('kind', ProofGroup::OwnerKind)
                ->where('target_type', 'task_group')
                ->where('target_id', $group->id)
                ->exists();
    }
}
