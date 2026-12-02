<?php

declare(strict_types=1);

namespace App\Domain\Metrics;

use App\Domain\Operations\OperationStatus;
use App\Domain\Shared\ResourceOperationException;
use App\Models\Operation;

final class MetricsMutationFence
{
    public const string LockKey = 'metrics:role';

    /** Call under the Gateway's SQLite writer reservation before reading or mutating the singleton role. */
    public static function assertAvailable(): void
    {
        if (Operation::query()
            ->whereIn('kind', ['metrics.enable', 'metrics.disable', 'metrics.credentials_reset'])
            ->where(fn ($query) => $query->whereIn('status', OperationStatus::openValues())->orWhere('lock_key', self::LockKey))
            ->exists()) {
            throw new ResourceOperationException('operation.target_busy', 'Another Metrics Operation holds the role or its credential.', 409);
        }
    }
}
