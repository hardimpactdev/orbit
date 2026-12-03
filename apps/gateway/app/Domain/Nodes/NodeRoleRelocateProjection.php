<?php

declare(strict_types=1);

namespace App\Domain\Nodes;

use App\Data\Nodes\NodeData;
use App\Domain\Broadcasting\RecordEventBroadcaster;
use App\Domain\Broadcasting\RecordEventType;
use App\Domain\Engine\EngineRun;
use App\Domain\Operations\DirectOperation;
use App\Domain\Operations\DirectOperationProjection;
use App\Domain\Operations\DirectOperationReceiptProjection;
use App\Domain\Operations\OperationStatus;
use App\Domain\Settings\SettingRepository;
use App\Domain\Settings\SettingScope;
use App\Domain\Settings\SettingScopeType;
use App\Domain\Shared\LifecycleStatus;
use App\Domain\Shared\ResourceOperationException;
use App\Domain\WebSocket\WebSocketServerCredentials;
use App\Infrastructure\Engine\RustReceiptPlan;
use App\Infrastructure\Metrics\NativeMetricsCredentialManager;
use App\Infrastructure\Swamp\NativeRunResult;
use App\Infrastructure\Swamp\SwampCommandStep;
use App\Infrastructure\WebSocket\WebSocketEnvironmentRenderer;
use App\Infrastructure\WebSocket\WebSocketFootprint;
use App\Models\Node;
use App\Models\NodeRole;
use App\Models\Operation;
use App\Models\WebSocketRuntime;
use App\Support\ValidatedData;
use Illuminate\Support\Facades\DB;

