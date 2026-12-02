<?php

declare(strict_types=1);

namespace App\Domain\Analytics;

use App\Domain\Engine\EngineRun;
use App\Domain\Operations\DirectOperation;
use App\Domain\Operations\DirectOperationProjection;
use App\Domain\Operations\DirectOperationReceiptProjection;
use App\Domain\Operations\OperationStatus;
use App\Domain\Operations\OperationStore;
use App\Domain\Shared\LifecycleStatus;
use App\Infrastructure\Engine\RustReceiptPlan;
use App\Models\Node;
use App\Models\Operation;
use App\Models\Process;
use App\Support\ValidatedData;
use Illuminate\Support\Arr;
use Illuminate\Support\Facades\DB;
use RuntimeException;

final readonly class AnalyticsUpdateProjection implements DirectOperationProjection, DirectOperationReceiptProjection
{
    public function __construct(private DirectOperation $direct, private AnalyticsRoleSettingsRepository $settings) {}

    public function input(Operation $operation): array
    {
        return ['intent' => Arr::except($operation->input, ['execution_secrets']), 'execution_secrets' => $operation->input['execution_secrets']];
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
            $processId = ValidatedData::integer($current->input['process_id'] ?? null);
            if ($current->lock_key !== OperationStore::lockKey('process', $processId)
                || ! in_array($status, ['succeeded', 'failed', 'cancelled'], true)
                || ! is_int($engine['started_ms'] ?? null) || ! is_int($engine['finished_ms'] ?? null)) {
                throw new RuntimeException('analytics.receipt_outcome_invalid');
            }

            $this->apply($current, [
                ...(new EngineRun($current->id, [], $engine['started_ms'], $engine['finished_ms']))->times(),
                'status' => $status,
                'error_code' => match (true) {
                    ($outcome['timed_out'] ?? null) === true => 'operation.timed_out',
                    $status === 'failed' => 'analytics.update_failed',
                    default => null,
                },
            ]);
        });
    }

    public function apply(Operation $operation, array $data): Operation
    {
        $status = OperationStatus::from(ValidatedData::string($data['status']));
        $result = [];
        if ($status === OperationStatus::Succeeded) {
            $result = ['ready' => true, 'version' => $operation->input['version'], 'previous_version' => $operation->input['previous_version']];
        } elseif ($status === OperationStatus::Failed) {
            $result = ['error_code' => ValidatedData::nullableString($data['error_code'] ?? null)];
            $observation = ValidatedData::object($data['result'] ?? []);
            if (is_bool($observation['rolled_back'] ?? null)) {
                $result['rolled_back'] = $observation['rolled_back'];
            }
        }

        return DB::transaction(function () use ($operation, $data, $status, $result): Operation {
            $operation->refresh();
            $terminal = $operation->status->terminal();
            $projected = $this->direct->project($operation, $data, $result);
            if ($terminal) {
                return $projected;
            }
            if ($status === OperationStatus::Succeeded) {
                $process = Process::query()->findOrFail(ValidatedData::integer($projected->input['process_id']));
                $version = ValidatedData::string($projected->input['version']);
                $after = ValidatedData::object($projected->input['after']);
                $process->update(['runtime_config' => [...$process->runtime_config, 'image' => PlausibleProcess::IMAGE.':v'.$version,
                    'command' => $after['command'],
                    'volumes' => $after['mounts']],
                    'status' => LifecycleStatus::Active, 'failed_step' => null, 'error_code' => null]);
                $this->settings->storeVersion(Node::query()->findOrFail($projected->node_id), $version);
            }
            if ($status === OperationStatus::Failed && ($result['rolled_back'] ?? null) === false) {
                Process::query()->findOrFail(ValidatedData::integer($projected->input['process_id']))
                    ->update(['status' => LifecycleStatus::Failed, 'failed_step' => null, 'error_code' => $result['error_code']]);
            }

            return $projected;
        });
    }
}
