<?php

declare(strict_types=1);

namespace App\Models;

use App\Domain\Instances\ContainerServer;
use App\Domain\Instances\DefaultInstanceName;
use App\Domain\Projects\ProjectCode;
use App\Domain\Projects\ProjectSourceAccess;
use App\Domain\Projects\ProjectType;
use App\Domain\Shared\ResourceOperationException;
use App\Domain\SourceControl\GitRepositoryIdentity;
use App\Domain\Tasks\TaskPrMode;
use App\Support\ValidatedData;
use Carbon\CarbonImmutable;
use Illuminate\Database\Eloquent\Collection;
use Illuminate\Database\Eloquent\Model;
use Illuminate\Database\Eloquent\Relations\BelongsTo;
use Illuminate\Database\Eloquent\Relations\HasMany;
use Illuminate\Database\Eloquent\Relations\HasOne;
use SensitiveParameter;

/**
 * @property int $id
 * @property string $name
 * @property string $code
 * @property string $slug
 * @property ProjectType $type
 * @property string|null $repository_url
 * @property string|null $repository_identity
 * @property int|null $node_id
 * @property ProjectSourceAccess $source_access
 * @property string|null $default_branch
 * @property string|null $root
 * @property string|null $task_check
 * @property string|null $task_implementer_provider
 * @property string|null $task_implementer_model
 * @property string|null $task_implementer_effort
 * @property string|null $task_reviewer_provider
 * @property string|null $task_reviewer_model
 * @property string|null $task_reviewer_effort
 * @property bool $nested_fleet
 * @property list<string> $engine_composed The kinds whose composed plan the Project runs (EngineKinds::composes).
 * @property bool $default_auto_deploy
 * @property ContainerServer $container_server
 * @property bool $task_workspace_routed
 * @property bool $review_and_merge
 * @property TaskPrMode|null $task_pr_mode
 * @property string|null $merge_check
 * @property bool $maintenance
 * @property string|null $php_version
 * @property bool|null $is_laravel
 * @property string|null $source_profile_error
 * @property CarbonImmutable|null $source_facts_captured_at
 * @property-read Collection<int, Task> $tasks
 * @property-read ProjectEnvironmentTemplate|null $environmentTemplate
 * @property-read Instance|null $defaultInstance
 * @property-read Node|null $node
 * @property-read int $instances_count Set only by withCount('instances').
 */
final class Project extends Model
{
    /** @var array<string, mixed> */
    #[\Override]
    protected $attributes = [
        'nested_fleet' => false,
        'default_auto_deploy' => true,
        'container_server' => 'conn',
        'type' => 'laravel-app',
        'source_access' => 'github_app',
        'review_and_merge' => false,
        'maintenance' => false,
        'engine_composed' => '[]',
    ];

    /** @var list<string> */
    #[\Override]
    protected $fillable = ['name', 'code', 'slug', 'type', 'repository_url', 'source_access', 'default_branch', 'root', 'task_check', 'task_implementer_provider', 'task_implementer_model', 'task_implementer_effort', 'task_reviewer_provider', 'task_reviewer_model', 'task_reviewer_effort', 'task_workspace_routed', 'nested_fleet', 'engine_composed', 'default_auto_deploy', 'container_server', 'review_and_merge', 'task_pr_mode', 'merge_check', 'maintenance', 'php_version', 'is_laravel', 'source_profile_error', 'source_facts_captured_at', 'node_id'];

    /** @var list<string> */
    #[\Override]
    protected $hidden = ['repository_identity'];

    protected static function booted(): void
    {
        self::creating(static function (self $project): void {

            $used = ValidatedData::stringList(self::query()->pluck('code')->all());
            $project->code = ProjectCode::validate($project->code ?? ProjectCode::suggest($project->slug, $used));
            $project->repository_identity = $project->repository_url === null ? null : GitRepositoryIdentity::derive($project->repository_url);
        });
    }

