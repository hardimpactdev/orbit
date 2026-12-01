<?php

declare(strict_types=1);

namespace Orbit\Sdk\Responses\Tasks;

/**
 * Inline readiness check for whether a backlog task group can move to `todo`.
 */
final readonly class TaskTodoReadinessResponse
{
    /** @param  list<array{code: string, message: string}>  $issues */
    public function __construct(
        public bool $ready,
        public array $issues,
    ) {}

    /** Null once the group has left `backlog` or on a Gateway before `todo_readiness` shipped. */
    public static function fromGatewayData(mixed $data, string $requestId): ?self
    {
        if (! is_array($data)) {
            return null;
        }

        $ready = $data['ready'] ?? null;
        $rawIssues = $data['issues'] ?? null;
        if (! is_bool($ready) || ! is_array($rawIssues) || ! array_is_list($rawIssues)) {
            throw TaskFields::invalid('task todo readiness', $requestId);
        }

        $issues = [];
        foreach ($rawIssues as $item) {
            if (! is_array($item) || ! is_string($item['code'] ?? null) || ! is_string($item['message'] ?? null)) {
                throw TaskFields::invalid('task todo readiness', $requestId);
            }
            $issues[] = ['code' => $item['code'], 'message' => $item['message']];
        }

        return new self(ready: $ready, issues: $issues);
    }

    /** @return array{ready: bool, issues: list<array{code: string, message: string}>} */
    public function toArray(): array
    {
        return [
            'ready' => $this->ready,
            'issues' => $this->issues,
        ];
    }
}
