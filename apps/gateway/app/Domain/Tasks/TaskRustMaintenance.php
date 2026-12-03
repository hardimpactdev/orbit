<?php

declare(strict_types=1);

namespace App\Domain\Tasks;

use App\Domain\Nodes\SwampNode;
use App\Domain\Operations\OperationStatus;
use App\Domain\Operations\OperationVersions;
use App\Domain\Shared\ResourceOperationException;
use App\Models\Operation;
use App\Models\Task;
use Illuminate\Support\Arr;

final class TaskRustMaintenance
{
    public const string Kind = 'tasks.maintenance_finish';

    public static function selected(Task $group): bool
    {
        return $group->maintenance === null || (in_array(self::Kind, config()->array('orbit.engine.kinds'), true)
            && OperationVersions::admit(self::Kind) === 1 && $group->status === TaskGroupStatus::Settling
            && $group->taskable_id === null && $group->pr_url !== null && $group->pr_url === $group->watched_pr_url);
    }

    /**
     * Classifies each maintenance group before handing the Project transaction to Rust. A group
     * that needs refusal, workspace cleanup or provision stays with the ordinary PHP projector.
     *
     * @param  list<array<string,mixed>>  $observations
     * @return list<array{group_id:int,check_id:int,publish_id:int,node_id:int}>|null
     */
    public static function plans(Operation $operation, array $observations): ?array
    {
        $plans = [];
        foreach (Arr::array($operation->input, 'groups') as $captured) {
            if (! is_array($captured) || ! is_int($captured['id'] ?? null)) {
                return null;
            }
            if (($captured['maintenance'] ?? null) === null) {
                continue;
            }
            $group = Task::topLevel()->where('project_id', $operation->target_id)->lockForUpdate()->find($captured['id']);
            if ($group === null || ! self::selected($group) || $group->maintenance !== $captured['maintenance']
                || $group->watched_pr_state !== ($captured['watched_pr_state'] ?? null)
                || $group->assistance_requested || TaskExecutionHold::active($group)) {
                return null;
            }
            $observation = array_find($observations, static fn (array $row): bool => $row['group_id'] === $group->id);
            if ($observation === null || $observation['url'] !== $group->watched_pr_url) {
                return null;
            }
            $state = $observation['state'] ?? null;
            if ($state === 'open') {
                continue;
            }
            if ($state !== 'merged' && $state !== 'closed') {
                return null;
            }
            $group->watched_pr_state = $state;
            $check = $group->maintenance['check_operation_id'] ?? null;
            $publish = $group->maintenance['publish_operation_id'] ?? null;
            if (! is_int($check) || ! is_int($publish)) {
                return null;
            }
            try {
                TaskCancelIntent::eligible($group, self::Kind);
            } catch (ResourceOperationException) {
                return null;
            }
            $key = 'maintenance-finish:'.$group->id.':'.$publish;
            if (Operation::query()->where('kind', self::Kind)->where('idempotency_key', $key)->exists()
                || Operation::query()->exceptCancelWait()->where('target_type', 'task_group')->where('target_id', $group->id)
                    ->whereNotIn('status', OperationStatus::terminalValues())->exists()) {
                return null;
            }
            $plans[] = ['group_id' => $group->id, 'check_id' => $check, 'publish_id' => $publish, 'node_id' => SwampNode::id()];
        }

        return $plans;
    }
}
