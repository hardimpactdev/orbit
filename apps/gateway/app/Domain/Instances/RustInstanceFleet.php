<?php

declare(strict_types=1);

namespace App\Domain\Instances;

use App\Domain\Engine\EngineRun;
use App\Domain\Operations\OperationStore;
use App\Domain\Operations\RustGatewayRouting;
use App\Infrastructure\Engine\RustEngineWorker;
use App\Models\Operation;

final readonly class RustInstanceFleet
{
    public const string Plan = 'instance.fleet.composed';

    public function __construct(private RustEngineWorker $worker, private OperationStore $operations) {}

    /** Read compatibility before the create projection takes its SQLite writer. */
    public function available(): bool
    {
        return in_array(InstanceFleetOperation::Kind, config()->array('orbit.rust_receipt_plans'), true)
            && ! RustGatewayRouting::excludes(InstanceFleetOperation::Kind)
            && RustGatewayRouting::socket('instance') !== ''
            && $this->worker->supportsLocalPlan(self::Plan);
    }

    /** The create handover transaction records the chosen owner with the queued Fleet and its runtime debt. */
    public function bind(Operation $operation): void
    {
        if (! self::composedWait($operation)) {
            return;
        }

        $this->operations->change($operation, ['state' => [...($operation->state ?? []), 'engine' => [
            'owner' => 'rust', 'plan' => self::Plan, 'start_pending' => true,
        ]]]);
    }

    public static function owns(Operation $operation): bool
    {
        return self::composedWait($operation) && RustEngineWorker::owns($operation)
            && data_get($operation->state, 'engine.plan') === self::Plan;
    }

    public static function projects(Operation $operation): bool
    {
        $started = data_get($operation->state, 'engine.started_ms');
        $finished = data_get($operation->state, 'engine.finished_ms');

        return self::owns($operation)
            && ($operation->state['swamp_run_id'] ?? null) === EngineRun::runIdOf($operation->id)
            && $operation->started_at !== null && $operation->dispatched_at !== null
            && data_get($operation->state, 'engine.start_pending') === false
            && is_int($started) && is_int($finished) && $finished >= $started;
    }

    private static function composedWait(Operation $operation): bool
    {
        return $operation->kind === InstanceFleetOperation::Kind && $operation->operation_version === 1
            && $operation->target_type === 'instance' && $operation->parent_operation_id === null
            && $operation->lock_key === null && ($operation->node_id ?? 0) > 0
            && $operation->target_id > 0 && ($operation->input['instance_id'] ?? null) === $operation->target_id
            && is_int($operation->input['create_operation_id'] ?? null) && $operation->input['create_operation_id'] > 0
            && ($operation->input['plan'] ?? null) === InstanceFleetEngineFlow::Composed;
    }
}
