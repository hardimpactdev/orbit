<?php

declare(strict_types=1);

namespace App\Actions\Tasks;

use App\Data\Tasks\TaskGroupData;
use App\Domain\Instances\DefaultInstanceName;
use App\Domain\Tasks\TaskGroupStatus;
use App\Domain\Tasks\TaskMode;
use App\Domain\Tasks\TaskNodeCapacity;
use App\Models\Instance;
use App\Models\Node;
use App\Models\Task;
use App\Models\TaskDriveClaim;
use Illuminate\Database\Eloquent\Builder;

final readonly class ClaimTaskDriveAction
{
    public function __construct(private RequireTasksExtensionAction $requireExtension) {}

    /**
     * Atomically claims the oldest waiting `automatic` `todo` task targeting a Node with room (ADR 0276).
     * Replays the prior claim when the same `Idempotency-Key` (`drive:TASK`) is sent again.
     *
     * @return array{
     *     claimed: bool,
     *     replayed: bool,
     *     status: string,
     *     node_id: int|null,
     *     in_motion?: int,
     *     limit?: int,
     *     reason: string|null,
     *     task: array<string, mixed>|null,
     * }
     */
    public function execute(string $idempotencyKey, ?int $nodeId = null, ?int $projectId = null): array
    {
        $this->requireExtension->execute();

        $existing = TaskDriveClaim::query()->where('idempotency_key', $idempotencyKey)->first();
        if ($existing instanceof TaskDriveClaim) {
            return $this->replay($existing);
        }

        $targetNodeId = $nodeId ?? $this->firstCandidateNodeId($projectId);
        if ($targetNodeId === null) {
            return [
                'claimed' => false,
                'replayed' => false,
                'status' => 'empty',
                'node_id' => null,
                'reason' => 'No waiting automatic tasks.',
                'task' => null,
            ];
        }

        return TaskNodeCapacity::lock($targetNodeId, function (Node $node) use ($idempotencyKey, $projectId): array {
            $existing = TaskDriveClaim::query()->where('idempotency_key', $idempotencyKey)->lockForUpdate()->first();
            if ($existing instanceof TaskDriveClaim) {
                return $this->replay($existing);
            }

            $waiting = $this->waitingQuery($node->id, $projectId)->lockForUpdate()->get();
            if ($waiting->isEmpty()) {
                return [
                    'claimed' => false,
                    'replayed' => false,
                    'status' => 'empty',
                    'node_id' => $node->id,
                    'reason' => 'No waiting automatic tasks.',
                    'task' => null,
                ];
            }

            $limit = TaskNodeCapacity::limit($node);
            $inMotion = TaskNodeCapacity::inMotion($node->id);
            if ($inMotion >= $limit) {
                $reason = TaskNodeCapacity::waitReason($node, $inMotion, $limit);
                Task::topLevel()->whereIn('id', $waiting->pluck('id')->all())->update([
                    'capacity_wait_reason' => $reason,
                ]);

                return [
                    'claimed' => false,
                    'replayed' => false,
                    'status' => 'node_full',
                    'node_id' => $node->id,
                    'in_motion' => $inMotion,
                    'limit' => $limit,
                    'reason' => $reason,
                    'task' => null,
                ];
            }

            $candidate = $waiting->first();
            if (! $candidate instanceof Task) {
                return [
                    'claimed' => false,
                    'replayed' => false,
                    'status' => 'empty',
                    'node_id' => $node->id,
                    'reason' => 'No waiting automatic tasks.',
                    'task' => null,
                ];
            }
            $candidate->fill([
                'status' => TaskGroupStatus::Running,
                'started_at' => $candidate->started_at ?? now(),
                'reserved_at' => now(),
                'capacity_wait_reason' => null,
            ])->save();

            TaskDriveClaim::query()->create([
                'idempotency_key' => $idempotencyKey,
                'task_id' => $candidate->id,
                'node_id' => $node->id,
                'status' => 'claimed',
                'reason' => null,
            ]);

            $loaded = $candidate->refresh()->load(['project', 'tasks', 'taskable']);

            return [
                'claimed' => true,
                'replayed' => false,
                'status' => 'claimed',
                'node_id' => $node->id,
                'reason' => null,
                'task' => TaskGroupData::fromModel($loaded)->toArray(),
            ];
        });
    }

    /**
     * @return array{
     *     claimed: bool,
     *     replayed: bool,
     *     status: string,
     *     node_id: int|null,
     *     reason: string|null,
     *     task: array<string, mixed>|null,
     * }
     */
    private function replay(TaskDriveClaim $claim): array
    {
        $task = $claim->task_id === null
            ? null
            : Task::topLevel()->with(['project', 'tasks', 'taskable'])->find($claim->task_id);

        return [
            'claimed' => $claim->status === 'claimed' && $task instanceof Task,
            'replayed' => true,
            'status' => $claim->status,
            'node_id' => $claim->node_id,
            'reason' => $claim->reason,
            'task' => $task instanceof Task ? TaskGroupData::fromModel($task)->toArray() : null,
        ];
    }

    private function firstCandidateNodeId(?int $projectId): ?int
    {
        $candidate = Task::topLevel()
            ->where('status', TaskGroupStatus::Todo->value)
            ->where('mode', TaskMode::Automatic->value)
            ->whereNull('taskable_id')
            ->when($projectId !== null, static fn (Builder $query) => $query->where('project_id', $projectId))
            ->whereIn('project_id', Instance::query()->select('project_id')->where('name', DefaultInstanceName::Name))
            ->orderBy('created_at')
            ->orderBy('id')
            ->first(['id', 'project_id']);

        if (! $candidate instanceof Task) {
            return null;
        }

        $nodeId = Instance::query()
            ->where('project_id', $candidate->project_id)
            ->where('name', DefaultInstanceName::Name)
            ->value('node_id');

        return is_int($nodeId) ? $nodeId : null;
    }

    /** @return Builder<Task> */
    private function waitingQuery(int $nodeId, ?int $projectId): Builder
    {
        return Task::topLevel()
            ->where('status', TaskGroupStatus::Todo->value)
            ->where('mode', TaskMode::Automatic->value)
            ->whereNull('taskable_id')
            ->when($projectId !== null, static fn (Builder $query) => $query->where('project_id', $projectId))
            ->whereIn('project_id', Instance::query()
                ->select('project_id')
                ->where('node_id', $nodeId)
                ->where('name', DefaultInstanceName::Name))
            ->orderBy('created_at')
            ->orderBy('id');
    }
}
