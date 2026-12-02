<?php

declare(strict_types=1);

namespace App\Data\Tasks;

use Spatie\LaravelData\Attributes\MapOutputName;
use Spatie\LaravelData\Data;
use Spatie\LaravelData\Mappers\SnakeCaseMapper;

/** One non-blocking advisory warning on a backlog task group's brief or deliverables. */
#[MapOutputName(SnakeCaseMapper::class)]
final class TaskTodoReadinessWarningData extends Data
{
    public function __construct(
        public string $code,
        public string $message,
    ) {}
}
