<?php

declare(strict_types=1);

namespace App\Domain\Tasks;

use App\Domain\Instances\DefaultInstanceName;
use App\Domain\Operations\OperationKinds;
use App\Domain\Operations\OperationStatus;
use App\Domain\Shared\ResourceOperationException;
use App\Models\Instance;
use App\Models\Node;
use App\Models\Operation;
use App\Models\Task;
use App\Support\ValidatedData;
use Closure;
use Illuminate\Database\Eloquent\Builder;
use Illuminate\Support\Facades\Cache;
use Illuminate\Support\Facades\Config;
use Illuminate\Support\Facades\DB;

/**
 * Per-Node tasks-in-motion capacity accounting and Node-wide admission lock (ADR 0276).
 *
 * Counts both `automatic` and `manual` tasks in motion on a Node and serializes FIFO claims,
 * manual `task:start` admissions, warm/cold proofs, and resume transitions under one lock per Node.
 * Always acquires the Node cache lock BEFORE opening a database transaction.
 */
final class TaskNodeCapacity
{
    public const int BeastDefaultLimit = 12;

    /** @var list<TaskGroupStatus> */
    public const array InMotionStatuses = [
        TaskGroupStatus::Reserved,
        TaskGroupStatus::Running,
        TaskGroupStatus::Reviewing,
    ];

    /** @var array<int, true> */
    private static array $held = [];

    public static function limit(Node $node): int
    {
        if ($node->tasks_max !== null) {
            return max(0, (int) $node->tasks_max);
        }

        if ($node->name === 'beast') {
            return self::BeastDefaultLimit;
        }

        return max(0, Config::integer('orbit.tasks.node_tasks_max', 1));
    }

    public static function targetNodeId(Task $group): ?int
    {
        $taskable = $group->taskable;
        if ($taskable instanceof Instance) {
            return $taskable->node_id;
        }

        $nodeId = Instance::query()
            ->where('project_id', $group->project_id)
            ->where('name', DefaultInstanceName::Name)
            ->value('node_id');

        return is_int($nodeId) ? $nodeId : null;
    }

    /**
     * Number of top-level task groups currently in motion on the Node across both automatic and manual modes.
     *
     * Includes groups in an in-motion status, any group with an open `tasks.copy_turn` Operation, and any
     * group with an unsettled native `tasks.copy_turn` Operation (matching `TaskTurn::unsettled()` semantics,
     * until confirmed ended or settled) so moving a group out of an in-motion status does not free its slot
     * prematurely.
     */
    public static function inMotion(int $nodeId, ?int $excludingGroupId = null): int
    {
        $instanceMorph = (new Instance)->getMorphClass();
        $inMotionValues = array_map(static fn (TaskGroupStatus $status): string => $status->value, self::InMotionStatuses);
        $openOperationStatuses = OperationStatus::openValues();
        $onNode = static function (Builder $query) use ($nodeId, $instanceMorph): void {
            $query
                ->where(static function (Builder $bound) use ($nodeId, $instanceMorph): void {
                    $bound->where('taskable_type', $instanceMorph)
                        ->whereIn('taskable_id', Instance::query()->select('id')->where('node_id', $nodeId));
                })
                ->orWhere(static function (Builder $unbound) use ($nodeId): void {
                    $unbound->whereNull('taskable_id')
                        ->whereIn('project_id', Instance::query()
                            ->select('project_id')
                            ->where('node_id', $nodeId)
                            ->where('name', DefaultInstanceName::Name));
                });
        };

        $countedIds = Task::topLevel()
            ->where(static function (Builder $query) use ($inMotionValues, $openOperationStatuses): void {
                $query
                    ->whereIn('status', $inMotionValues)
                    ->orWhereIn('id', Operation::query()
                        ->select('target_id')
                        ->where('target_type', OperationKinds::TaskGroupTarget)
                        ->where('kind', OperationKinds::TasksCopyTurn)
                        ->whereIn('status', $openOperationStatuses)
                        ->whereNotNull('target_id'));
            })
            ->when($excludingGroupId !== null, static fn (Builder $query) => $query->whereKeyNot($excludingGroupId))
            ->where($onNode)
            ->pluck('id')
            ->all();

        $candidateIds = Task::topLevel()
            ->when($excludingGroupId !== null, static fn (Builder $query) => $query->whereKeyNot($excludingGroupId))
            ->when($countedIds !== [], static fn (Builder $query) => $query->whereNotIn('id', $countedIds))
            // Only count an unsettled turn while the task's copy Instance still exists on this Node;
            // once the copy is destroyed, the Node slot is released immediately.
            ->where('taskable_type', $instanceMorph)
            ->whereIn('taskable_id', Instance::query()->select('id')->where('node_id', $nodeId))
            ->whereIn('id', Operation::query()
                ->select('target_id')
                ->where('target_type', OperationKinds::TaskGroupTarget)
                ->where('kind', OperationKinds::TasksCopyTurn)
                ->whereIn('status', OperationStatus::terminalValues())
                ->whereNotNull('target_id'))
            ->pluck('id')
            ->all();

        $unsettledCount = 0;
        if ($candidateIds !== []) {
            $turnsByGroup = Operation::query()
                ->where('target_type', OperationKinds::TaskGroupTarget)
                ->whereIn('target_id', $candidateIds)
                ->where('kind', OperationKinds::TasksCopyTurn)
                ->whereIn('status', OperationStatus::terminalValues())
                ->orderBy('id')
                ->get(['id', 'target_id', 'state', 'result'])
                ->groupBy('target_id');

            foreach ($turnsByGroup as $turns) {
                $settled = $turns->flatMap(static fn (Operation $turn): array => ValidatedData::integerList($turn->result['settled'] ?? []))->all();
                $hasUnsettled = $turns->contains(static fn (Operation $turn): bool => ($turn->state['swamp_run_id'] ?? null) !== null
                    && ($turn->result['ended'] ?? null) !== true
                    && ! in_array($turn->id, $settled, true));
                if ($hasUnsettled) {
                    $unsettledCount++;
                }
            }
        }

        return count($countedIds) + $unsettledCount;
    }

