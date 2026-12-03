<?php

declare(strict_types=1);

namespace App\Domain\Tasks;

use App\Domain\GitHub\GitHubApi;
use App\Domain\GitHub\GitHubApiException;
use App\Domain\GitHub\GitHubMergeQueueEntry;
use App\Domain\GitHub\GitHubPullRequest;
use App\Domain\GitHub\GitHubPullRequestState;
use App\Domain\GitHub\GitHubRepository;
use App\Domain\GitHub\RepositoryPullRequestAccess;
use App\Domain\Operations\OperationKinds;
use App\Domain\Operations\OperationStatus;
use App\Domain\Operations\OperationStore;
use App\Domain\Shared\ResourceOperationException;
use App\Models\Operation;
use App\Models\Task;
use App\Models\TaskPullRequestMergeQueue;
use Illuminate\Support\Facades\DB;

/**
 * Reconciles durable pending merge-queue entries against GitHub.
 * Distinguishes still queued, removed unmerged, moved head and confirmed merge,
 * and records confirmed merge completion on the Operation exactly once.
 */
final readonly class TaskPullRequestMergeQueueReconciler
{
    public function __construct(
        private RepositoryPullRequestAccess $access,
        private GitHubApi $github,
        private OperationStore $operations,
    ) {}

    /**
     * Reconciles all pending merge-queue records for the scheduled Gateway poll.
     *
     * @return list<array{operation: int, pr_number: int, status: string}>
     */
    public function reconcileAll(): array
    {
        $records = TaskPullRequestMergeQueue::query()
            ->where('status', TaskPullRequestMergeQueue::Pending)
            ->orderBy('id')
            ->get();

        $results = [];
        foreach ($records as $record) {
            try {
                $updated = $this->reconcile($record);
                $results[] = [
                    'operation' => $updated->operation_id,
                    'pr_number' => $updated->pr_number,
                    'status' => $updated->status,
                ];
            } catch (GitHubApiException $exception) {
                report($exception);
                $results[] = [
                    'operation' => $record->operation_id,
                    'pr_number' => $record->pr_number,
                    'status' => 'unreadable',
                ];
            }
        }

        return $results;
    }

    /**
     * Reconciles a pending merge-queue record for an Operation before cached replay returns it,
     * and enforces that the replayed Operation is scoped to the requested head SHA.
     */
    public function reconcileOperation(Operation $operation, string $head): Operation
    {
        if ($operation->kind !== OperationKinds::TasksPrMerge) {
            return $operation;
        }
        if (($operation->input['head_sha'] ?? null) !== $head) {
            throw new ResourceOperationException('tasks_pr.head_moved', 'The pull request head is not the admitted head.', 409);
        }
        $pending = TaskPullRequestMergeQueue::query()
            ->where('operation_id', $operation->id)
            ->where('status', TaskPullRequestMergeQueue::Pending)
            ->first();
        if (! $pending instanceof TaskPullRequestMergeQueue) {
            return $operation;
        }
        try {
            $this->reconcile($pending);
        } catch (GitHubApiException $exception) {
            report($exception);
            throw new ResourceOperationException('tasks_pr.github_unreadable', 'The Gateway could not read the pull request merge queue from GitHub.', 502);
        }

        return $operation->refresh();
    }

    /**
     * Reconciles any pending merge-queue record for a Task group before admission or the open-PR gate runs.
     * Returns the existing Operation when still pending on the admitted head or newly confirmed merged on that exact head.
     * Throws on head mismatch, removal, moved head, closed PR, or unreadable GitHub. Returns null when no pending record exists.
     */
    public function reconcileGroup(Task $group, string $head): ?Operation
    {
        $pending = TaskPullRequestMergeQueue::query()
            ->where('task_id', $group->id)
            ->where('status', TaskPullRequestMergeQueue::Pending)
            ->latest('id')
            ->first();
        if (! $pending instanceof TaskPullRequestMergeQueue) {
            return null;
        }
        try {
            $reconciled = $this->reconcile($pending);
        } catch (GitHubApiException $exception) {
            report($exception);
            throw new ResourceOperationException('tasks_pr.github_unreadable', 'The Gateway could not read the pull request merge queue from GitHub.', 502);
        }

        if ($reconciled->head_sha !== $head) {
            throw new ResourceOperationException('tasks_pr.head_moved', 'The pull request head is not the admitted head.', 409);
        }

        return match ($reconciled->status) {
            TaskPullRequestMergeQueue::Merged, TaskPullRequestMergeQueue::Pending => $reconciled->operation->refresh(),
            TaskPullRequestMergeQueue::Removed => throw new ResourceOperationException('tasks_pr.merge_queue_removed', 'The pull request was removed from the merge queue without merging.', 409),
            TaskPullRequestMergeQueue::HeadMoved => throw new ResourceOperationException('tasks_pr.head_moved', 'The pull request head moved from the admitted head.', 409),
            TaskPullRequestMergeQueue::Closed => throw new ResourceOperationException('tasks_pr.no_pull_request', 'The pull request is closed without merging.', 409),
            default => throw new ResourceOperationException('tasks_pr.merge_refused', 'The merge queue entry did not complete.', 409),
        };
    }

    /**
     * Reconciles one pending record against GitHub.
     *
     * @throws GitHubApiException
     */
    public function reconcile(TaskPullRequestMergeQueue $pending): TaskPullRequestMergeQueue
    {
        $operation = $pending->operation()->firstOrFail();
        if ($operation->status === OperationStatus::Cancelled) {
            $pending->update(['status' => TaskPullRequestMergeQueue::Cancelled, 'reconciled_at' => now()]);

            return $pending->refresh();
        }
        $repository = GitHubRepository::fromOrigin('https://github.com/'.$pending->repository);
        if (! $repository instanceof GitHubRepository) {
            throw GitHubApiException::unavailable();
        }
        $token = $this->access->reviewsToken($repository);
        $pull = $this->github->pullRequest($token, $repository, $pending->pr_number);

        $terminal = $this->reconcilePullState($pending, $pull);
        if ($terminal instanceof TaskPullRequestMergeQueue) {
            return $terminal;
        }

        $entry = $this->github->pullRequestMergeQueueEntry($token, $repository, $pending->pr_number);
        if ($entry instanceof GitHubMergeQueueEntry) {
            // PR head OID already matched admitted head above; mergeQueueEntry.headCommit may be GitHub's synthesized merge-group commit.
            return $this->keepPending($pending, $entry);
        }

        // Defer removal until enqueue is confirmed on GitHub (not while pre-dispatch / still running before receipt).
        $operation = $pending->operation()->firstOrFail();
        if ($pending->queue_entry_id === null && in_array($operation->status, [OperationStatus::Queued, OperationStatus::Running], true)) {
            $pending->update(['reconciled_at' => now()]);

            return $pending->refresh();
        }

        // Fresh GitHub read before declaring removal, to catch a merge that landed between the two reads.
        $freshPull = $this->github->pullRequest($token, $repository, $pending->pr_number);
        $freshTerminal = $this->reconcilePullState($pending, $freshPull);
        if ($freshTerminal instanceof TaskPullRequestMergeQueue) {
            return $freshTerminal;
        }

        return $this->fail($pending, TaskPullRequestMergeQueue::Removed, 'tasks_pr.merge_queue_removed');
    }

    /**
     * Handles non-open PR states and head moves. Returns null when the PR is still open on the admitted head.
     *
     * @throws GitHubApiException
     */
    private function reconcilePullState(TaskPullRequestMergeQueue $pending, GitHubPullRequest $pull): ?TaskPullRequestMergeQueue
    {
        if ($pull->state === GitHubPullRequestState::Merged) {
            if ($pull->headSha !== $pending->head_sha) {
                return $this->fail($pending, TaskPullRequestMergeQueue::HeadMoved, 'tasks_pr.head_moved');
            }
            if (! is_string($pull->mergeCommitSha) || preg_match('/\A[0-9a-f]{40}\z/D', $pull->mergeCommitSha) !== 1) {
                throw GitHubApiException::unavailable();
            }

            return $this->completeMerged($pending, $pull->mergeCommitSha);
        }

        if ($pull->headSha !== $pending->head_sha) {
            return $this->fail($pending, TaskPullRequestMergeQueue::HeadMoved, 'tasks_pr.head_moved');
        }

        if ($pull->state === GitHubPullRequestState::Closed) {
            return $this->fail($pending, TaskPullRequestMergeQueue::Closed, 'tasks_pr.no_pull_request');
        }

        return null;
    }

    private function completeMerged(TaskPullRequestMergeQueue $pending, string $mergeSha): TaskPullRequestMergeQueue
    {
        return DB::transaction(function () use ($pending, $mergeSha): TaskPullRequestMergeQueue {
            $locked = TaskPullRequestMergeQueue::query()->lockForUpdate()->findOrFail($pending->id);
            $operation = Operation::query()->lockForUpdate()->findOrFail($locked->operation_id);
            if ($locked->status !== TaskPullRequestMergeQueue::Pending || in_array($operation->status, [OperationStatus::Succeeded, OperationStatus::Cancelled], true)) {
                return $locked;
            }
            $now = now();
            $locked->update([
                'status' => TaskPullRequestMergeQueue::Merged,
                'merge_sha' => $mergeSha,
                'reconciled_at' => $now,
            ]);
            $this->operations->change($operation, [
                'status' => OperationStatus::Succeeded,
                'started_at' => $operation->started_at ?? $now,
                'finished_at' => $now,
                'lock_key' => null,
                'current_step' => null,
                'failed_step' => null,
                'error_code' => null,
                'result' => [
                    'pull_request_number' => $locked->pr_number,
                    'head_sha' => $locked->head_sha,
                    'merged' => true,
                    'merge_sha' => $mergeSha,
                    'queued' => true,
                ],
            ]);

            return $locked->refresh();
        });
    }

    private function keepPending(TaskPullRequestMergeQueue $pending, GitHubMergeQueueEntry $entry): TaskPullRequestMergeQueue
    {
        return DB::transaction(function () use ($pending, $entry): TaskPullRequestMergeQueue {
            $locked = TaskPullRequestMergeQueue::query()->lockForUpdate()->findOrFail($pending->id);
            $operation = Operation::query()->lockForUpdate()->findOrFail($locked->operation_id);
            if ($locked->status !== TaskPullRequestMergeQueue::Pending || in_array($operation->status, [OperationStatus::Succeeded, OperationStatus::Cancelled], true)) {
                return $locked;
            }
            $now = now();
            $locked->update([
                'queue_entry_id' => $entry->entryId ?? $locked->queue_entry_id,
                'reconciled_at' => $now,
            ]);
            $this->operations->change($operation, [
                'status' => OperationStatus::Waiting,
                'started_at' => $operation->started_at ?? $now,
                'finished_at' => null,
                'current_step' => null,
                'failed_step' => null,
                'error_code' => null,
                'result' => [
                    'pull_request_number' => $locked->pr_number,
                    'head_sha' => $locked->head_sha,
                    'merged' => false,
                    'queued' => true,
                    'queue_entry_id' => $entry->entryId ?? $locked->queue_entry_id,
                    'queue_state' => $entry->state,
                ],
            ]);

            return $locked->refresh();
        });
    }

    private function fail(TaskPullRequestMergeQueue $pending, string $queueStatus, string $errorCode): TaskPullRequestMergeQueue
    {
        return DB::transaction(function () use ($pending, $queueStatus, $errorCode): TaskPullRequestMergeQueue {
            $locked = TaskPullRequestMergeQueue::query()->lockForUpdate()->findOrFail($pending->id);
            $operation = Operation::query()->lockForUpdate()->findOrFail($locked->operation_id);
            if ($locked->status !== TaskPullRequestMergeQueue::Pending || in_array($operation->status, [OperationStatus::Succeeded, OperationStatus::Cancelled], true)) {
                return $locked;
            }
            $now = now();
            $locked->update([
                'status' => $queueStatus,
                'reconciled_at' => $now,
            ]);
            $this->operations->change($operation, [
                'status' => OperationStatus::Failed,
                'started_at' => $operation->started_at ?? $now,
                'finished_at' => $now,
                'lock_key' => null,
                'current_step' => null,
                'failed_step' => null,
                'error_code' => $errorCode,
                'result' => [
                    'pull_request_number' => $locked->pr_number,
                    'head_sha' => $locked->head_sha,
                    'merged' => false,
                    'queued' => false,
                    'state' => $queueStatus,
                    'error_code' => $errorCode,
                ],
            ]);

            return $locked->refresh();
        });
    }
}