    public static function findByRepositoryOrigin(#[SensitiveParameter] string $repository): ?self
    {
        return self::query()
            ->where('repository_identity', GitRepositoryIdentity::derive($repository))
            ->first();
    }

    /** @return BelongsTo<Node, $this> */
    public function node(): BelongsTo
    {
        return $this->belongsTo(Node::class);
    }

    /**
     * The repository that every checkout, branch, Instance and Task of this Project reads. A generic Project has none, so
     * each of those paths refuses it here, before it writes anything (projects.md#generic-projects).
     */
    public function repositoryUrl(): string
    {
        if ($this->repository_url === null) {
            throw new ResourceOperationException('project.repository_required', "Project [{$this->slug}] is generic and has no repository.", 409);
        }

        return $this->repository_url;
    }

    /** @return HasMany<Instance, $this> */
    public function instances(): HasMany
    {
        return $this->hasMany(Instance::class);
    }

    /** @return HasOne<Instance, $this> */
    public function defaultInstance(): HasOne
    {
        return $this->hasOne(Instance::class)->where('name', DefaultInstanceName::Name);
    }

    /** @return HasMany<Route, $this> */
    public function routes(): HasMany
    {
        return $this->hasMany(Route::class);
    }

    /** @return HasMany<ProcessDefinition, $this> */
    public function processDefinitions(): HasMany
    {
        return $this->hasMany(ProcessDefinition::class);
    }

    /** @return HasMany<ScheduleDefinition, $this> */
    public function scheduleDefinitions(): HasMany
    {
        return $this->hasMany(ScheduleDefinition::class);
    }

    /** @return HasMany<ProjectUpdate, $this> */
    public function updates(): HasMany
    {
        return $this->hasMany(ProjectUpdate::class);
    }

    /** @return HasOne<ProjectEnvironmentTemplate, $this> */
    public function environmentTemplate(): HasOne
    {
        return $this->hasOne(ProjectEnvironmentTemplate::class);
    }

    /** @return HasMany<Task, $this> */
    public function tasks(): HasMany
    {
        return $this->hasMany(Task::class)->topLevel();
    }

    public function isWebServing(): bool
    {
        return $this->type->isWebServing();
    }

    /**
     * ADR 0203: whether Orbit reviews every push of this Project's tasks, reviews incoming pull requests,
     * and merges reviewed green heads. The switch needs a merge check and the GitHub App.
     */
    public function reviewsAndMerges(): bool
    {
        return $this->review_and_merge && $this->mergeCheckName() !== null
            && $this->source_access === ProjectSourceAccess::GitHubApp;
    }

    /**
     * The merge check that each task handoff must pass in CI on its push ([Handoff CI](/reference/tasks#handoff-ci)),
     * or null. Only a review-and-merge Project runs handoff CI, because Orbit owns that Project's CI.
     */
    public function handoffCheckName(): ?string
    {
        return $this->reviewsAndMerges() ? $this->mergeCheckName() : null;
    }

    public function mergeCheckName(): ?string
    {
        $name = $this->merge_check;

        return is_string($name) && trim($name) !== '' ? trim($name) : null;
    }

    public function taskCheckCommand(): ?string
    {
        $command = $this->task_check;

        return is_string($command) && trim($command) !== '' ? trim($command) : null;
    }

    /** @return array<string, string> */
    protected function casts(): array
    {
        return [
            'type' => ProjectType::class,
            'source_access' => ProjectSourceAccess::class,
            'task_workspace_routed' => 'boolean',
            'nested_fleet' => 'boolean',
            'engine_composed' => 'array',
            'default_auto_deploy' => 'boolean',
            'container_server' => ContainerServer::class,
            'review_and_merge' => 'boolean',
            'task_pr_mode' => TaskPrMode::class,
            'maintenance' => 'boolean',
            'is_laravel' => 'boolean',
            'source_facts_captured_at' => 'immutable_datetime',
        ];
    }
}
