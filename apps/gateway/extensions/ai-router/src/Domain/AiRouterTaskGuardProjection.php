<?php

declare(strict_types=1);

namespace Orbit\Extensions\AiRouter\Domain;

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

/**
 * A succeeded guard run records the origin the guard serves; its end checks proved it refuses a source outside its sources. A succeeded
 * forwarder run records the forwarder's origin instead, which containers on its Node call.
 */
final readonly class AiRouterTaskGuardProjection implements DirectOperationProjection, DirectOperationReceiptProjection
{
    public function input(Operation $operation): array
    {
        return ['intent' => ValidatedData::object($operation->input['intent']), 'execution_secrets' => ValidatedData::object($operation->input['execution_secrets'])];
    }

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
            if (! in_array($current->kind, [RustAiRouterTaskGuardAdmission::Kind, AiRouterModelForwarder::Kind], true)
                || $current->lock_key === null
                || data_get($engine, 'receipt_plan.fence') !== $current->lock_key
                || ! in_array($status, ['succeeded', 'failed', 'cancelled'], true)
                || ! is_int($engine['started_ms'] ?? null) || ! is_int($engine['finished_ms'] ?? null)) {
                throw new RuntimeException('ai_router.receipt_outcome_invalid');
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
        $status = OperationStatus::from(ValidatedData::string($data['status']));
        $result = match ($status) {
            OperationStatus::Succeeded => ['origin' => $this->origin(ValidatedData::object($operation->input['intent']))],
            OperationStatus::Failed, OperationStatus::Interrupted => ['error_code' => ValidatedData::nullableString($data['error_code'] ?? null)],
            default => [],
        };

        return app(DirectOperation::class)->project($operation, $data, $result);
    }

    /** @param array<string, mixed> $intent */
    private function origin(array $intent): string
    {
        return ValidatedData::string(isset($intent['forwarder']) ? ValidatedData::object($intent['forwarder'])['origin'] : $intent['origin']);
    }
}
