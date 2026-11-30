<?php

declare(strict_types=1);

namespace Orbit\Sdk\Requests\Projects;

use Orbit\Sdk\GatewayRequest;
use Orbit\Sdk\Requests\Tasks\TaskAgentsInput;
use Orbit\Sdk\Responses\Projects\ProjectResponse;
use Saloon\Contracts\Body\HasBody;
use Saloon\Enums\Method;
use Saloon\Http\Response;
use Saloon\Traits\Body\HasJsonBody;

final class UpdateProjectRequest extends GatewayRequest implements HasBody
{
    use HasJsonBody;

    #[\Override]
    protected Method $method = Method::PATCH;

    public function __construct(
        private readonly int $projectId,
        private readonly ?string $type = null,
        private readonly ?string $slug = null,
        #[\SensitiveParameter]
        private readonly ?string $repositoryUrl = null,
        private readonly ?string $defaultBranch = null,
        private readonly ?string $root = null,
        private readonly ?string $taskCheck = null,
        private readonly bool $taskCheckProvided = false,
        private readonly ?string $sourceAccess = null,
        private readonly ?bool $taskWorkspaceRouted = null,
        private readonly ?string $mergeCheck = null,
        private readonly bool $mergeCheckProvided = false,
        private readonly ?string $name = null,
        private readonly ?TaskAgentsInput $taskAgents = null,
        private readonly ?string $taskPrMode = null,
        private readonly bool $taskPrModeProvided = false,
        private readonly ?bool $defaultAutoDeploy = null,
        /** `t3` or `conn`: the server of the Project's containers that Orbit reserves after the change; null leaves it. */
        private readonly ?string $containerServer = null,
        /** @var list<string>|null the Operation kinds whose composed plan the Project runs; `[]` clears them and null leaves them. */
        private readonly ?array $engineComposed = null,
    ) {}

    public function resolveEndpoint(): string
    {
        return "/api/v1/projects/{$this->projectId}";
    }

    public function createDtoFromResponse(#[\SensitiveParameter] Response $response): ProjectResponse
    {
        return ProjectResponse::fromGatewayData($this->unwrapData($response), $this->successRequestId($response));
    }

    /** @return array<string, mixed> */
    protected function defaultBody(): array
    {
        return array_filter(
            [
                'name' => $this->name,
                'type' => $this->type,
                'slug' => $this->slug,
                'repository_url' => $this->repositoryUrl,
                'source_access' => $this->sourceAccess,
                'default_branch' => $this->defaultBranch,
                'root' => $this->root,
                ...($this->taskCheckProvided ? ['task_check' => $this->taskCheck] : []),
                ...($this->taskWorkspaceRouted === null ? [] : ['task_workspace_routed' => $this->taskWorkspaceRouted]),
                ...($this->mergeCheckProvided ? ['merge_check' => $this->mergeCheck] : []),
                ...($this->taskPrModeProvided ? ['task_pr_mode' => $this->taskPrMode] : []),
                ...($this->defaultAutoDeploy === null ? [] : ['default_auto_deploy' => $this->defaultAutoDeploy]),
                'container_server' => $this->containerServer,
                'engine_composed' => $this->engineComposed,
            ],
            static fn (mixed $value, string $key): bool => in_array($key, ['task_check', 'task_workspace_routed', 'merge_check', 'task_pr_mode', 'default_auto_deploy'], true) || $value !== null,
            ARRAY_FILTER_USE_BOTH,
        ) + ($this->taskAgents?->toArray('task_') ?? []);
    }
}
