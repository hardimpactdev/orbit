<?php

declare(strict_types=1);

namespace App\Data\Tasks;

use Spatie\LaravelData\Attributes\MapOutputName;
use Spatie\LaravelData\Data;
use Spatie\LaravelData\Mappers\SnakeCaseMapper;

/** Inline readiness check for whether a backlog task group can move to `todo`. */
#[MapOutputName(SnakeCaseMapper::class)]
final class TaskTodoReadinessData extends Data
{
    /**
     * @param  list<TaskTodoReadinessIssueData>  $issues
     * @param  list<TaskTodoReadinessWarningData>  $warnings
     */
    public function __construct(
        public bool $ready,
        public array $issues,
        public array $warnings = [],
    ) {}
}
