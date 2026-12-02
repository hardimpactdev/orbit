<?php

declare(strict_types=1);

namespace App\Domain\Instances;

use App\Domain\Engine\EngineKinds;
use App\Domain\Engine\EngineRun;
use App\Domain\Engine\RustLocalOperation;
use App\Domain\Nodes\RoleName;
use App\Domain\Operations\OperationStatus;
use App\Domain\Operations\OperationStore;
use App\Domain\Shared\LifecycleStatus;
use App\Models\Instance;
use App\Models\InstanceRuntime;
use App\Models\Operation;
use Illuminate\Support\Facades\DB;
use LogicException;

final readonly class InstanceCompleteLocalPlan
{
    public const string Name = 'instance.complete_prepared';

    public static function eligible(Instance $instance, InstanceRuntime $runtime, Operation $create, Operation $draft): bool
    {
        return $instance->node->roles()->where('role', RoleName::AppDev)->where('status', LifecycleStatus::Active)->exists()
            && $instance->name !== DefaultInstanceName::Name
            && $instance->task_workspace_owner_id === null
            && $runtime->power_state === InstanceRuntimePowerState::Running && $runtime->t3_port !== null && $runtime->container_server === ContainerServer::T3
            && $create->node_id === $instance->node_id && $create->parent_operation_id === null
            && ! isset($create->state['conn_launch_owner']) && ! isset($create->input['conn_launch_operation_id'])
            && ($create->input['completion_deferred'] ?? false) !== true
            && ($create->result['services'] ?? null) === 'seed' && ($create->result['fleet_start'] ?? null) !== 'background'
            && $draft->input['route_id'] === null && ! $instance->routeTargets()->exists() && ! $runtime->fleet_start_pending
            && ! InstanceFleetOperation::open($instance->id)
            && ! NestedFleetIntent::cloneKeepsFleet($instance, $runtime)
            && app(EngineKinds::class)->routes($draft);
    }

    /** @param array<string, mixed> $engine */
    public static function matches(Operation $operation, array $engine): bool
    {
        $input = $operation->input;
        $intent = $input['direct_provisioning'] ?? null;

        return $operation->kind === 'instance.complete' && $operation->operation_version === 1
            && $operation->parent_operation_id === null && ! isset($operation->state['conn_launch_owner'])
            && $operation->target_type === 'instance' && $operation->node_id !== null
            && $operation->triggered_by === 'node:'.$operation->node_id
            && ($operation->status->terminal() || $operation->lock_key === self::lockKey($operation))
            && ($input['instance_id'] ?? null) === $operation->target_id && ($input['node_id'] ?? null) === $operation->node_id
            && is_int($input['create_operation_id'] ?? null) && $input['create_operation_id'] === ($engine['create_operation_id'] ?? null)
            && array_key_exists('route_id', $input) && $input['route_id'] === null
            && is_array($intent) && ($intent['instance_id'] ?? null) === $operation->target_id
            && is_array($intent['container'] ?? null) && ($intent['container']['processes'] ?? null) === []
            && ($intent['database'] ?? null) === null && ($intent['server_database'] ?? null) === null && ($intent['server_valkey'] ?? null) === null;
    }

    public static function unclaimed(Operation $operation): bool
    {
        $binding = RustLocalOperation::binding($operation);
        $engine = $operation->state['engine'] ?? null;

        return $binding !== null && $binding['plan'] === self::Name && $binding['start_pending']
            && is_array($engine) && ! isset($engine['started_ms']) && ! isset($engine['finished_ms']) && ! isset($engine['outcome'])
            && ! isset($operation->state['swamp_start']) && $operation->started_at === null && $operation->dispatched_at === null
            && $operation->attempts === 0 && $operation->lock_key === self::lockKey($operation);
    }

    public static function lockKey(Operation $operation): string
    {
        return OperationStore::lockKey('instance', $operation->target_id);
    }

    public static function project(int $id, InstanceCompleteEngineFlow $flow): void
    {
        DB::transaction(static function () use ($id, $flow): void {
            $operation = Operation::query()->lockForUpdate()->findOrFail($id);
            if ($operation->status->terminal()) {
                return;
            }
            $engine = $operation->state['engine'] ?? null;
            if ((RustLocalOperation::binding($operation)['plan'] ?? null) !== self::Name || ! is_array($engine)) {
                throw new LogicException('The completion is not bound to its local plan.');
            }
            $end = $engine['outcome'] ?? null;
            if ($end === null && $operation->status === OperationStatus::Queued) {
                return; // A deadline event can precede the start.
            }
            $started = $engine['started_ms'] ?? null;
            $finished = $engine['finished_ms'] ?? null;
            if ($operation->status !== OperationStatus::Running || ! is_int($started) || ! is_int($finished) || $finished < $started
                || ! is_array($end) || ($end['instance_id'] ?? null) !== $operation->target_id || ($end['ready'] ?? null) !== true
                || ($end['operation_id'] ?? null) !== $id || ($end['node_id'] ?? null) !== $operation->node_id
                || ($end['create_operation_id'] ?? null) !== ($engine['create_operation_id'] ?? null)) {
                throw new LogicException('The completion has no matching checked engine result.');
            }
            $flow->finish($operation, new EngineRun($id, [], $started, $finished));
            $operation->refresh();
            $operation->forceFill(['state' => RustLocalOperation::endedState($operation)])->save();
        });
    }
}
