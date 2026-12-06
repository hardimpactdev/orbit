<?php

declare(strict_types=1);

namespace App\Domain\Metrics;

use App\Domain\Engine\EngineRun;
use App\Domain\Nodes\NodeRolePublicationState;
use App\Domain\Nodes\RoleName;
use App\Domain\Operations\DirectOperation;
use App\Domain\Operations\DirectOperationProjection;
use App\Domain\Operations\DirectOperationReceiptProjection;
use App\Domain\Routes\RouteExecutionProof;
use App\Domain\Settings\SettingRepository;
use App\Domain\Settings\SettingScope;
use App\Domain\Settings\SettingScopeType;
use App\Domain\Shared\LifecycleStatus;
use App\Domain\Shared\ResourceOperationException;
use App\Infrastructure\Engine\RustReceiptPlan;
use App\Infrastructure\Metrics\NativeMetricsCredentialManager;
use App\Infrastructure\Swamp\SwampCommandStep;
use App\Models\NodeRole;
use App\Models\Operation;
use App\Support\ValidatedData;
use Illuminate\Support\Facades\DB;
use RuntimeException;

final readonly class MetricsRoleProjection implements DirectOperationProjection, DirectOperationReceiptProjection
{
    public function input(Operation $operation): array
    {
        $secrets = [];
        if ($operation->input['enabled']) {
            $password = app(SettingRepository::class)->get(new SettingScope(SettingScopeType::Node, ValidatedData::integer($operation->node_id)), NativeMetricsCredentialManager::ActivePasswordKey);
            if (! is_string($password) || $password === '') {
                throw new ResourceOperationException('metrics.credentials_missing', 'The admitted Grafana credential is missing.', 409);
            }
            $secrets['password'] = app(SwampCommandStep::class)->executionCopy('orbit-control-inputs', 'metrics-role-operation-'.$operation->id, $password);
        }

        return ['intent' => $operation->input, 'execution_secrets' => $secrets];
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
            if ($current->kind === 'metrics.enable' && $status === 'succeeded' && ($engine['metrics_enable_phase'] ?? null) !== 'settled') {
                return;
            }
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
        if (! in_array($data['status'] ?? null, ['succeeded', 'failed', 'cancelled', 'interrupted'], true)) {
            throw new ResourceOperationException('operation.result_invalid', 'Metrics projects terminal native results only.', 422);
        }

        return DB::transaction(function () use ($operation, $data): Operation {
            $operation->refresh();
            if ($operation->status->terminal()) {
                return app(DirectOperation::class)->project($operation, $data, $operation->result ?? []);
            }
            $intent = $operation->input;
            $assignment = NodeRole::query()->whereKey($intent['assignment_id'])->where('node_id', $operation->node_id)->where('role', RoleName::Metrics)->firstOrFail();
            $success = $data['status'] === 'succeeded';
            if ($success) {
                foreach (RouteExecutionProof::objects($intent['fleet'] ?? []) as $exporter) {
                    if ($exporter['enabled'] === false && ($exporter['package_owned'] ?? false) === true) {
                        app(ExporterPackageOwnership::class)->forget(ValidatedData::integer($exporter['exporter_node_id']));
                    }
                }
                $certificates = ValidatedData::object($intent['certificates']);
                foreach (RouteExecutionProof::objects($certificates['leaves']) as $leaf) {
                    app(NodeRolePublicationState::class)->record($certificates, 'certificates_published', ValidatedData::integer($leaf['node_id']));
                }
                foreach (RouteExecutionProof::objects($certificates['withdrawals']) as $leaf) {
                    app(NodeRolePublicationState::class)->record($certificates, 'withdrawal_started', ValidatedData::integer($leaf['node_id']));
                }
                if ($intent['enabled']) {
                    $assignment->markConvergenceActive();
                } else {
                    if ($intent['purge_data']) {
                        app(MetricsCredentialManager::class)->purge($assignment->node);
                    }
                    $assignment->delete();
                }
            } else {
                $assignment->update(['status' => LifecycleStatus::Failed, 'failed_step' => $intent['enabled'] ? 'converge:operation' : 'remove:operation', 'error_code' => $data['error_code'] ?? 'operation.native_failed']);
            }

            return app(DirectOperation::class)->project($operation, $data, $success ? ['node_id' => $operation->node_id, 'ready' => true, 'status' => $intent['enabled'] ? 'active' : 'removed', 'publication_cleanup' => $intent['enabled'] ? null : 'cleaned'] : ['error_code' => $data['error_code'] ?? 'operation.native_failed']);
        });
    }
}
