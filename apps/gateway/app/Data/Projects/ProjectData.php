<?php

declare(strict_types=1);

namespace App\Data\Projects;

use App\Domain\Instances\ContainerServer;
use App\Domain\Projects\ProjectSourceAccess;
use App\Domain\Projects\ProjectType;
use App\Domain\Tasks\TaskPrMode;
use App\Models\Project;
use Spatie\LaravelData\Attributes\MapOutputName;
use Spatie\LaravelData\Data;
use Spatie\LaravelData\Mappers\SnakeCaseMapper;

#[MapOutputName(SnakeCaseMapper::class)]
final class ProjectData extends Data
{
    /** @param list<string> $engineComposed the kinds whose composed plan the Project runs (EngineKinds::composes) */
    public function __construct(
        public int $id,
        public string $name,
        public string $slug,
        public string $code,
        public ProjectType $type,
        public ?string $repositoryUrl,
        public ProjectSourceAccess $sourceAccess,
        public ?string $defaultBranch,
        public ?string $root,
        public ?string $taskCheck,
        public bool $taskWorkspaceRouted,
        public bool $reviewAndMerge = false,
        public ?string $mergeCheck = null,
        public ?string $phpVersion = null,
        public ?bool $isLaravel = null,
        public bool $maintenance = false,
        public bool $nestedFleet = false,
        public array $engineComposed = [],
        public ?string $taskImplementerProvider = null,
        public ?string $taskImplementerModel = null,
        public ?string $taskImplementerEffort = null,
        public ?string $taskReviewerProvider = null,
        public ?string $taskReviewerModel = null,
        public ?string $taskReviewerEffort = null,
        public ?TaskPrMode $taskPrMode = null,
        public bool $defaultAutoDeploy = true,
        public ContainerServer $containerServer = ContainerServer::Conn,
        public ?int $nodeId = null,
    ) {}

    public static function fromModel(Project $project): self
    {
        return new self(
            id: $project->id,
            name: $project->name,
            slug: $project->slug,
            code: $project->code,
            type: $project->type,
            repositoryUrl: $project->repository_url,
            sourceAccess: $project->source_access,
            defaultBranch: $project->default_branch,
            root: $project->root,
            taskCheck: $project->taskCheckCommand(),
            taskWorkspaceRouted: $project->task_workspace_routed,
            reviewAndMerge: $project->review_and_merge,
            mergeCheck: $project->mergeCheckName(),
            phpVersion: $project->php_version,
            isLaravel: $project->is_laravel,
            maintenance: $project->maintenance,
            nestedFleet: $project->nested_fleet,
            engineComposed: $project->engine_composed,
            taskImplementerProvider: $project->task_implementer_provider,
            taskImplementerModel: $project->task_implementer_model,
            taskImplementerEffort: $project->task_implementer_effort,
            taskReviewerProvider: $project->task_reviewer_provider,
            taskReviewerModel: $project->task_reviewer_model,
            taskReviewerEffort: $project->task_reviewer_effort,
            taskPrMode: $project->task_pr_mode,
            defaultAutoDeploy: $project->default_auto_deploy,
            containerServer: $project->container_server,
            nodeId: $project->node_id,
        );
    }
}
