<?php

declare(strict_types=1);

namespace App\Actions\Tasks;

use App\Data\Tasks\TaskGroupData;
use App\Domain\Instances\DefaultInstanceName;
use App\Domain\Shared\ResourceOperationException;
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
     * Replays the prior claim when the same `Idempotency-Key` (`drive:TASK`) is sent again with the same scope.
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
            if ($existing->status === 'claimed') {
                return $this->replay($existing, $nodeId, $projectId);
            }
            if ($existing->request_node_id !== $nodeId || $existing->request_project_id !== $projectId) {
                throw new ResourceOperationException(
                    'tasks.claim_key_conflict',
                    'Idempotency-Key was already used with a different node_id or project_id scope.',
                    409,
                );
            }
        }

        $boundTaskId = $existing instanceof TaskDriveClaim ? $existing->task_id : null;
        $targetTaskId = self::targetTaskIdFromKey($idempotencyKey);
        if ($boundTaskId !== null && $targetTaskId !== null && $boundTaskId !== $targetTaskId) {
            throw new ResourceOperationException(
                'tasks.claim_key_conflict',
                'Idempotency-Key is bound to a different task.',
                409,
            );
        }
        $requiredTaskId = $boundTaskId ?? $targetTaskId;

        if ($requiredTaskId !== null) {
            $targetTask = Task::topLevel()->find($requiredTaskId);
            $targetTaskNodeId = $targetTask instanceof Task ? TaskNodeCapacity::targetNodeId($targetTask) : null;
            if ($targetTaskNodeId === null || ($nodeId !== null && $nodeId !== $targetTaskNodeId)) {
                $candidateNodeIds = [];
            } else {
                $candidateNodeIds = [$targetTaskNodeId];
            }
        } else {
            $candidateNodeIds = $nodeId !== null
                ? [$nodeId]
                : $this->candidateNodeIds($projectId);
        }

        if ($candidateNodeIds === []) {
            return [
                'claimed' => false,
                'replayed' => false,
                'status' => 'empty',
                'node_id' => $nodeId,
                'reason' => 'No waiting automatic tasks.',
                'task' => null,
            ];
        }

        $lastFull = null;
        foreach ($candidateNodeIds as $candidateNodeId) {
            $result = TaskNodeCapacity::lock($candidateNodeId, function (Node $node) use ($idempotencyKey, $nodeId, $projectId, $requiredTaskId, $boundTaskId): array {
                $existing = TaskDriveClaim::query()->where('idempotency_key', $idempotencyKey)->lockForUpdate()->first();
                if ($existing instanceof TaskDriveClaim && $existing->status === 'claimed') {
                    return $this->replay($existing, $nodeId, $projectId);
                }
                if ($existing instanceof TaskDriveClaim && ($existing->request_node_id !== $nodeId || $existing->request_project_id !== $projectId)) {
                    throw new ResourceOperationException(
                        'tasks.claim_key_conflict',
                        'Idempotency-Key was already used with a different node_id or project_id scope.',
                        409,
                    );
                }

                // Check that the requested project scope has at least one eligible waiting task on this Node
                // BEFORE checking Node capacity or comparing against the Node-wide FIFO head.
                if ($projectId !== null && ! $this->waitingQuery($node->id, $projectId)->exists()) {
                    return [
                        'claimed' => false,
                        'replayed' => false,
                        'status' => 'empty',
                        'node_id' => $node->id,
                        'reason' => 'No waiting automatic tasks.',
                        'task' => null,
                    ];
                }

                // Always inspect the full Node FIFO queue (ignoring project_id) so a later task on the same Node
                // can never jump ahead of an older eligible task on that Node.
                $waiting = $this->waitingQuery($node->id, null)->lockForUpdate()->get();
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
                if ($projectId !== null && $candidate->project_id !== $projectId) {
                    throw new ResourceOperationException(
                        'tasks.claim_not_head',
                        "An older waiting automatic task [{$candidate->id}] is ahead of Project [{$projectId}] on Node [{$node->name}].",
                        409,
                        details: ['head_task_id' => $candidate->id, 'project_id' => $projectId],
                    );
                }
                if ($requiredTaskId !== null && $candidate->id !== $requiredTaskId) {
                    if ($boundTaskId !== null) {
                        throw new ResourceOperationException(
                            'tasks.claim_key_conflict',
                            'Idempotency-Key is bound to a different task than the current FIFO head.',
                            409,
                        );
                    }

                    throw new ResourceOperationException(
                        'tasks.claim_not_head',
                        "Task [{$requiredTaskId}] is not the oldest waiting automatic task on Node [{$node->name}].",
                        409,
                        details: ['head_task_id' => $candidate->id, 'requested_task_id' => $requiredTaskId],
                    );
                }
                $candidate->fill([
                    'status' => TaskGroupStatus::Running,
                    'started_at' => $candidate->started_at ?? now(),
                    'reserved_at' => now(),
                    'capacity_wait_reason' => null,
                ])->save();

                TaskDriveClaim::query()->updateOrCreate(
                    ['idempotency_key' => $idempotencyKey],
                    [
                        'task_id' => $candidate->id,
                        'node_id' => $node->id,
                        'request_node_id' => $nodeId,
                        'request_project_id' => $projectId,
                        'status' => 'claimed',
                        'reason' => null,
                    ],
                );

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

            if ($result['claimed']) {
                return $result;
            }
            if ($result['status'] === 'node_full') {
                $lastFull = $result;
            }
        }

        return $lastFull ?? [
            'claimed' => false,
            'replayed' => false,
            'status' => 'empty',
            'node_id' => $nodeId,
            'reason' => 'No waiting automatic tasks.',
            'task' => null,
        ];
    }

    /**
     * When `Idempotency-Key` is `drive:<TASK_ID>` with a positive integer task ID, bind the claim to that task.
     */
    private static function targetTaskIdFromKey(string $idempotencyKey): ?int
    {
        if (preg_match('/\Adrive:([1-9][0-9]*)\z/D', $idempotencyKey, $matches) === 1) {
            return (int) $matches[1];
        }

        return null;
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
    private function replay(TaskDriveClaim $claim, ?int $nodeId, ?int $projectId): array
    {
        if ($claim->request_node_id !== $nodeId || $claim->request_project_id !== $projectId) {
            throw new ResourceOperationException(
                'tasks.claim_key_conflict',
                'Idempotency-Key was already used with a different node_id or project_id scope.',
                409,
            );
        }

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

    /** @return list<int> */
    private function candidateNodeIds(?int $projectId): array
    {
        $candidates = Task::topLevel()
            ->where('status', TaskGroupStatus::Todo->value)
            ->where('mode', TaskMode::Automatic->value)
            ->whereNull('taskable_id')
            ->where('assistance_requested', false)
            ->whereNull('assistance_kind')
            ->when($projectId !== null, static fn (Builder $query) => $query->where('project_id', $projectId))
            ->whereIn('project_id', Instance::query()->select('project_id')->where('name', DefaultInstanceName::Name))
            ->orderByRaw('COALESCE(auto_queued_at, created_at) ASC')
            ->orderBy('id')
            ->get(['id', 'project_id']);

        if ($candidates->isEmpty()) {
            return [];
        }

        $projectNodes = Instance::query()
            ->whereIn('project_id', $candidates->pluck('project_id')->unique()->all())
            ->where('name', DefaultInstanceName::Name)
            ->pluck('node_id', 'project_id');

        $nodeIds = [];
        foreach ($candidates as $candidate) {
            $nodeId = $projectNodes->get($candidate->project_id);
            if (is_int($nodeId) && ! in_array($nodeId, $nodeIds, true)) {
                $nodeIds[] = $nodeId;
            }
        }

        return $nodeIds;
    }

    /** @return Builder<Task> */
    private function waitingQuery(int $nodeId, ?int $projectId): Builder
    {
        return Task::topLevel()
            ->where('status', TaskGroupStatus::Todo->value)
            ->where('mode', TaskMode::Automatic->value)
            ->whereNull('taskable_id')
            ->where('assistance_requested', false)
            ->whereNull('assistance_kind')
            ->when($projectId !== null, static fn (Builder $query) => $query->where('project_id', $projectId))
            ->whereIn('project_id', Instance::query()
                ->select('project_id')
                ->where('node_id', $nodeId)
                ->where('name', DefaultInstanceName::Name))
            ->orderByRaw('COALESCE(auto_queued_at, created_at) ASC')
            ->orderBy('id');
    }
}
