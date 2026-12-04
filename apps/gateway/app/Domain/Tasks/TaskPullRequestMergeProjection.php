<?php

declare(strict_types=1);

namespace App\Domain\Tasks;

use App\Domain\Operations\DirectOperation;
use App\Domain\Operations\OperationStatus;
use App\Domain\Shared\ResourceOperationException;
use App\Models\Operation;
use App\Models\TaskPullRequestMergeQueue;
use App\Support\ValidatedData;

/** The merge step: the PR was squashed into its base branch or enqueued in its merge queue on the admitted head. */
final readonly class TaskPullRequestMergeProjection extends TaskPullRequestProjection
{
    #[\Override]
    public function apply(Operation $operation, array $data): Operation
    {
        // Once an enqueue Operation is already waiting with a pending queue record, GitHub owns its state;
        // replaying any older Swamp receipt (succeeded, failed or interrupted) must preserve waiting and its GitHub state.
        if (($operation->input['merge_mode'] ?? 'squash') === 'enqueue'
            && $operation->status === OperationStatus::Waiting
            && TaskPullRequestMergeQueue::query()
                ->where('operation_id', $operation->id)
                ->where('status', TaskPullRequestMergeQueue::Pending)
                ->exists()) {
            return $operation;
        }

        $status = OperationStatus::from(ValidatedData::string($data['status']));
        if ($status === OperationStatus::Succeeded) {
            $native = ValidatedData::object($data['result'] ?? []);
            $receipt = ValidatedData::object(json_decode(ValidatedData::string($native['pr_receipt']), true, flags: JSON_THROW_ON_ERROR));
            if ($this->isEnqueue($operation, $receipt)) {
                $result = $this->enqueueResult($operation, $receipt);
                $data['status'] = OperationStatus::Waiting->value;
                $data['result'] = $result;
                if (is_string($result['queue_entry_id'] ?? null)) {
                    TaskPullRequestMergeQueue::query()
                        ->where('operation_id', $operation->id)
                        ->where('status', TaskPullRequestMergeQueue::Pending)
                        ->update(['queue_entry_id' => $result['queue_entry_id']]);
                }

                return app(DirectOperation::class)->project($operation, $data, $result);
            }
        }

        return parent::apply($operation, $data);
    }

    public function succeeded(Operation $operation, array $receipt): array
    {
        if (($operation->input['merge_mode'] ?? 'squash') === 'enqueue') {
            throw new ResourceOperationException('operation.invalid_result', 'An enqueued pull request requires GitHub merge confirmation before completing.', 422);
        }
        $sha = $receipt['sha'] ?? null;
        if (($receipt['merged'] ?? null) !== true || ! is_string($sha) || preg_match('/\A[0-9a-f]{40}\z/D', $sha) !== 1) {
            throw new ResourceOperationException('operation.invalid_result', 'The native receipt does not show a merged PR with its merge commit.', 422);
        }

        return ['pull_request_number' => $operation->input['pr_number'], 'head_sha' => $operation->input['head_sha'], 'merged' => true, 'merge_sha' => $sha];
    }

    /** @param array<string, mixed> $receipt */
    private function isEnqueue(Operation $operation, array $receipt): bool
    {
        return ($operation->input['merge_mode'] ?? 'squash') === 'enqueue'
            || ($receipt['queued'] ?? null) === true;
    }

    /**
     * @param  array<string, mixed>  $receipt
     * @return array<string, mixed>
     */
    private function enqueueResult(Operation $operation, array $receipt): array
    {
        if (($receipt['queued'] ?? null) !== true) {
            throw new ResourceOperationException('operation.invalid_result', 'The native receipt does not show an enqueued pull request.', 422);
        }
        $state = $receipt['queue_state'] ?? ($receipt['state'] ?? 'QUEUED');
        $entryId = is_string($receipt['queue_entry_id'] ?? null) && $receipt['queue_entry_id'] !== ''
            ? $receipt['queue_entry_id']
            : (is_string($receipt['entry_id'] ?? null) && $receipt['entry_id'] !== '' ? $receipt['entry_id'] : null);
        $headSha = is_string($receipt['head_sha'] ?? null) ? $receipt['head_sha'] : null;

        if (! is_string($state) || $state === '') {
            throw new ResourceOperationException('operation.invalid_result', 'The native enqueue receipt is missing its queue state.', 422);
        }
        if ($headSha !== null && $headSha !== $operation->input['head_sha']) {
            throw new ResourceOperationException('operation.invalid_result', 'The native enqueue receipt does not name the admitted head.', 422);
        }

        return [
            'pull_request_number' => $operation->input['pr_number'],
            'head_sha' => $operation->input['head_sha'],
            'merged' => false,
            'queued' => true,
            'queue_entry_id' => $entryId,
            'queue_state' => $state,
        ];
    }

    protected function codes(): array
    {
        return ['tasks_pr.merge_refused', 'tasks_pr.merge_queue_removed'];
    }

    protected function stepCodes(): array
    {
        return [
            'Enqueue or squash on expected head' => 'tasks_pr.merge_refused',
            'Squash on expected head' => 'tasks_pr.merge_refused',
            'Enqueue on expected head' => 'tasks_pr.merge_refused',
        ];
    }

    protected function fallback(): string
    {
        return 'tasks_pr.merge_refused';
    }
}