    public static function assertRoom(Node $node, ?int $excludingGroupId = null): void
    {
        $limit = self::limit($node);
        $inMotion = self::inMotion($node->id, $excludingGroupId);
        if ($inMotion >= $limit) {
            throw self::nodeFull($node, $inMotion, $limit);
        }
    }

    public static function waitReason(Node $node, int $inMotion, int $limit): string
    {
        return "Node [{$node->name}] is at capacity ({$inMotion}/{$limit} tasks in motion).";
    }

    public static function nodeFull(Node $node, int $inMotion, int $limit): ResourceOperationException
    {
        return new ResourceOperationException(
            'tasks.node_full',
            self::waitReason($node, $inMotion, $limit),
            409,
            details: [
                'node_id' => $node->id,
                'node' => $node->name,
                'in_motion' => $inMotion,
                'limit' => $limit,
                'retryable' => true,
            ],
        );
    }

    /**
     * Runs `$callback` under the single Node-wide admission lock (acquired BEFORE opening a DB transaction)
     * and the Node row lock. Re-entrant within the same process.
     *
     * @template T
     *
     * @param  Closure(Node): T  $callback
     * @return T
     */
    public static function lock(int $nodeId, Closure $callback): mixed
    {
        $run = static fn (): mixed => DB::transaction(static function () use ($nodeId, $callback): mixed {
            $node = Node::query()->lockForUpdate()->findOrFail($nodeId);

            return $callback($node);
        });

        if (isset(self::$held[$nodeId])) {
            return $run();
        }

        return Cache::lock("tasks:node-admission:{$nodeId}", 30)->block(10, static function () use ($nodeId, $run): mixed {
            self::$held[$nodeId] = true;
            try {
                return $run();
            } finally {
                unset(self::$held[$nodeId]);
            }
        });
    }

    /**
     * Acquires the Node-wide admission cache lock for every given Node ID in ascending order
     * BEFORE running `$callback` (so callers can open a DB transaction inside without lock inversion).
     *
     * @template T
     *
     * @param  list<int>  $nodeIds
     * @param  Closure(): T  $callback
     * @return T
     */
    public static function lockAll(array $nodeIds, Closure $callback): mixed
    {
        $ids = array_values(array_unique($nodeIds));
        sort($ids);

        $acquire = static function (int $index) use (&$acquire, $ids, $callback): mixed {
            if ($index >= count($ids)) {
                return $callback();
            }
            $nodeId = $ids[$index];
            if (isset(self::$held[$nodeId])) {
                return $acquire($index + 1);
            }

            return Cache::lock("tasks:node-admission:{$nodeId}", 30)->block(10, static function () use ($nodeId, $index, $acquire): mixed {
                self::$held[$nodeId] = true;
                try {
                    return $acquire($index + 1);
                } finally {
                    unset(self::$held[$nodeId]);
                }
            });
        };

        return $acquire(0);
    }
}
