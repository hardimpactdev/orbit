<?php

declare(strict_types=1);

namespace App\Domain\Projects;

use App\Actions\Operations\StartOperationAction;
use App\Domain\GitHub\GitHubRepository;
use App\Domain\Tasks\TaskGroupStatus;
use App\Models\Operation;
use Illuminate\Support\Carbon;

/** Binds the fulfilled weekly slot to the Rust worker in the admission transaction. */
final readonly class ProjectRustRoutine
{
    public const string Kind = 'project.routine';

    public function __construct(private StartOperationAction $start, private ProjectRustSettlement $settlement) {}

    /** @param array<string, mixed> $input */
    public function admit(int $project, int $node, array $input, string $requestId): ?Operation
    {
        if (! ProjectRustSettlement::enabled(self::Kind)
            || ! $this->fulfilled($input)) {
            return null;
        }

        $operation = $this->start->execute(self::Kind, 'project', $project, $node, $input,
            'project-maintenance', $requestId, start: false);
        if (! $operation->wasRecentlyCreated) {
            return $operation;
        }

        $this->settlement->bind($operation);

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
