<?php

declare(strict_types=1);

namespace App\Domain\Projects;

use App\Actions\Operations\StartOperationAction;
use App\Domain\GitHub\GitHubRepository;
use App\Domain\Tasks\TaskGroupStatus;
use App\Models\Operation;
use App\Support\ValidatedData;
use Illuminate\Support\Carbon;

/** Binds the fulfilled weekly slot to the Rust worker in the admission transaction. */
final readonly class ProjectRustRoutine
{
    public const string Kind = 'project.routine';

    public function __construct(private StartOperationAction $start, private ProjectRustSettlement $settlement) {}

    /** @param array<string, mixed> $input */
    public function admit(int $project, int $node, array $input, string $requestId): ?Operation
    {
        if (! $this->fulfilled($input) || ! ProjectRustSettlement::enabled(self::Kind)) {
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
        $project = ValidatedData::object($input['project']);
        $projectId = ValidatedData::integer($project['id']);
        $origin = ValidatedData::string($project['repository']);
        $path = base_path('../../swamp/extensions/behaviors/operations/project-maintenance/projects.json');
        if (! is_file($path) || ($policy = file_get_contents($path)) === false) {
            return false;
        }
        $entries = json_decode($policy, true, flags: JSON_THROW_ON_ERROR);
        if (! is_array($entries)) {
            return false;
        }
        $configured = collect($entries)->map(ValidatedData::object(...))->firstWhere('projectId', $projectId);
        $repository = GitHubRepository::fromOrigin($origin);
        $expected = $configured === null ? null : GitHubRepository::fromOrigin(ValidatedData::string($configured['repository']));
        if ($configured === null || $expected === null || $repository === null
            || str_ends_with($origin, '/') || str_starts_with($origin, 'ssh://')
            || strcasecmp($repository->owner.'/'.$repository->name, $expected->owner.'/'.$expected->name) !== 0
            || $configured['defaultBranch'] !== $project['default_branch'] || $configured['check'] !== $project['check']) {
            return false;
        }
        $monday = Carbon::parse(ValidatedData::string($input['admitted_at']))->utc()->startOfWeek(Carbon::MONDAY)->toDateString();
        $marker = 'Swamp schedule: '.$projectId.'-routine-'.$monday;
        $groups = $input['groups'];
        if (! is_array($groups)) {
            return false;
        }

        foreach ($groups as $group) {
            $group = ValidatedData::object($group);
            $brief = ValidatedData::nullableString($group['brief'] ?? null) ?? '';
            if (in_array($group['status'], [TaskGroupStatus::Completed, TaskGroupStatus::Completed->value], true)
                && in_array($marker, preg_split('/\r?\n/', $brief) ?: [], true)) {
                return true;
            }
        }

        return false;
    }
}