/** Records the native relocation result. The run owns every Node effect; this writes Gateway state only. */
final readonly class NodeRoleRelocateProjection implements DirectOperationProjection, DirectOperationReceiptProjection
{
    public const string EndCheck = 'Confirm the move';

    public const string SourceStep = 'Remove from the source';

    public const string RouteStep = 'Route the private domain';

    public const string DnsStep = 'Publish the role DNS';

    /**
     * An Ingress move cancelled before its run never configured the target, and the source still serves: the source keeps the role.
     * A `--from` retry keeps the target, because its earlier run may have switched private DNS. Runs in the cancelling transaction,
     * before the terminal status frees the Route publication hold.
     */
    public static function cancelledBeforeRun(Operation $operation): void
    {
        $relocate = ValidatedData::object($operation->input['_relocate'] ?? []);
        if ($operation->kind !== 'node.role_relocate' || ($relocate['role'] ?? null) !== RoleName::Ingress->value || ($relocate['retry'] ?? false) === true) {
            return;
        }
        $assignment = NodeRole::query()->lockForUpdate()->whereKey(ValidatedData::integer($relocate['assignment_id']))
            ->where('node_id', ValidatedData::integer($relocate['target_node_id']))->first();
        if ($assignment === null) {
            return;
        }
        $assignment->update(['node_id' => ValidatedData::integer($relocate['source_node_id'])]);
        $assignment->markConvergenceActive();
    }

    /** Ingress steps that run before private DNS switches; the source still serves alone when one of them fails. */
    public const array IngressPreparationSteps = ['Probe the Process backends', 'Apply the Ingress role', 'Publish the Caddy sites', 'Probe the Router hop',
        'Check the public certificates', 'Check the certificate answers'];

    /** The role's secrets go to the vault as execution copies; the inputs carry only their names. */
    public function input(Operation $operation): array
    {
        $intent = ValidatedData::object($operation->input['intent'] ?? []);
        $targetId = ValidatedData::integer($intent['target_node_id']);
        $target = new SettingScope(SettingScopeType::Node, $targetId);
        $settings = app(SettingRepository::class);
        $steps = app(SwampCommandStep::class);
        $secrets = [];
        if ($intent['role'] === RoleName::Metrics->value) {
            $password = $settings->get($target, NativeMetricsCredentialManager::ActivePasswordKey);
            if (! is_string($password) || $password === '') {
                throw new ResourceOperationException('metrics.credentials_missing', 'The admitted Grafana credential is missing.', 409);
            }
            $secrets['password'] = $steps->executionCopy('orbit-control-inputs', 'metrics-role-operation-'.$operation->id, $password);
        }
        if ($intent['role'] === RoleName::WebSocket->value) {
            $appKey = $settings->get($target, WebSocketFootprint::SettingKeyAppKeyLaravel);
            $registry = WebSocketRuntime::query()->where('node_id', $targetId)->where('slot', 'default')->where('required', true)->first();
            if (! is_string($appKey) || $appKey === '' || ! $registry instanceof WebSocketRuntime) {
                throw new ResourceOperationException('websocket.credentials_missing', 'The admitted Reverb credentials are missing.', 409);
            }
            $environment = app(WebSocketEnvironmentRenderer::class)->render(new WebSocketServerCredentials($appKey, $registry->id, $registry->registry_token),
                ValidatedData::integer(ValidatedData::object($intent['websocket'])['port']));
            $secrets['websocket_env'] = $steps->executionCopy('orbit-control-inputs', 'node-role-relocate-operation-'.$operation->id, $environment);
        }

        return ['intent' => $intent, 'execution_secrets' => $secrets];
    }

    public function applyReceipt(Operation $operation): void
    {
        DB::transaction(function () use ($operation): void {
            $current = Operation::query()->lockForUpdate()->findOrFail($operation->id);
            if ($current->status->terminal() || ! RustReceiptPlan::owns($current)) {
                return;
            }
            $engine = ValidatedData::object($current->state['engine'] ?? null);
            $outcome = ValidatedData::object($engine['receipt_outcome']);
            $status = ValidatedData::string($outcome['status']);
            $step = is_string($outcome['failed_step']) ? $outcome['failed_step'] : '';
            $failedStep = match (true) {
                str_starts_with($step, 'target-backend-') => self::IngressPreparationSteps[0],
                str_starts_with($step, 'target-router-') => self::IngressPreparationSteps[3],
                str_starts_with($step, 'target-public-tls-') => self::IngressPreparationSteps[4],
                str_starts_with($step, 'prepare-caddy-') => self::IngressPreparationSteps[2],
                str_starts_with($step, 'target-') => self::IngressPreparationSteps[1],
                str_starts_with($step, 'dns-') => self::DnsStep,
                str_starts_with($step, 'source-'), str_starts_with($step, 'withdraw-caddy-') => self::SourceStep,
                default => 'operation',
            };
            $times = (new EngineRun($current->id, [], ValidatedData::integer($engine['started_ms']),
                ValidatedData::integer($engine['finished_ms'])))->times();
            if ($status === 'cancelled' && ($outcome['published'] ?? null) === false) {
                self::cancelledBeforeRun($current);
                app(DirectOperation::class)->project($current, [...$times, 'status' => $status], []);

                return;
            }
            $succeeded = $status === 'succeeded';
            $code = match (true) {
                $succeeded => null,
                ($outcome['timed_out'] ?? null) === true => 'operation.timed_out',
                default => $outcome['error_code'] ?? 'operation.native_failed',
            };
            $steps = $succeeded ? [self::EndCheck => ['status' => 'succeeded']] : [$failedStep => ['status' => 'failed']];
            if (($outcome['dns_started'] ?? null) === true) {
                $steps[self::DnsStep] ??= ['status' => 'succeeded'];
            }
            $this->project($current, [...$times, 'status' => $status, 'error_code' => $code,
                'result' => ['steps' => $steps, 'summary' => ['failed_steps' => $succeeded ? [] : [$failedStep]]],
                ...($status === 'failed' ? ['failure' => ['failed_step' => $failedStep, 'stderr_recorded' => false]] : []),
            ], $status === 'cancelled' && ($outcome['dns_started'] ?? null) === false);
        });
    }

    public function apply(Operation $operation, array $data): Operation
    {
        return $this->project($operation, $data, false);
    }

    /** @param array<string, mixed> $data */
    private function project(Operation $operation, array $data, bool $cancelledBeforeDns): Operation
    {
        $status = OperationStatus::from(ValidatedData::string($data['status'] ?? ''));
        if (! $status->terminal()) {
            throw new ResourceOperationException('operation.result_invalid', 'Role relocation projects terminal native results only.', 422);
        }

        return DB::transaction(function () use ($operation, $data, $status, $cancelledBeforeDns): Operation {
            $operation->setRawAttributes(Operation::query()->whereKey($operation->id)->lockForUpdate()->firstOrFail()->getAttributes(), true);
            $terminal = $operation->status->terminal();
            $intent = ValidatedData::object($operation->input['intent']);
            $raw = ValidatedData::object($data['result'] ?? []);
            $succeeded = $status === OperationStatus::Succeeded && NativeRunResult::stepStatus($raw, self::EndCheck) === 'succeeded';
            $summary = ValidatedData::object($raw['summary'] ?? ['failed_steps' => []]);
            $failedSteps = ValidatedData::stringList($summary['failed_steps'] ?? []);
            $failedStep = $failedSteps[0] ?? 'operation';
            $errorCode = is_string($data['error_code'] ?? null) ? $data['error_code'] : 'operation.native_failed';
            $followUps = [];
            if ($this->routeFailed($raw)) {
                $followUps[] = 'The Node does not route the private domain to Orbit VPN DNS yet. Run `orbit node:role:add '
                    .ValidatedData::integer($intent['target_node_id']).' gateway --converge`.';
            }
            if (is_string($intent['metrics_converge'] ?? null)) {
                $followUps[] = "Metrics still scrapes the former sites. Run `orbit node:role:add {$intent['metrics_converge']} metrics --converge`.";
            }
            $ingress = $intent['role'] === RoleName::Ingress->value;
            // An Ingress move that failed before private DNS switched never sent traffic to the target, and the source still serves.
            // A retry never restores: its earlier run may have switched private DNS to the target already.
            $retry = (ValidatedData::object($operation->input['_relocate'] ?? [])['retry'] ?? false) === true;
            $restored = ! $succeeded && $ingress && ! $retry && ! $this->dnsSwitched($raw)
                && ($cancelledBeforeDns || array_any(self::IngressPreparationSteps, static fn (string $step): bool => str_starts_with($failedStep, $step)));
            // After private DNS switched, a failed source removal leaves the target serving: it stays the active Ingress.
            $cleanupFailed = ! $succeeded && $ingress && $failedStep === self::SourceStep;
            $result = $succeeded
                ? ['node_id' => $intent['target_node_id'], 'source_node_id' => $intent['source_node_id'], 'role' => $intent['role'], 'relocated' => true,
                    ...($followUps === [] ? [] : ['follow_up' => implode(' ', $followUps)])]
                : ['failed_step' => $failedStep, 'error_code' => $errorCode, ...($restored ? ['source_kept' => true] : []),
                    ...($cleanupFailed ? ['source_cleanup_failed' => true] : [])];
            $projected = app(DirectOperation::class)->project($operation, $data, $result);
            if ($terminal) {
                return $projected;
            }
            $assignment = NodeRole::query()->whereKey($intent['assignment_id'])->where('node_id', $operation->node_id)
                ->where('role', $intent['role'])->firstOrFail();
            if ($succeeded) {
                $assignment->markConvergenceActive();
                $this->recordPublication($intent);
                NodeRoleRemovalProjection::recordCleanup(['node_id' => $intent['source_node_id'], 'role' => $intent['role']], true);
            } elseif ($restored) {
                // The source stays the Cluster's Ingress, so a later Route change renders its public sites where they are served.
                $assignment->update(['node_id' => ValidatedData::integer($intent['source_node_id'])]);
                $assignment->markConvergenceActive();
                $target = ValidatedData::integer($intent['target_node_id']);
                app(RecordEventBroadcaster::class)->broadcast(RecordEventType::NodeUpdated, $target, NodeData::fromModel(Node::query()->findOrFail($target))->toArray());
            } elseif ($cleanupFailed) {
                $assignment->markConvergenceActive();
            } else {
                $assignment->update(['status' => LifecycleStatus::Failed,
                    'failed_step' => ($failedStep === self::SourceStep ? 'remove:' : 'converge:').$failedStep, 'error_code' => $errorCode]);
            }
            app(RecordEventBroadcaster::class)->broadcast(RecordEventType::NodeUpdated, $assignment->node_id,
                NodeData::fromModel($assignment->node()->firstOrFail())->toArray());

            return $projected;
        });
    }

    /** @param array<string,mixed> $raw */
    private function dnsSwitched(array $raw): bool
    {
        return array_any(ValidatedData::object($raw['steps'] ?? []), fn ($step, $name) => str_starts_with($name, self::DnsStep)
            && ! in_array(ValidatedData::object($step)['status'] ?? 'skipped', ['skipped', 'pending'], true));
    }

    /** @param array<string,mixed> $raw */
    private function routeFailed(array $raw): bool
    {
        return array_any(ValidatedData::object($raw['steps'] ?? []), fn ($step, $name) => str_starts_with($name, self::RouteStep) && (ValidatedData::object($step)['status'] ?? null) === 'failed');
    }

    /** The target serves its sites and the source has withdrawn them, so later renders follow the move.
     * @param  array<string,mixed>  $intent
     */
    private function recordPublication(array $intent): void
    {
        $certificates = ValidatedData::object($intent['certificates']);
        $state = app(NodeRolePublicationState::class);
        $target = ValidatedData::integer($intent['target_node_id']);
        $source = ValidatedData::integer($intent['source_node_id']);
        $state->record($certificates, 'certificates_published', $target);
        $state->record($certificates, 'caddy_published', $target);
        $state->record($certificates, 'withdrawal_started', $source);
        $state->record($certificates, 'withdrawal_completed', $source);
    }
}
