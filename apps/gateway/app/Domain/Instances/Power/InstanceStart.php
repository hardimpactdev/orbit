<?php

declare(strict_types=1);

namespace App\Domain\Instances\Power;

use App\Actions\Operations\StartOperationAction;
use App\Domain\Engine\EngineRun;
use App\Domain\Instances\InstanceContainer;
use App\Domain\Instances\InstanceFleetOperation;
use App\Domain\Instances\InstanceRuntimePowerState;
use App\Domain\Instances\NestedFleetClubKey;
use App\Domain\Instances\NestedFleetIntent;
use App\Domain\Logs\LogRedactor;
use App\Domain\Operations\DirectOperation;
use App\Domain\Operations\DirectOperationProjection;
use App\Domain\Operations\DirectOperationReceiptProjection;
use App\Domain\Operations\OperationIdempotency;
use App\Domain\Operations\OperationStatus;
use App\Domain\Operations\OperationStore;
use App\Domain\Schedules\ContainerSchedulePower;
use App\Domain\Shared\ResourceOperationException;
use App\Infrastructure\Engine\RustReceiptPlan;
use App\Infrastructure\Swamp\NativeStepFailure;
use App\Infrastructure\Swamp\SwampSshExecutionInput;
use App\Models\Instance;
use App\Models\InstanceRuntime;
use App\Models\Operation;
use App\Models\OperationEngineStep;
use App\Support\ValidatedData;
use Illuminate\Support\Facades\DB;
use RuntimeException;

/**
 * The start of a nested-fleet clone (docs/reference/development-containers.md#a-stopped-nested-fleet-clone-starts): `instance:wake`
 * admits it for such a clone instead of a wake. The run starts the container through the start guard, delivers the nested Gateway's
 * Club key into its /run, and runs the clone's fleet start (`fleet_check`, then `fleet_resume` with its Doctor wait). A wake
 * takes it for a clone that no sleep froze; a start that leaves the container running removes the asleep marker a sleep left. A
 * nested-fleet default starts only through its deployment.
 */
