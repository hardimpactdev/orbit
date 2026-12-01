<?php

declare(strict_types=1);

namespace App\Actions\Tasks;

use App\Domain\GitHub\GitHubApi;
use App\Domain\GitHub\GitHubPullRequest;
use App\Domain\GitHub\GitHubPullRequestState;
use App\Domain\GitHub\GitHubRepository;
use App\Domain\GitHub\RepositoryPullRequestAccess;
use App\Domain\Operations\OperationKinds;
use App\Domain\Operations\OperationStatus;
use App\Domain\Operations\OperationStore;
use App\Domain\Shared\ResourceOperationException;
use App\Domain\Tasks\TaskCheckStatus;
use App\Domain\Tasks\TaskEnd;
use App\Domain\Tasks\TaskExecutionLock;
use App\Domain\Tasks\TaskFinalReview;
use App\Domain\Tasks\TaskGroupStatus;
use App\Domain\Tasks\TaskInstanceWorkspace;
use App\Domain\Tasks\TaskOperations;
use App\Domain\Tasks\TaskStatus;
use App\Domain\Tasks\TaskWork;
use App\Models\Instance;
use App\Models\Operation;
use App\Models\Task;
use Illuminate\Support\Facades\DB;
use Throwable;

final readonly class CompleteTaskGroupAction
{
    public function __construct(
        private RequireTasksExtensionAction $requireExtension,
        private RemoveTaskWorkspaceAction $workspace,
        private RepositoryPullRequestAccess $access,
        private GitHubApi $github,
        private StopTaskSubtaskAction $stop,
        private TaskExecutionLock $execution,
        private TaskFinalReview $review,
        private TaskWork $work,
        private TaskEnd $end,
    ) {}

    /**
     * Completes a settling group, or a running/reviewing group whose watched PR ended or whose task copy's work is already on the
     * default branch (a hand-carry). A parked copy group whose children ended can complete on a verified merge of its publication.
     * Each goes through normal workspace removal.
     *
     * A manual complete still ends the group when removal fails, keeps the Instance, and reports the failure
     * on the completed group. Merge cleanup passes `$finishWhenRemovalFails` false so a failed removal leaves
     * the group settling for the sweep.
     */
    public function execute(Task $group, bool $finishWhenRemovalFails = true): Task
    {
        $this->requireExtension->execute();

        return $this->execution->synchronized($group->id, fn (): Task => $this->complete($group, $finishWhenRemovalFails), wait: false);
    }

    /** Keep worker start and group completion exclusive through the remote stop and terminal write. */
    private function complete(Task $group, bool $finishWhenRemovalFails): Task
    {
        $group->refresh()->load(['project', 'tasks', 'taskable']);

        // Approved work that origin does not have refuses the completion before it changes anything: task:publish comes first.
        $carried = false;
        $ended = null;
        $publishedCommit = null;
        $active = in_array($group->status, [TaskGroupStatus::Running, TaskGroupStatus::Reviewing], true);
        if ($group->status === TaskGroupStatus::Backlog) {
            $publishedCommit = $this->parkedPublication($group);
            $ended = $this->endedPullRequest($group, $publishedCommit);
        } elseif ($active) {
            try {
                $ended = $this->endedPullRequest($group);
            } catch (ResourceOperationException $notEnded) {
                // No ended watched pull request: a copy group's work may have reached the default branch another way.
                $this->assertCarried($group, $notEnded);
                $carried = true;
            }
        } elseif ($group->status !== TaskGroupStatus::Completed && ! in_array($group->status, TaskGroupStatus::awaitingCompletion(), true)) {
            throw $this->notReady('status');
        }

        $this->review->assertOnOrigin($group);
        if ($group->status !== TaskGroupStatus::Completed) {
            $this->assertCopyDiscardable($group);
        }
        if ($ended !== null) {
            $this->recordEndedPullRequest($group, $ended, parkedCommit: $publishedCommit);
        }
        if ($publishedCommit === null) {
            app(TaskOperations::class)->cancelOpen($group);
        }
        if ($active) {
            $this->completeOpenSubtasks($group, $carried);
        }
        if ($group->status === TaskGroupStatus::Completed) {
            $this->removeOrFinish($group, $finishWhenRemovalFails);

            return $group->fresh(['project', 'tasks', 'taskable']) ?? $group;
        }

        if (! $this->removeOrFinish($group, $finishWhenRemovalFails)) {
            DB::transaction(static function () use ($group): void {
                self::endOpenWork($group);
                $group->update(['status' => TaskGroupStatus::Completed, 'settled_at' => $group->settled_at ?? now()]);
            });

            return $group->fresh(['project', 'tasks', 'taskable']) ?? $group;
        }

        DB::transaction(static function () use ($group): void {
            self::endOpenWork($group);
            $group->refresh();
            $group->taskable()->dissociate();
            $group->status = TaskGroupStatus::Completed;
            $group->settled_at ??= now();
            $group->save();
        });

        return $group->fresh(['project', 'tasks', 'taskable']) ?? $group;
    }

    /** A parked group completes only with its own idle copy, ended children and a receipt for its watched PR. */
    private function parkedPublication(Task $group): string
    {
        $copy = TaskInstanceWorkspace::forGroup($group);
        if ($group->status !== TaskGroupStatus::Backlog || $copy === null || $group->tasks->isEmpty()
            || ! $group->tasks->every(static fn (Task $task): bool => in_array($task->status, [TaskStatus::Completed, TaskStatus::Failed, TaskStatus::Cancelled], true))) {
            throw $this->notReady('status');
        }
        $this->assertParkedTargetFree(OperationKinds::TaskGroupTarget, $group->id);
        $this->assertParkedTargetFree(OperationKinds::InstanceTarget, $copy->instance->id);

        return TaskEnd::watchedPublicationCommit($group) ?? throw $this->notReady('publication');
    }

    /** A run can still own the target lock after its Operation times out. Open Operations can also run without a lock. */
    private function assertParkedTargetFree(string $type, int $id): void
    {
        $holder = Operation::query()->where('lock_key', OperationStore::lockKey($type, $id))
            ->orWhere(fn ($open) => $open->where('target_type', $type)->where('target_id', $id)->whereIn('status', OperationStatus::openValues()))
            ->value('id');
        if ($holder !== null) {
            throw new ResourceOperationException('operation.target_busy', 'An Operation still holds the task group or its copy. Retry when it releases the target.', 409,
                details: ['operation_id' => $holder]);
        }
    }

    /** A parked group needs its current published commit in a PR merged into the default branch, even with a stored receipt. */
    private function endedPullRequest(Task $group, ?string $publishedCommit = null): ?GitHubPullRequest
    {
        if ($publishedCommit === null && in_array($group->watched_pr_completion, ['merged', 'closed'], true)) {
            return null;
        }
        $url = $group->watched_pr_url;
        $repository = GitHubRepository::fromOrigin($group->project->repository_url ?? '');
        $number = $repository !== null && is_string($url) ? $repository->pullRequestNumber($url) : null;
        $reason = $publishedCommit === null ? 'pull_request_not_ended' : 'publication_not_merged';
        if ($repository === null || $number === null) {
            throw $this->notReady($reason);
        }
        try {
            $pull = $this->github->pullRequest($this->access->cachedReadToken($repository), $repository, $number);
            $ready = $publishedCommit === null
                ? in_array($pull->state, [GitHubPullRequestState::Merged, GitHubPullRequestState::Closed], true)
                : $this->mergedPublication($repository, $pull, $group->project->default_branch, $publishedCommit);
        } catch (Throwable) {
            throw $this->notReady($reason);
        }
        if (! $ready) {
            throw $this->notReady($reason);
        }

        return $pull;
    }

    /** Publishing may merge main into the checked commit, so the PR head can descend from that commit. */
    private function mergedPublication(GitHubRepository $repository, GitHubPullRequest $pull, ?string $defaultBranch, string $commit): bool
    {
        if ($pull->state !== GitHubPullRequestState::Merged || $defaultBranch === null || $pull->baseRef !== $defaultBranch || $pull->headSha === null) {
            return false;
        }

        return $pull->headSha === $commit || $this->github->compareCommits(
            $this->access->contentsReadToken($repository), $repository, $commit, $pull->headSha,
        )->headDescendsFromBase();
    }

    /** A running group's receipt precedes subtask stops. A parked group's children have ended, so the receipt completes it atomically. */
    private function recordEndedPullRequest(Task $group, GitHubPullRequest $pull, ?string $parkedCommit = null): void
    {
        DB::transaction(function () use ($group, $pull, $parkedCommit): void {
            $locked = Task::topLevel()->lockForUpdate()->findOrFail($group->id);
            if ($locked->watched_pr_url !== $group->watched_pr_url) {
                throw $this->notReady('status');
            }
            if ($parkedCommit !== null) {
                if ($locked->taskable_id !== $group->taskable_id || $this->parkedPublication($locked) !== $parkedCommit) {
                    throw $this->notReady('publication');
                }
                $locked->status = TaskGroupStatus::Completed;
                $locked->settled_at ??= now();
            } elseif (! in_array($locked->status, [TaskGroupStatus::Running, TaskGroupStatus::Reviewing], true)) {
                throw $this->notReady('status');
            } elseif ($locked->watched_pr_completion !== null) {
                return;
            }
            $locked->update(['watched_pr_state' => $pull->state->value, 'watched_pr_completion' => $pull->state->value,
                'merged_at' => $locked->merged_at ?? ($pull->state === GitHubPullRequestState::Merged ? $pull->mergedAt : null),
                'pr_opened_at' => $locked->pr_opened_at ?? $pull->createdAt]);
        });
        $group->refresh();
    }

    /**
     * A running or reviewing copy group without an ended watched pull request completes only when the copy's content read finds its
     * committed work on the default branch, and that work is not empty (docs/reference/tasks.md#published-work-of-a-copy). The
     * refusal names why.
     */
    private function assertCarried(Task $group, ResourceOperationException $notEnded): void
    {
        $copy = TaskInstanceWorkspace::forGroup($group);
        if ($copy === null) {
            throw $notEnded;
        }
        $reason = $this->work->refusal($group, $copy);
        if ($reason !== null) {
            throw $this->notReady($reason);
        }
    }

    /**
     * The copy's destroy takes what it holds, so a copy that holds uncommitted, untracked, stashed or other-branch work, or that cannot
     * be read, refuses the completion before it changes anything, as a cancel without discard does (TaskEnd). A completed group's
     * retry reads nothing: the completion that ended it read the copy.
     */
    private function assertCopyDiscardable(Task $group): void
    {
        $copy = TaskInstanceWorkspace::forGroup($group);
        if ($copy !== null) {
            TaskEnd::assertDiscardable($this->end->workspace($group, $copy->instance), discard: false);
        }
    }

    /**
     * A settling or waiting task with no subtask ends its open work with it, as a running task ends its open subtasks: no turn or check
     * runs, since cancelOpen() ended the task's Operations (docs/reference/tasks.md#a-task-with-no-subtask).
     */
    private static function endOpenWork(Task $group): void
    {
        $work = $group->work()->whereIn('status', [TaskStatus::Todo, TaskStatus::Running, TaskStatus::Reviewing])->lockForUpdate()->first();
        if (! $work instanceof Task) {
            return;
        }
        $work->checks()->where('status', TaskCheckStatus::Running)->update(['status' => TaskCheckStatus::Cancelled, 'finished_at' => now()]);
        $work->update(['status' => TaskStatus::Cancelled, 'completion_summary' => 'Cancelled by operator.']);
    }

    /** Remote stops precede the transaction; no subtask is ended unless the parent can end with it. */
    private function completeOpenSubtasks(Task $group, bool $carried): void
    {
        $this->execution->synchronized($group->id, function () use ($group, $carried): void {
            $open = [TaskStatus::Todo, TaskStatus::Running, TaskStatus::Reviewing];
            do {
                $stopped = [];
                foreach ($group->tasks()->whereIn('status', $open)->orderBy('id')->get() as $task) {
                    $stopped[$task->id] = $this->stop->snapshot($group, $task);
                    $this->stop->execute($group, $task);
                }

                $completed = DB::transaction(function () use ($group, $open, $stopped, $carried): bool {
                    $locked = Task::topLevel()->lockForUpdate()->findOrFail($group->id);
                    if ($locked->status === TaskGroupStatus::Completed) {
                        return true;
                    }
                    if (! in_array($locked->status, [TaskGroupStatus::Running, TaskGroupStatus::Reviewing], true)
                        || (! $carried && ! in_array($locked->watched_pr_completion, ['merged', 'closed'], true))) {
                        throw $this->notReady('status');
                    }
                    $tasks = $locked->tasks()->whereIn('status', $open)->orderBy('id')->lockForUpdate()->get();
                    $current = [];
                    foreach ($tasks as $task) {
                        $current[$task->id] = $this->stop->snapshot($locked, $task);
                    }
                    if ($current !== $stopped) {
                        return false;
                    }
                    foreach ($tasks as $task) {
                        $task->checks()->where('status', TaskCheckStatus::Running)
                            ->update(['status' => TaskCheckStatus::Cancelled, 'finished_at' => now()]);
                        $task->update([
                            'status' => TaskStatus::Cancelled,
                            'completion_summary' => 'Cancelled by operator.',
                        ]);
                    }
                    $locked->update([
                        'status' => TaskGroupStatus::Completed,
                        'settled_at' => $locked->settled_at ?? now(),
                    ]);

                    return true;
                });
            } while (! $completed);
        }, wait: false);
        $group->refresh()->load(['project', 'tasks', 'taskable']);
    }

    /** `$reason`: why a running copy group is not ready, as docs/cli/task/complete.mdx lists it. */
    private function notReady(string $reason = 'pull_request_not_ended'): ResourceOperationException
    {
        return new ResourceOperationException(
            errorCode: 'tasks.not_settling',
            message: __('The task group is not ready to complete.'),
            status: 409,
            details: ['reason' => $reason],
        );
    }

    /**
     * Removes the workspace. A manual complete that cannot remove it still finishes and returns false.
     * Merge cleanup rethrows so the group stays settling. A repeated complete retries at once.
     */
    private function removeOrFinish(Task $group, bool $finishWhenRemovalFails): bool
    {
        try {
            // Under the admission lock, so a tick cannot park the group's task VM while its workspace is removed.
            $this->execution->synchronized($group->id, fn () => $this->removeWorkspace($group), wait: false);
        } catch (Throwable $exception) {
            $this->workspace->recordFailure($group, $exception, replaceDirection: $finishWhenRemovalFails);
            if (! $finishWhenRemovalFails) {
                throw $exception;
            }

            return false;
        }

        return true;
    }

    /** Deletes the checkout; a refusal leaves the checkout and Instance for removeOrFinish to report. */
    private function removeWorkspace(Task $group): void
    {
        $instanceId = $group->taskable_id;

        $this->workspace->remove($group);

        $this->workspace->finishRemoval($group);

        if ($instanceId !== null && ! Instance::query()->whereKey($instanceId)->exists()) {
            $group->refresh();
            $group->taskable()->dissociate();
            $group->save();
        }
    }
}
