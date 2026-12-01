<?php

declare(strict_types=1);

namespace App\Commands\Tasks;

use App\Commands\Tasks\Concerns\ConfirmsTaskChanges;
use App\Repositories\GatewayConfigRepository;
use App\Services\GatewayConnectorFactory;
use Orbit\Sdk\Requests\Tasks\CompleteTaskGroupRequest;
use Orbit\Sdk\Responses\Tasks\TaskGroupResponse;

final class CompleteTaskGroupCommand extends TaskCommand
{
    use ConfirmsTaskChanges;

    #[\Override]
    protected $signature = 'task:complete
        {task? : Numeric Task ID}
        {--yes : Confirm without prompting}
        {--json : Return machine-readable JSON}';

    #[\Override]
    protected $description = 'Complete a settling task group, or one whose watched pull request ended, and remove its Instance.';

    #[\Override]
    protected $help = 'A running or reviewing group can be completed when its watched pull request has merged or closed. A backlog group retaining its copy can complete once its children have ended and its published pull request has merged the current work. Pass its numeric ID; the interactive list shows settling groups and VM groups waiting for review. Completion cancels open subtasks and stops their running agents and checks before removing the Instance. Other groups fail with tasks.not_settling. A completed group retries workspace removal without reading GitHub.';

    public function handle(GatewayConfigRepository $repository, GatewayConnectorFactory $connectors): int
    {
        $groupId = $this->idArgument('task', 'Task', 'task');

        if ($groupId === false) {
            return self::FAILURE;
        }

        $connector = $this->gatewayConnector($repository, $connectors);

        if ($connector === null) {
            return self::FAILURE;
        }

        $groupId ??= $this->selectGroup($connector, ['settling', 'waiting_for_review']);

        if ($groupId === null) {
            return self::FAILURE;
        }

        $consented = $this->consent(function () use ($connector, $groupId): ?string {
            $group = $this->loadGroup($connector, $groupId);

            if (! $group instanceof TaskGroupResponse) {
                return null;
            }

            return $group->taskableId === null
                ? "Complete task group {$group->reference()} ({$group->title})?"
                : "Complete task group {$group->reference()} ({$group->title}) and remove Instance {$group->taskableId}?";
        }, "Task group [{$groupId}] was not completed.");

        if (! $consented) {
            return self::FAILURE;
        }

        $group = $this->sendWithProgress($connector, new CompleteTaskGroupRequest($groupId), TaskGroupResponse::class, ['Complete task group', 'Completing task group', 'Completed task group']);

        return $group instanceof TaskGroupResponse ? $this->renderGroup($group) : self::FAILURE;
    }
}