final readonly class InstanceStart implements DirectOperationProjection, DirectOperationReceiptProjection
{
    public const string Kind = 'instance.start';

    public function start(Instance $instance, ?string $caller, ?string $requestId): Operation
    {
        if (($replay = app(OperationIdempotency::class)->replay(self::Kind)) !== null) {
            return $replay;
        }

        return DB::transaction(function () use ($instance, $caller, $requestId): Operation {
            $instance = Instance::query()->with(['node', 'project'])->lockForUpdate()->findOrFail($instance->id);
            $runtime = $instance->runtime()->first();
            if ($runtime === null || $instance->placementEnvironment() !== 'development' || ! NestedFleetIntent::cloneKeepsFleet($instance, $runtime)) {
                throw new ResourceOperationException('instance.start_unsupported', 'Only a clone of a nested-fleet default starts this way.', 409);
            }
            if (($open = InstanceWake::openWake($instance, self::Kind, join: true)) !== null) {
                return $open;
            }
            InstancePower::assertIdle($instance, 'Only an active copy starts: a copy whose create or set-up did not finish is not startable this way.');
            $fleet = app(NestedFleetIntent::class)->forClone($instance, $runtime);

            $input = ['container' => app(InstanceContainer::class)->intent($instance, $runtime), 'fleet' => $fleet,
                ...ExecutorPowerIntent::lifecycle($instance, $runtime),
                'asleep_marker' => InstancePower::markerPath($instance)];

            return app(RustInstanceStart::class)->admit($instance, $runtime, $input, $caller, $requestId)
                ?? app(StartOperationAction::class)->execute(self::Kind, 'instance', $instance->id, $instance->node_id, $input,
                    $caller, $requestId, lockKey: OperationStore::lockKey('instance', $instance->id));
        });
    }

    /**
     * The run's one read of the Club key. Without a value the fleet's Swamp cannot start and Doctor cannot pass, so the start fails
     * before any change instead of starting a fleet that is not ready.
     */
    public function input(Operation $operation): array
    {
        $instance = Instance::query()->with('node')->findOrFail($operation->target_id);
        $club = NestedFleetClubKey::forRun(ValidatedData::object($operation->input['container']));
        if ($club['copies'] === []) {
            throw new ResourceOperationException('instance.nested_club_key_missing', 'The Gateway holds no Club key for the nested fleet.', 409);
        }

        return ['intent' => [...$operation->input, 'container' => $club['container'],
            'ssh_execution' => app(SwampSshExecutionInput::class)->forNode($instance->node)],
            'execution_secrets' => $club['copies']];
    }

    public function applyReceipt(Operation $operation): void
    {
        if (isset($operation->state['container_schedule_rearm'])) {
            $this->applyScheduleRearmReceipt($operation);

            return;
        }

        DB::transaction(function () use ($operation): void {
            $current = Operation::query()->lockForUpdate()->findOrFail($operation->id);
            if ($current->status->terminal() || $current->kind !== self::Kind || ! RustReceiptPlan::owns($current)) {
                return;
            }
            $engine = ValidatedData::object($current->state['engine'] ?? []);
            $outcome = ValidatedData::object($engine['receipt_outcome'] ?? []);
            $status = $outcome['status'] ?? null;
            $started = $engine['started_ms'] ?? null;
            $finished = $engine['finished_ms'] ?? null;
            if (! is_int($started) || ! is_int($finished) || $finished < $started
                || ! in_array($status, ['succeeded', 'failed', 'cancelled'], true)) {
                throw new RuntimeException('engine.start_outcome_invalid');
            }
            $phase = ValidatedData::object($engine['receipt_result'] ?? []);
            $failedName = $outcome['failed_step'] ?? null;
            $failedName = is_string($failedName) ? $failedName : '';
            $steps = OperationEngineStep::query()->where('operation_id', $current->id)
                ->whereIn('name', ['discard', 'club-key', $failedName])->get()->keyBy('name');
            $discard = $steps->get('discard');
            if ($discard?->action === 'discard' && $discard->node_id === $current->node_id
                && $discard->target === (string) $current->target_id && $discard->first_order_expires_ms !== null
                && in_array($discard->status, ['done', 'failed'], true)) {
                $phase['executor'] = [
                    'action' => 'discard', 'operation' => (string) $current->id, 'target' => $discard->target,
                    'status' => $discard->status, ...($discard->error_code === null ? [] : ['code' => $discard->error_code]),
                ];
            }
            $club = $steps->get('club-key');
            if ($club?->action === 'instance.club_key' && $club->status === 'done' && $club->output !== null) {
                $word = data_get(json_decode($club->output, true), 'club_key');
                if (in_array($word, ['changed', 'changed_serve_pending', 'unchanged'], true)) {
                    $phase['club_key'] = $word;
                }
            }
            $stepError = $steps->get($failedName)?->error_code;
            $error = match (true) {
                ($outcome['timed_out'] ?? false) === true => 'operation.timed_out',
                $status === 'failed' => $outcome['error_code']
                    ?? $stepError ?? 'operation.native_failed',
                default => null,
            };
            $this->apply($current, [
                ...(new EngineRun($current->id, [], $started, $finished))->times(),
                'status' => $status, 'error_code' => $error, 'result' => $phase,
            ]);
        });
    }

    /**
     * Records what the start did with the Club key and how long the fleet took. A fleet failure's detail becomes the failure's detail,
     * redacted again, as a clone's create does. Only a success records `power_state` `running`.
     */
    public function apply(Operation $operation, array $data): Operation
    {
        $phase = is_array($data['result'] ?? null) ? $data['result'] : [];
        $succeeded = ($data['status'] ?? null) === OperationStatus::Succeeded->value;
        $errorCode = $succeeded ? null : ($phase['error_code'] ?? $data['error_code'] ?? null);
        $raw = $phase['executor'] ?? null;
        $receipt = ExecutorPowerIntent::lifecycleReceipt($operation, $raw);
        $errorCode = ExecutorPowerIntent::lifecycleError($operation, $receipt, $succeeded, is_string($errorCode) ? $errorCode : null, ($phase['wake'] ?? null) === 'started');
        if ($succeeded && $errorCode !== null) {
            $succeeded = false;
            $data['status'] = OperationStatus::Failed->value;
        }
        if (! $succeeded && is_string($phase['detail'] ?? null) && $phase['detail'] !== '') {
            $native = is_array($data['failure'] ?? null) ? $data['failure'] : [];
            $data['failure'] = ['failed_step' => is_string($native['failed_step'] ?? null) ? $native['failed_step'] : 'Start the inner fleet',
                'detail' => mb_strcut(app(LogRedactor::class)->redact($phase['detail'], []), 0, NativeStepFailure::MaximumBytes, 'UTF-8'),
                'stderr_recorded' => true];
        }
        $result = [...($succeeded ? ['power_state' => InstanceRuntimePowerState::Running->value] : ['error_code' => $errorCode]),
            'nested_fleet_club_key' => NestedFleetClubKey::outcome($phase['club_key'] ?? null, $errorCode),
            ...($receipt === null ? [] : ['executor' => $receipt]),
            ...(is_int($phase['fleet_seconds'] ?? null) || is_float($phase['fleet_seconds'] ?? null) ? ['fleet_seconds' => $phase['fleet_seconds']] : [])];

        return DB::transaction(function () use ($operation, $data, $errorCode, $result, $succeeded): Operation {
            $operation = Operation::query()->lockForUpdate()->findOrFail($operation->id);
            if (isset($operation->state['container_schedule_rearm'])) {
                app(ContainerSchedulePower::class)->assertNativeRun($operation, ValidatedData::string($data['run_id']));

                return $operation;
            }
            app(DirectOperation::class)->assertRun($operation, ValidatedData::string($data['run_id']));
            if ($succeeded && app(ContainerSchedulePower::class)->continueBoot($operation, $result)) {
                return $operation;
            }
            $ended = $operation->status->terminal();
            $operation = app(DirectOperation::class)->project($operation, [...$data, 'error_code' => $errorCode], $result);
            if ($succeeded && $operation->status === OperationStatus::Succeeded) {
                InstanceRuntime::query()->where('instance_id', $operation->target_id)->update(['power_state' => InstanceRuntimePowerState::Running]);
            }
            // The start waits for Doctor, so its end is the fleet's: the Instance shows it, as after a create's fleet wait.
            if (! $ended && in_array($operation->status, [OperationStatus::Succeeded, OperationStatus::Failed], true)) {
                InstanceFleetOperation::record((int) $operation->target_id, $operation->status === OperationStatus::Succeeded ? null
                    : ($operation->error_code ?? 'instance.container_fleet_resume_failed'));
            }

            return $operation;
        });
    }

    private function applyScheduleRearmReceipt(Operation $operation): void
    {
        DB::transaction(static function () use ($operation): void {
            $ended = app(ContainerSchedulePower::class)->settleBoot($operation);
            if ($ended !== null) {
                InstanceFleetOperation::record((int) $ended->target_id, $ended->error_code);
            }
        });
    }
}
