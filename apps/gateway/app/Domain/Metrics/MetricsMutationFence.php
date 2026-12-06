<?php

declare(strict_types=1);

namespace App\Domain\Metrics;

use App\Domain\Nodes\RoleName;
use App\Domain\Operations\OperationStatus;
use App\Domain\Shared\ResourceOperationException;
use App\Models\Operation;

final class MetricsMutationFence
{
    public const string LockKey = 'metrics:role';

    /** Call under the Gateway's SQLite writer reservation before reading or mutating the singleton role. */
    public static function assertAvailable(): void
    {
        // Generic mutations keep their Node lock. Their persisted role intent also holds this singleton fence.
        if (Operation::query()
            ->where(fn ($query) => $query->where('lock_key', self::LockKey)
                ->orWhere(fn ($query) => $query->whereIn('status', OperationStatus::openValues())
                    ->where(fn ($query) => $query->whereIn('kind', ['metrics.enable', 'metrics.disable', 'metrics.credentials_reset', 'metrics.exporter_enable', 'metrics.exporter_disable'])
                        ->orWhere(fn ($query) => $query->whereIn('kind', ['node.role_add', 'node.role_converge', 'node.role_remove', 'node.role_relocate'])
                            ->where('input->role', RoleName::Metrics->value)))))
            ->exists()) {
            throw new ResourceOperationException('operation.target_busy', 'Another Metrics Operation holds the role or its credential.', 409);
        }
    }
}
