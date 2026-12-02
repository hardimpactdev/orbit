<?php

declare(strict_types=1);

namespace App\Domain\Projects;

use App\Actions\Operations\StartOperationAction;
use App\Domain\Engine\EngineRun;
use App\Domain\Engine\MachineBus;
use App\Domain\GitHub\GitHubRepository;
use App\Domain\Operations\OperationRunBudgets;
use App\Domain\Operations\OperationStore;
use App\Domain\Operations\OperationVersions;
use App\Domain\Tasks\TaskGroupStatus;
use App\Models\Operation;
use Illuminate\Support\Carbon;
use Illuminate\Support\Facades\DB;
use Throwable;

/** Binds the fulfilled weekly slot to the Rust worker in the admission transaction. */
final readonly class ProjectRustRoutine
{
    public const string Kind = 'project.routine';

    public function __construct(private StartOperationAction $start, private OperationStore $store, private MachineBus $bus) {}

    /** @param array<string, mixed> $input */
    public function admit(int $project, int $node, array $input, string $requestId): ?Operation
    {
        if (config()->string('orbit.rust_engine_socket') === ''
            || ! in_array(self::Kind, config()->array('orbit.engine.kinds'), true)
            || OperationVersions::admit(self::Kind) !== 1
            || ! $this->fulfilled($input)) {
            return null;
        }

        $operation = $this->start->execute(self::Kind, 'project', $project, $node, $input,
            'project-maintenance', $requestId, start: false);
        if (! $operation->wasRecentlyCreated) {
            return $operation;
        }

        $state = $operation->state ?? [];
        unset($state['swamp_start']);
        $state['swamp_run_id'] = EngineRun::runIdOf($operation->id);
        $operation->state = $state;
        $budget = OperationRunBudgets::seconds($operation);
        $state['engine'] = [
            'owner' => 'rust',
            'local_plan' => self::Kind,
            'start_pending' => true,
            'budget_seconds' => $budget,
            'deadline_ms' => (int) $operation->created_at->getPreciseTimestamp(3) + $budget * 1000,
        ];
        $this->store->change($operation, ['state' => $state]);
        DB::afterCommit(function () use ($operation): void {
            try {
                $this->bus->publishStart($operation->id);
            } catch (Throwable $exception) {
                report($exception);
            }
        });

        return $operation;
    }

    /** @param array<string, mixed> $input */
    private function fulfilled(array $input): bool
    {
        $project = $input['project'];
        $path = base_path('../../swamp/extensions/behaviors/operations/project-maintenance/projects.json');
        if (! is_file($path)) {
            return false;
        }
        $policy = file_get_contents($path);
        $configured = collect(json_decode($policy, true, flags: JSON_THROW_ON_ERROR))->firstWhere('projectId', $project['id']);
        $repository = GitHubRepository::fromOrigin($project['repository']);
        $expected = $configured === null ? null : GitHubRepository::fromOrigin($configured['repository']);
        if ($expected === null || $repository === null
            || str_ends_with($project['repository'], '/')
            || str_starts_with($project['repository'], 'ssh://')
            || strcasecmp($repository->owner.'/'.$repository->name, $expected->owner.'/'.$expected->name) !== 0
            || $configured['defaultBranch'] !== $project['default_branch'] || $configured['check'] !== $project['check']) {
            return false;
        }
        $monday = Carbon::parse($input['admitted_at'])->utc()->startOfWeek(Carbon::MONDAY)->toDateString();
        $marker = 'Swamp schedule: '.$project['id'].'-routine-'.$monday;

        foreach ($input['groups'] as $group) {
            if (in_array($group['status'], [TaskGroupStatus::Completed, TaskGroupStatus::Completed->value], true) && in_array($marker, preg_split('/\r?\n/', $group['brief'] ?? ''), true)) {
                return true;
            }
        }

        return false;
    }
}
