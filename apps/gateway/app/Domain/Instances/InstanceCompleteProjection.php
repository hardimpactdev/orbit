<?php

declare(strict_types=1);

namespace App\Domain\Instances;

use App\Domain\Engine\EngineRun;
use App\Domain\Logs\LogRedactor;
use App\Domain\Operations\DirectOperation;
use App\Domain\Operations\DirectOperationProjection;
use App\Domain\Operations\DirectOperationReceiptProjection;
use App\Domain\Routes\RouteStatus;
use App\Domain\Shared\ResourceOperationException;
use App\Infrastructure\Swamp\NativeStepFailure;
use App\Models\Instance;
use App\Models\Operation;
use App\Models\Route;
use App\Support\ValidatedData;
use Illuminate\Support\Facades\DB;

/**
 * Projects the terminal receipt of `instance.complete` once (docs/reference/development-containers.md#complete-a-clone). Success makes a
 * Route this run published and then the clone `active`. A failed or cancelled run keeps the clone `source_resolved`, its runtime and its T3 registration.
 */
final readonly class InstanceCompleteProjection implements DirectOperationProjection, DirectOperationReceiptProjection
{
    public function __construct(private DirectOperation $direct) {}

    public function input(Operation $operation): array
    {
        return app(NativeInstanceCompleteInput::class)->input($operation);
    }

    public function applyReceipt(Operation $operation): void
    {
        DB::transaction(function () use ($operation): void {
            $operation = Operation::query()->lockForUpdate()->findOrFail($operation->id);
            if ($operation->status->terminal()) {
                return;
            }
            $engine = ValidatedData::object($operation->state['engine'] ?? []);
            $outcome = ValidatedData::object($engine['receipt_outcome'] ?? []);
            $status = ValidatedData::string($outcome['status'] ?? null);
            $started = ValidatedData::integer($engine['started_ms'] ?? null);
            $finished = ValidatedData::integer($engine['finished_ms'] ?? null);
            if (! in_array($status, ['succeeded', 'failed', 'cancelled'], true) || $started > $finished) {
                throw new ResourceOperationException('instance.result_invalid', 'The completion did not prove its complete terminal result.');
            }
            $failed = ValidatedData::nullableString($outcome['failed_step'] ?? null);
            $phase = $failed !== null && str_starts_with($failed, 'check-') ? 'check' : 'workspace';
            $processFailure = $status === 'failed' && in_array($failed, ['check-unit', 'check-unit-stable'], true)
                ? $this->receiptProcessFailure($operation, $outcome['process_failure'] ?? null)
                : null;
            $error = match (true) {
                $status === 'cancelled' => 'operation.cancelled',
                ($outcome['timed_out'] ?? false) === true => 'operation.timed_out',
                $processFailure !== null => 'instance.container_process_inactive',
                $status === 'failed' && $phase === 'check' => 'instance.complete_check_failed',
                $status === 'failed' => 'instance.create_workspace_failed',
                default => null,
            };
            $result = ['instance_id' => $operation->target_id, 'ready' => $status === 'succeeded',
                'readiness' => ['route_ready_at' => null],
                ...($status === 'failed' ? ['failed_step' => $phase, 'error_code' => $error] : []),
                ...($processFailure === null || $error !== 'instance.container_process_inactive' ? [] : ['process_failure' => $processFailure])];
            $this->apply($operation, [...(new EngineRun($operation->id, [], $started, $finished))->times(),
                'status' => $status, 'error_code' => $error, 'result' => $result]);
        });
    }

    /** @return array<string, mixed>|null */
    private function receiptProcessFailure(Operation $operation, mixed $failure): ?array
    {
        $members = data_get($operation->input, 'direct_provisioning.container.processes');
        if (! is_array($failure) || ! is_array($members) || count($members) !== 1) {
            return null;
        }
        $member = $members[0] ?? null;

        return is_array($member) && is_int($failure['process_id'] ?? null) && is_string($failure['unit'] ?? null)
            && ($member['id'] ?? null) === $failure['process_id'] && ($member['name'] ?? null) === $failure['unit']
            ? $failure
            : null;
    }

    public function apply(Operation $operation, array $data): Operation
    {
        return DB::transaction(function () use ($operation, $data): Operation {
            $operation->refresh();
            $this->direct->assertRun($operation, ValidatedData::string($data['run_id']));
            $status = ValidatedData::string($data['status']);
            $result = ValidatedData::object($data['result'] ?? []);
            if (($result['failed_step'] ?? null) === 'fleet' && is_string($result['detail'] ?? null) && $result['detail'] !== '') {
                // The fleet phase says why in the run's result file; it becomes the failure's detail, redacted again, as for a create.
                $native = ValidatedData::object($data['failure'] ?? []);
                $data['failure'] = ['failed_step' => is_string($native['failed_step'] ?? null) ? $native['failed_step'] : 'clone-fleet',
                    'detail' => mb_strcut(app(LogRedactor::class)->redact($result['detail'], []), 0, NativeStepFailure::MaximumBytes, 'UTF-8'),
                    'stderr_recorded' => true];
            }
            unset($result['detail']);
            $instance = Instance::query()->lockForUpdate()->findOrFail($operation->target_id);
            // A removal admitted to start after this completion owns the clone: the run's end changes no record of it.
            if ($operation->status->terminal() || $instance->status === InstanceState::Removing) {
                return $this->direct->project($operation, $data, $result);
            }
            if ($status === 'succeeded' && (($result['ready'] ?? false) !== true || ($result['instance_id'] ?? null) !== $instance->id)) {
                throw new ResourceOperationException('instance.result_invalid', 'The completion did not prove its complete terminal result.');
            }
            $input = $operation->input;
            $route = ($input['route_id'] ?? null) === null ? null : Route::query()->lockForUpdate()->findOrFail(ValidatedData::integer($input['route_id']));
            $container = ValidatedData::object(ValidatedData::object($input['direct_provisioning'])['container']);
            if ($status === 'succeeded') {
                // An active routed Instance needs its active Route, so a Route this run published turns active first; one its create
                // published is active already.
                if (isset($input['route_create'])) {
                    $route?->update(['status' => RouteStatus::Active, 'sites_published' => true, 'failed_step' => null, 'error_code' => null]);
                }
                $instance->update(['status' => InstanceState::Active, 'provisioning_step' => 'active', 'first_setup_pending' => false,
                    'failed_step' => null, 'error_code' => null, 'development_projection_pending' => false]);
            } elseif (in_array($status, ['failed', 'cancelled'], true)) {
                $code = ValidatedData::nullableString($data['error_code'] ?? null) ?? ValidatedData::nullableString($result['error_code'] ?? null) ?? 'operation.cancelled';
                $instance->update(['failed_step' => $result['failed_step'] ?? 'complete', 'error_code' => $code]);
                if (($result['failed_step'] ?? null) === 'route') {
                    $route?->update(['failed_step' => 'native-create', 'error_code' => $result['error_code'] ?? 'instance.create_route_failed']);
                }
                $result['recovery'] = self::recovery($instance, self::requiresDefinition($container, $result));
            }
            if (in_array($status, ['succeeded', 'failed', 'cancelled'], true)) {
                app(ContainerProcesses::class)->complete($instance, $container['processes'] ?? [], $status === 'succeeded',
                    ValidatedData::nullableString($data['error_code'] ?? null));
            }
            // A completion that ran `clone-fleet` waited for Doctor: the fleet is ready, and no longer owed.
            if ($status === 'succeeded' && ($operation->state['fleet_start'] ?? false) === true) {
                InstanceFleetOperation::record($instance->id, null);
            }

            return $this->direct->project($operation, $data, $result);
        });
    }

    /**
     * A completion cancelled before its run started: the clone records the cancel as a cancelled run does, inside the cancel's
     * transaction, and the result names the same recovery.
     *
     * A removal that owns the clone keeps it as it is, and the result names no retry.
     *
     * @return array<string, mixed>|null
     */
    public static function cancelledBeforeRun(Operation $operation): ?array
    {
        $instance = Instance::query()->lockForUpdate()->findOrFail($operation->target_id);
        if ($instance->status === InstanceState::Removing) {
            return null;
        }
        $instance->update(['failed_step' => 'complete', 'error_code' => 'operation.cancelled']);

        return self::recovery($instance);
    }

    /**
     * A dead Process of the Project's definitions needs a changed definition first: the retry installs the definitions as they are
     * (StartInstanceCompleteAction). A built-in unit's failure keeps the plain retry.
     *
     * @param  array<string, mixed>  $container
     * @param  array<string, mixed>  $result
     */
    private static function requiresDefinition(array $container, array $result): bool
    {
        $failure = is_array($result['process_failure'] ?? null) ? $result['process_failure'] : [];

        return ($result['error_code'] ?? null) === 'instance.container_process_inactive' && is_int($failure['process_id'] ?? null)
            && in_array($failure['process_id'], array_column(is_array($container['processes'] ?? null) ? $container['processes'] : [], 'id'), true);
    }

    /**
     * The clone stays for a retry of the completion alone: the container runs and T3 keeps its thread.
     *
     * @return array<string, mixed>
     */
    public static function recovery(Instance $instance, bool $requiresDefinition = false): array
    {
        return ['state' => 'retained_for_retry',
            'retry' => ['command' => 'instance:complete', 'instance_id' => $instance->id, 'new_idempotency_key' => true,
                ...($requiresDefinition ? ['requires' => 'project_process_definition'] : [])],
            'destroy' => ['command' => 'instance:destroy', 'instance_id' => $instance->id, 'available' => true, 'options' => ['yes' => true, 'force' => true]]];
    }
}
