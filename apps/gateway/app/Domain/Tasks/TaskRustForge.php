<?php

declare(strict_types=1);

namespace App\Domain\Tasks;

use App\Domain\Engine\Engine;
use App\Domain\Engine\RustLocalOperation;
use App\Domain\GitHub\GitHubApiException;
use App\Domain\GitHub\GitHubAppStore;
use App\Domain\GitHub\GitHubRepository;
use App\Domain\GitHub\GitHubTokenGrant;
use App\Domain\Operations\OperationKinds;
use App\Domain\Operations\OperationStore;
use App\Domain\Operations\OperationVersions;
use App\Domain\Shared\ResourceOperationException;
use App\Infrastructure\Engine\RustEngineWorker;
use App\Infrastructure\GitHub\HttpGitHubApi;
use App\Models\Operation;
use App\Models\Task;
use App\Support\ValidatedData;
use Illuminate\Support\Facades\Crypt;
use Illuminate\Support\Facades\DB;

/** Binds the local forge plan and grants its worker access to only the admitted repository. */
final readonly class TaskRustForge
{
    private const array Kinds = [OperationKinds::TasksPrReady, OperationKinds::TasksPrMerge, TaskRustDependencyMerge::Kind];

    public function __construct(
        private RustEngineWorker $worker,
        private RustLocalOperation $local,
        private GitHubAppStore $githubApp,
        private HttpGitHubApi $github,
        private TaskExecutionLock $execution,
        private OperationStore $store,
    ) {}

    public function selects(string $kind, Task $group, TaskPullRequestTarget $target, ?string $mode): bool
    {
        if (! in_array($kind, self::Kinds, true) || ! in_array($kind, config()->array('orbit.engine.kinds'), true)
            || $target->pull->fromFork || $target->pull->baseRef !== $group->project->default_branch
            || OperationVersions::admit($kind) !== 1 || $this->githubApp->credentials() === null) {
            return false;
        }
        // GitHub ready has no expected-head condition. Only use it where the configured repository
        // policy serializes head writers for these admitted automatic drafts.
        if ($kind === OperationKinds::TasksPrReady && ($mode !== 'automatic' || ! $target->pull->draft
            || ! in_array($target->repository->owner.'/'.$target->repository->name, config()->array('task_pull_requests.controlled_ready_repositories'), true))) {
            return false;
        }

        return $this->worker->supportsLocalPlan($kind.'.r1');
    }

    /** @param array<string,mixed> $input */
    public function admit(string $kind, Task $group, TaskPullRequestTarget $target, array $input, string $caller, string $request): Operation
    {
        return $this->local->admit(
            $kind, OperationKinds::TaskGroupTarget, $group->id, ValidatedData::integer($input['node_id']), $input,
            $request, $kind.'.r1', ['base_ref' => $target->pull->baseRef],
            OperationStore::lockKey(OperationKinds::TaskGroupTarget, $group->id), $caller,
        );
    }

    /** @param array<string,mixed> $engine */
    public static function binds(Operation $operation, array $engine): bool
    {
        return in_array($operation->kind, self::Kinds, true) && $operation->operation_version === 1
            && $operation->target_type === OperationKinds::TaskGroupTarget
            && ($operation->input['group_id'] ?? null) === $operation->target_id
            && ($operation->kind !== TaskRustDependencyMerge::Kind || is_string($operation->state['dependency_policy_run_id'] ?? null))
            && ($engine['local_plan'] ?? null) === $operation->kind.'.r1'
            && is_string($engine['base_ref'] ?? null) && $engine['base_ref'] !== ''
            && ($operation->status->terminal() || $operation->lock_key === OperationStore::lockKey(OperationKinds::TaskGroupTarget, $operation->target_id));
    }

    /** The NATS subscriber issues the write grant once for the durable local plan before handing it to Rust. */
    public function prepare(Operation $operation): void
    {
        $engine = $operation->state['engine'] ?? null;
        if (! is_array($engine) || ! self::binds($operation, ValidatedData::object($engine))) {
            return;
        }
        $this->execution->synchronized($operation->target_id, fn () => $this->grant($operation->refresh()));
    }

    private function grant(Operation $operation): void
    {
        $state = $operation->state ?? [];
        $engine = $state['engine'] ?? [];
        if (! is_array($engine) || ! self::binds($operation, ValidatedData::object($engine)) || $operation->status->terminal()
            || ($engine['start_pending'] ?? null) !== true || $operation->cancel_requested_at !== null
            || ! is_int($engine['deadline_ms'] ?? null) || Engine::nowMs() >= $engine['deadline_ms']
            || isset($engine['forge_grant']) || isset($engine['forge_grant_refused']) || isset($engine['observed_merge_sha'])) {
            return;
        }
        $group = Task::topLevel()->with('project')->find($operation->target_id);
        $repository = $group === null ? null : GitHubRepository::fromOrigin($group->project->repositoryUrl());
        $credentials = $this->githubApp->credentials();
        if ($repository === null || $credentials === null || $repository->owner.'/'.$repository->name !== ($operation->input['repository'] ?? null)
            || $group->project_id !== ($operation->input['project_id'] ?? null) || $group->project->default_branch !== $engine['base_ref']
            || $group->watched_pr_number !== ($operation->input['pr_number'] ?? null)) {
            $engine['forge_grant_refused'] = true;
        } elseif ($operation->kind === TaskRustDependencyMerge::Kind && ! $this->dependencyLineage($operation, $group)) {
            $engine['forge_grant_refused'] = true;
        } else {
            $permissions = ['pull_requests' => 'write'];
            if ($operation->kind !== OperationKinds::TasksPrReady) {
                $permissions['contents'] = 'write';
            }
            try {
                $grant = $this->github->scopedRepositoryToken($credentials, GitHubTokenGrant::from([
                    'repository' => $operation->input['repository'], 'permissions' => $permissions,
                ]));
                $engine['forge_grant'] = Crypt::encryptString($grant->reveal());
            } catch (GitHubApiException) {
                $engine['forge_grant_refused'] = true;
            }
        }

        // Retain a concurrently requested cancellation and any unrelated Operation fields so the
        // Rust worker can revoke a just-issued grant without starting the effect.
        DB::transaction(function () use ($operation, $engine): void {
            $current = Operation::query()->lockForUpdate()->findOrFail($operation->id);
            $state = $current->state ?? [];
            $state['engine'] = [...ValidatedData::object($state['engine']), ...array_intersect_key($engine, array_flip(['forge_grant', 'forge_grant_refused']))];
            $this->store->change($current, ['state' => $state], onlyWhileOpen: true);
        });
    }

    private function dependencyLineage(Operation $operation, Task $group): bool
    {
        try {
            $current = app(DependencyBatchMergeGuard::class)->lineage(
                $group, ValidatedData::integer($operation->input['publish_operation_id']), ValidatedData::string($operation->input['head_sha']),
            );
        } catch (ResourceOperationException) {
            return false;
        }

        return array_intersect_key($operation->input, $current) === $current;
    }
}
