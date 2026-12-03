<?php

declare(strict_types=1);

namespace App\Domain\Processes;

use App\Models\Process;
use Illuminate\Container\Attributes\Tag;

final readonly class ProcessRemovalGuards
{
    /** @param iterable<ProcessRemovalGuard> $guards */
    public function __construct(#[Tag(ProcessRemovalGuard::class)] private iterable $guards) {}

    public function check(Process $process): void
    {
        foreach ($this->guards as $guard) {
            $guard->assertRemovable($process);
        }
    }
}
