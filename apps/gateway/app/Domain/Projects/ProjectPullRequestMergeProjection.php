<?php

declare(strict_types=1);

namespace App\Domain\Projects;

use App\Domain\GitHub\GitHubApi;
use App\Domain\GitHub\GitHubApiException;
use App\Domain\GitHub\GitHubPullRequestState;
use App\Domain\GitHub\GitHubRepository;
use App\Domain\GitHub\RepositoryPullRequestAccess;
use App\Domain\Operations\DirectOperation;
use App\Domain\Operations\DirectOperationProjection;
use App\Domain\Operations\NativeOperationProjection;
use App\Domain\Operations\OperationStore;
use App\Domain\Tasks\TaskPullRequestMergeProjection;
use App\Infrastructure\Swamp\NativeRunResult;
use App\Models\Operation;
use App\Support\ValidatedData;
use Illuminate\Support\Arr;
use Illuminate\Support\Facades\DB;

/** The native run guards and performs the squash. Rust can settle its verified success after token cleanup. */
final readonly class ProjectPullRequestMergeProjection implements DirectOperationProjection, NativeOperationProjection
{
    public function __construct(private TaskPullRequestMergeProjection $stock, private ProjectRustSettlement $settlement) {}

    public function input(Operation $operation): array
    {
        return $this->stock->input($operation);
    }

    public function native(Operation $operation): bool
    {
        return true;
    }

    public function apply(Operation $operation, array $data): Operation
    {
        $ambiguous = $this->ambiguousSquash($operation, $data);

        return DB::transaction(function () use ($operation, $data, $ambiguous): Operation {
            $operation = Operation::query()->lockForUpdate()->findOrFail($operation->id);
            if ($operation->status->terminal() || ProjectRustSettlement::hasCompletedProvider($operation)) {
                return $operation;
            }
            if ($this->ownsProvider($operation) && ($ambiguous !== null || ($data['status'] ?? null) === 'succeeded')) {
                app(DirectOperation::class)->assertRun($operation, ValidatedData::string($data['run_id']));
                $outcome = $ambiguous;
                if ($outcome === null) {
                    $native = ValidatedData::object($data['result'] ?? []);
                    $receipt = ValidatedData::object(json_decode(ValidatedData::string($native['pr_receipt']), true, flags: JSON_THROW_ON_ERROR));
                    $result = $this->stock->succeeded($operation, $receipt);
                    $outcome = ['status' => 'squashed', 'sha' => $result['merge_sha']];
                }
                if ($this->settlement->completed($operation, $data, 'project_pr_merge', [
                    'project_id' => $operation->target_id,
                    'repository' => $operation->input['repository'],
                    'pr_number' => $operation->input['pr_number'],
                    'head_sha' => $operation->input['head_sha'],
                    'outcome' => $outcome,
                ])) {
                    return $operation;
                }
            }

            if ($ambiguous !== null) {
                $data['status'] = 'succeeded';
                $data['error_code'] = null;
                $data['failure'] = null;
                $result = $this->stock->succeeded($operation, [
                    'merged' => true, 'sha' => $ambiguous['readback']['merge_commit_sha'],
                ]);

                return app(DirectOperation::class)->project($operation, $data, $result);
            }

            return $this->stock->apply($operation, $data);
        });
    }

    private function ownsProvider(Operation $operation): bool
    {
        return ! $operation->status->terminal()
            && ($operation->state[ProjectRustSettlement::Provider] ?? null) === true
            && $operation->lock_key === OperationStore::lockKey('project', $operation->target_id);
    }

    /**
     * The native timeout can lose the response to a PUT that committed. Read the original target using a
     * repository read grant after token cleanup has completed. The read never issues another PUT.
     *
     * @param  array<string, mixed>  $data
     * @return array{status: 'ambiguous', readback: array{repository: string, number: int, head_sha: string, merged: true, merge_commit_sha: string}}|null
     */
    private function ambiguousSquash(Operation $operation, array $data): ?array
    {
        if ($operation->status->terminal() || ProjectRustSettlement::hasCompletedProvider($operation)
            || $operation->lock_key !== OperationStore::lockKey('project', $operation->target_id)
            || ($data['status'] ?? null) !== 'failed') {
            return null;
        }
        $result = ValidatedData::object($data['result'] ?? []);
        if (Arr::get($result, 'steps.Enqueue or squash on expected head.exit_code') !== 124
            || NativeRunResult::stepStatus($result, 'Clean up the token') !== 'succeeded') {
            return null;
        }
        app(DirectOperation::class)->assertRun($operation, ValidatedData::string($data['run_id']));
        $base = $operation->state['project_merge_base'] ?? null;
        $name = ValidatedData::string($operation->input['repository']);
        $repository = GitHubRepository::fromOrigin('https://github.com/'.$name);
        if ($repository === null || ! is_string($base)) {
            return null;
        }
        $number = ValidatedData::integer($operation->input['pr_number']);
        $head = ValidatedData::string($operation->input['head_sha']);
        try {
            $token = app(RepositoryPullRequestAccess::class)->reviewsToken($repository);
            $pull = app(GitHubApi::class)->pullRequest($token, $repository, $number);
        } catch (GitHubApiException) {
            return null;
        }
        if ($pull->baseRef !== $base || $pull->fromFork || $pull->headSha !== $head || $pull->state !== GitHubPullRequestState::Merged
            || ! is_string($pull->mergeCommitSha) || preg_match('/\A[0-9a-f]{40}\z/D', $pull->mergeCommitSha) !== 1) {
            return null;
        }

        return ['status' => 'ambiguous', 'readback' => [
            'repository' => $name, 'number' => $number, 'head_sha' => $head,
            'merged' => true, 'merge_commit_sha' => $pull->mergeCommitSha,
        ]];
    }
}
