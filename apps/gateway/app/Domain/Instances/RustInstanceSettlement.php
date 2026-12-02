<?php

declare(strict_types=1);

namespace App\Domain\Instances;

use App\Domain\Instances\Environment\NativeInstanceEnvironmentImportProjection;
use App\Domain\Operations\OperationStatus;
use App\Models\Operation;
use App\Support\ValidatedData;
use Illuminate\Support\Carbon;
use Illuminate\Support\Facades\DB;
use RuntimeException;

/** Projects a committed Rust outcome before the durable subscriber acknowledges its delivery. */
final readonly class RustInstanceSettlement
{
    public function apply(int $id, string $kind): void
    {
        if ($kind === 'instance.env_import') {
            NativeInstanceEnvironmentImportProjection::applyEngine($id);

            return;
        }
        if (! in_array($kind, ['instance.complete', 'instance.unregister'], true)) {
            return;
        }
        DB::transaction(static function () use ($id, $kind): void {
            $operation = Operation::query()->lockForUpdate()->findOrFail($id);
            if ($operation->status->terminal()) {
                return;
            }
            $engine = $operation->state['engine'] ?? [];
            $started = $engine['started_ms'] ?? null;
            $finished = $engine['finished_ms'] ?? null;
            if ($finished === null) {
                return;
            }
            $outcome = ValidatedData::object($engine['instance_outcome'] ?? []);
            $status = ValidatedData::nullableString($outcome['status'] ?? null);
            if (! is_int($started) || ! is_int($finished) || $finished < $started
                || ! in_array($status, [OperationStatus::Succeeded->value, OperationStatus::Failed->value, OperationStatus::Cancelled->value], true)) {
                throw new RuntimeException('engine.instance_outcome_invalid');
            }
            $data = ['run_id' => 'engine-'.$operation->id, 'status' => $status,
                'started_at' => Carbon::createFromTimestampMs($started)->toIso8601ZuluString(),
                'finished_at' => Carbon::createFromTimestampMs($finished)->toIso8601ZuluString(),
                'error_code' => ValidatedData::nullableString($outcome['error_code'] ?? null),
                'result' => ValidatedData::object($outcome['result'] ?? [])];
            if ($kind === 'instance.complete') {
                app(InstanceCompleteProjection::class)->apply($operation, $data);
            } else {
                app(InstanceUnregisterProjection::class)->applyRust($operation, $data);
            }
        });
    }
}
