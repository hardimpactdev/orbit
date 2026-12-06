<?php

declare(strict_types=1);

namespace App\Actions\Metrics;

use App\Domain\Engine\RustLocalOperation;
use App\Domain\Metrics\MetricsMutationFence;
use App\Domain\Operations\OperationIdempotency;
use App\Domain\Shared\ResourceOperationException;
use App\Models\Operation;
use Illuminate\Support\Facades\DB;

/**
 * The Rust Gateway's metrics family admits a credential reset and runs it on the Metrics Node's executor
 * (docs/reference/gateway-engine.md). PHP keeps only the replay of an admitted reset and the fence check: a request
 * that reaches PHP instead of the Rust family has no executor path here and records nothing.
 */
final readonly class AdmitMetricsCredentialResetAction
{
    public function execute(): Operation
    {
        $kind = RustLocalOperation::MetricsCredentialReset;
        if (($existing = app(OperationIdempotency::class)->replay($kind)) !== null) {
            return $existing;
        }

        return DB::transaction(function () use ($kind): Operation {
            if (($existing = app(OperationIdempotency::class)->replay($kind)) !== null) {
                return $existing;
            }
            MetricsMutationFence::assertAvailable();

            throw new ResourceOperationException('metrics.executor_unavailable',
                'The Metrics Node cannot run the credential reset on its executor.', 409);
        });
    }
}
