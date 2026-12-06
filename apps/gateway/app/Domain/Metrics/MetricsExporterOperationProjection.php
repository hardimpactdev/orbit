<?php

declare(strict_types=1);

namespace App\Domain\Metrics;

use App\Domain\Engine\EngineRun;
use App\Domain\Operations\DirectOperation;
use App\Domain\Operations\DirectOperationProjection;
use App\Domain\Operations\DirectOperationReceiptProjection;
use App\Domain\Operations\OperationStatus;
use App\Infrastructure\Engine\RustReceiptPlan;
use App\Models\Operation;
use App\Support\ValidatedData;
use Illuminate\Support\Facades\DB;
use RuntimeException;

final readonly class MetricsExporterOperationProjection implements DirectOperationProjection, DirectOperationReceiptProjection
{
    public function __construct(private DirectOperation $direct) {}

    public function input(Operation $operation): array
    {
        return ['intent' => $operation->input];
    }

    /** The settled Rust receipt plan of an exporter enable: the same result the Swamp run projected. */
    public function applyReceipt(Operation $operation): void
    {
        DB::transaction(function () use ($operation): void {
            $current = Operation::query()->lockForUpdate()->findOrFail($operation->id);
            if ($current->status->terminal() || ! RustReceiptPlan::owns($current)) {
                return;
            }
            $engine = ValidatedData::object($current->state['engine'] ?? []);
            $outcome = ValidatedData::object($engine['receipt_outcome'] ?? []);
            $status = $outcome['status'] ?? null;
            if ($current->lock_key !== MetricsMutationFence::LockKey
                || ! in_array($status, ['succeeded', 'failed', 'cancelled'], true)
                || ! is_int($engine['started_ms'] ?? null) || ! is_int($engine['finished_ms'] ?? null)) {
                throw new RuntimeException('metrics.receipt_outcome_invalid');
            }

            $this->apply($current, [
                ...(new EngineRun($current->id, [], $engine['started_ms'], $engine['finished_ms']))->times(),
                'status' => $status,
                'error_code' => match (true) {
                    ($outcome['timed_out'] ?? null) === true => 'operation.timed_out',
                    $status === 'failed' => 'operation.native_failed',
                    default => null,
                },
            ]);
        });
    }

    public function apply(Operation $operation, array $data): Operation
    {
        $result = $data['status'] === OperationStatus::Succeeded->value
            ? ['node_id' => $operation->input['exporter_node_id'], 'status' => $operation->input['enabled'] ? 'enabled' : 'disabled',
                'preference_only' => $operation->input['runtime'] === null]
            : ['error_code' => $data['error_code'] ?? null];

        return $this->direct->project($operation, $data, $result);
    }
}
