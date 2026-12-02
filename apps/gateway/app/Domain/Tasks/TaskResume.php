<?php

declare(strict_types=1);

namespace App\Domain\Tasks;

use App\Domain\Instances\InstanceState;
use App\Models\Node;
use App\Models\Task;

/**
 * Keeps a `todo` task group visible in-progress (`running`) when one of its subtasks resumes
 * and the group already owns a healthy task copy (ADR 0276), enforcing the Node capacity ceiling.
 */
final class TaskResume
{
    public static function hasHealthyCopy(Task $group): bool
    {
        if ($group->copy_create_failure !== null) {
            return false;
        }

        $workspace = TaskInstanceWorkspace::forGroup($group);
        if ($workspace === null) {
            return false;
        }

        $instance = $workspace->instance;

        return $instance->status === InstanceState::Active
            && $instance->failed_step === null
            && $instance->error_code === null
            && TaskLifecycle::completionFailure($instance) === null;
    }

    public static function promoteIfHealthyCopy(Task $group): bool
    {
        if ($group->status !== TaskGroupStatus::Todo || ! self::hasHealthyCopy($group)) {
            return false;
        }

        $nodeId = TaskNodeCapacity::targetNodeId($group);
        if ($nodeId !== null) {
            return TaskNodeCapacity::lock($nodeId, static function (Node $node) use ($group): bool {
                TaskNodeCapacity::assertRoom($node, excludingGroupId: $group->id);
                $group->update([
                    'status' => TaskGroupStatus::Running,
                    'started_at' => $group->started_at ?? now(),
                    'capacity_wait_reason' => null,
                ]);

                return true;
            });
        }

        $group->update([
            'status' => TaskGroupStatus::Running,
            'started_at' => $group->started_at ?? now(),
            'capacity_wait_reason' => null,
        ]);

        return true;
    }
}
