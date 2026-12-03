<?php

declare(strict_types=1);

namespace App\Console\Commands;

use App\Domain\Tasks\TaskExtensionState;
use App\Domain\Tasks\TaskPullRequestMergeQueueReconciler;
use Illuminate\Console\Command;

/**
 * One tick of the merge-queue reconciliation poll over durable pending enqueue records.
 * Reads GitHub and records confirmed merges, removals or moved heads without issuing another write.
 */
final class TaskPullRequestMergeQueuePollCommand extends Command
{
    #[\Override]
    protected $signature = 'task:pr-merge-queue-poll';

    #[\Override]
    protected $description = 'Reconcile durable pending pull request merge-queue entries against GitHub.';

    public function handle(TaskPullRequestMergeQueueReconciler $reconciler, TaskExtensionState $extension): int
    {
        if (! $extension->enabled()) {
            return self::SUCCESS;
        }

        $this->line(json_encode(['entries' => $reconciler->reconcileAll()], JSON_THROW_ON_ERROR));

        return self::SUCCESS;
    }
}
