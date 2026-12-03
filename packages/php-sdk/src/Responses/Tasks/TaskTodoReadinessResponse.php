<?php

declare(strict_types=1);

namespace Orbit\Sdk\Responses\Tasks;

/**
 * Inline readiness check for whether a backlog task group can move to `todo`.
 */
final readonly class TaskTodoReadinessResponse
{
    /**
     * @param  list<array{code: string, message: string}>  $issues
     * @param  list<array{code: string, message: string}>  $warnings
     */
    public function __construct(
        public bool $ready,
        public array $issues,
        public array $warnings = [],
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

        $issues = self::parseItems($rawIssues, $requestId);

        // Older Gateways omit `warnings`; treat a missing key as an empty list.
        $warnings = [];
        if (array_key_exists('warnings', $data) && $data['warnings'] !== null) {
            if (! is_array($data['warnings']) || ! array_is_list($data['warnings'])) {
                throw TaskFields::invalid('task todo readiness', $requestId);
            }
            $warnings = self::parseItems($data['warnings'], $requestId);
        }

        return new self(ready: $ready, issues: $issues, warnings: $warnings);
    }

    /** @return array{ready: bool, issues: list<array{code: string, message: string}>, warnings: list<array{code: string, message: string}>} */
    public function toArray(): array
    {
        return [
            'ready' => $this->ready,
            'issues' => $this->issues,
            'warnings' => $this->warnings,
        ];
    }

    /**
     * @param  list<mixed>  $rawItems
     * @return list<array{code: string, message: string}>
     */
    private static function parseItems(array $rawItems, string $requestId): array
    {
        $items = [];
        foreach ($rawItems as $item) {
            if (! is_array($item) || ! is_string($item['code'] ?? null) || ! is_string($item['message'] ?? null)) {
                throw TaskFields::invalid('task todo readiness', $requestId);
            }
            $items[] = ['code' => $item['code'], 'message' => $item['message']];
        }

        return $items;
    }
}
