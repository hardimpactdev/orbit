<?php

declare(strict_types=1);

namespace App\Data\Tasks;

use Spatie\LaravelData\Attributes\MapOutputName;
use Spatie\LaravelData\Data;
use Spatie\LaravelData\Mappers\SnakeCaseMapper;

/** One requirement a backlog task group has not met yet for moving to `todo`. */
#[MapOutputName(SnakeCaseMapper::class)]
final class TaskTodoReadinessIssueData extends Data
{
    public function __construct(
        public string $code,
        public string $message,
    ) {}
}
