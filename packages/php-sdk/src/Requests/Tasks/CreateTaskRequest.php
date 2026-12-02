<?php

declare(strict_types=1);

namespace Orbit\Sdk\Requests\Tasks;

use Orbit\Sdk\GatewayRequest;
use Orbit\Sdk\Responses\Tasks\SubtaskResponse;
use Orbit\Sdk\Responses\Tasks\TaskGroupResponse;
use Saloon\Contracts\Body\HasBody;
use Saloon\Enums\Method;
use Saloon\Http\Response;
use Saloon\Traits\Body\HasStringBody;

final class CreateTaskRequest extends GatewayRequest implements HasBody
{
    use HasStringBody;

    #[\Override]
    protected Method $method = Method::POST;

    /**
     * @param  list<SubtaskInput>|null  $subtasks
     * @param  list<array<string, mixed>>|null  $deliverables
     */
    public function __construct(
        private readonly ?int $projectId,
        private readonly string $title,
        private readonly string $brief,
        private readonly ?string $status = null,
        private readonly ?array $subtasks = null,
        private readonly ?bool $preview = null,
        private readonly ?string $orchestration = null,
        private readonly ?bool $currentRecipe = null,
        private readonly ?string $review = null,
        private readonly ?int $parentId = null,
        private readonly ?array $deliverables = null,
        private readonly ?TaskAgentsInput $agents = null,
        private readonly ?string $prMode = null,
        private readonly ?int $issue = null,
        private readonly ?string $mode = null,
    ) {}

    public function resolveEndpoint(): string
    {
        return '/api/v1/tasks';
    }

    /** @return array<string, string> */
    protected function defaultHeaders(): array
    {
        return ['Content-Type' => 'application/json'];
    }

    public function createDtoFromResponse(#[\SensitiveParameter] Response $response): TaskGroupResponse|SubtaskResponse
    {
        $data = $this->unwrapData($response);

        return ($data['parent_id'] ?? null) === null
            ? TaskGroupResponse::fromGatewayData($data, $this->successRequestId($response))
            : SubtaskResponse::fromGatewayData($data, $this->successRequestId($response));
    }

    protected function defaultBody(): string
    {
        $body = array_filter(
            [
                'project_id' => $this->projectId,
                'parent_id' => $this->parentId,
                'title' => $this->title,
                'brief' => $this->brief,
                'deliverables' => $this->deliverables,
                'status' => $this->status,
                'mode' => $this->mode,
                'preview' => $this->preview,
                'current_recipe' => $this->currentRecipe,
                'review' => $this->review,
                'pr_mode' => $this->prMode,
                'issue' => $this->issue,
                'orchestration' => $this->orchestration,
                'subtasks' => $this->subtasks === null ? null : array_map(static fn (SubtaskInput $task): array => $task->toArray(), $this->subtasks),
            ],
            static fn (mixed $value): bool => $value !== null,
        ) + ($this->agents?->toArray() ?? []);

        return json_encode($body, JSON_THROW_ON_ERROR);
    }
}
