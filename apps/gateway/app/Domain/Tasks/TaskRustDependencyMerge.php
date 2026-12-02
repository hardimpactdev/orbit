<?php

declare(strict_types=1);

namespace App\Domain\Tasks;

use App\Domain\Engine\EngineRun;
use App\Domain\Engine\MachineBus;
use App\Domain\Operations\DirectOperation;
use App\Domain\Operations\OperationRunBudgets;
use App\Domain\Operations\OperationStore;
use App\Domain\Operations\OperationVersions;
use App\Domain\Shared\ResourceOperationException;
use App\Infrastructure\Engine\RustEngineWorker;
use App\Infrastructure\Swamp\NativeRunTimestamp;
use App\Infrastructure\Swamp\SwampCommandStep;
use App\Infrastructure\Swamp\SwampDispatch;
use App\Models\Operation;
use App\Support\ValidatedData;
use Illuminate\Support\Facades\DB;
use Throwable;

final readonly class TaskRustDependencyMerge
{
    public const string Kind = 'tasks.dependency_merge';

    public const string Workflow = 'operation-dependency-merge-read';

    private const string WorkflowId = '4822e726-4db4-4247-a400-97d45ab3f3cc';

    private const string Provider = 'dependency_merge_read_provider';

    public function __construct(private RustEngineWorker $worker, private OperationStore $store, private MachineBus $bus) {}

    public function enabled(): bool
    {
        return in_array(self::Kind, config()->array('orbit.engine.kinds'), true)
            && OperationVersions::admit(self::Kind) === 1 && $this->worker->supportsLocalPlan(self::Kind.'.r1')
            && app(SwampCommandStep::class)->hasWorkflow(self::WorkflowId, self::Workflow);
    }

    public function startProvider(Operation $operation): void
    {
        if (! $operation->wasRecentlyCreated) {
            return;
        }
        $state = $operation->state ?? [];
        $state[self::Provider] = true;
        $start = ValidatedData::object($state['swamp_start']);
        $state['swamp_start'] = [...$start, 'workflow' => self::Workflow];
        $this->store->change($operation, ['state' => $state]);
        app(SwampDispatch::class)->start($operation);
    }

    public static function ownsProvider(Operation $operation): bool
    {
        return $operation->kind === self::Kind && ($operation->state[self::Provider] ?? null) === true;
    }

    /** @param array<string,mixed> $data */
    public function qualified(Operation $operation, array $data): Operation
    {
        return DB::transaction(function () use ($operation, $data): Operation {
            $fresh = Operation::query()->lockForUpdate()->findOrFail($operation->id);
            if ($fresh->status->terminal() || ! self::ownsProvider($fresh)) {
                return $fresh;
            }
            $runId = ValidatedData::string($data['run_id']);
            app(DirectOperation::class)->assertRun($fresh, $runId);
            $result = ValidatedData::object($data['result'] ?? []);
            $identity = ValidatedData::object(json_decode(ValidatedData::string($result['dependency_identity']), true, flags: JSON_THROW_ON_ERROR));
            $baseCommit = $identity['base_commit'] ?? null;
            $merged = $identity['merged'] ?? null;
            $mergeSha = $identity['merge_sha'] ?? null;
            if (($identity['head'] ?? null) !== $fresh->input['head_sha']
                || ($identity['base'] ?? null) !== $fresh->input['default_branch']
                || ($identity['number'] ?? null) !== $fresh->input['pr_number']
                || ! is_string($baseCommit) || preg_match('/\A[a-f0-9]{40}\z/D', $baseCommit) !== 1
                || ! is_bool($merged) || ($merged && (! is_string($mergeSha) || preg_match('/\A[a-f0-9]{40}\z/D', $mergeSha) !== 1))) {
                throw new ResourceOperationException('operation.invalid_result', 'The dependency policy result names a different pull request head or base.', 422);
            }
            $started = NativeRunTimestamp::parse($data['started_at'] ?? null);
            $finished = NativeRunTimestamp::parse($data['finished_at'] ?? null);
            $deadline = OperationRunBudgets::deadline($fresh);
            if ($started === null || $finished === null || $deadline === null || $finished->lessThan($started)
                || $fresh->lock_key !== OperationStore::lockKey('task_group', $fresh->target_id)) {
                throw new ResourceOperationException('operation.invalid_result', 'The dependency policy run no longer owns its admitted group.', 422);
            }
            $state = $fresh->state ?? [];
            unset($state[self::Provider], $state['swamp_start']);
            $state['dependency_policy_run_id'] = $runId;
            $state['swamp_run_id'] = EngineRun::runIdOf($fresh->id);
            $state['engine'] = [
                'owner' => 'rust', 'local_plan' => self::Kind.'.r1', 'start_pending' => true,
                'base_ref' => $fresh->input['default_branch'], 'base_commit' => $baseCommit,
                ...($merged ? ['observed_merge_sha' => $mergeSha] : []),
                'deadline_ms' => (int) $deadline->getPreciseTimestamp(3), 'budget_seconds' => OperationRunBudgets::seconds($fresh),
            ];
            $this->store->change($fresh, ['state' => $state]);
            DB::afterCommit(function () use ($fresh): void {
                try {
                    $this->bus->publishStart($fresh->id);
                } catch (Throwable $exception) {
                    report($exception);
                }
            });

            return $fresh;
        });
    }
}
