<?php

declare(strict_types=1);

namespace App\Actions\Instances;

use App\Actions\Operations\StartOperationAction;
use App\Domain\Engine\RustLocalOperation;
use App\Domain\Instances\ContainerProcesses;
use App\Domain\Instances\InstanceCompleteLocalPlan;
use App\Domain\Instances\InstanceCompleteProjection;
use App\Domain\Instances\InstanceLifecycleContributions;
use App\Domain\Instances\InstanceState;
use App\Domain\Operations\OperationBudgetTable;
use App\Domain\Operations\OperationIdempotency;
use App\Domain\Operations\OperationStatus;
use App\Domain\Operations\OperationStore;
use App\Domain\Operations\OperationVersions;
use App\Domain\Routes\NativeRouteAdmission;
use App\Domain\Shared\ResourceOperationException;
use App\Infrastructure\Engine\RustEngineWorker;
use App\Models\Instance;
use App\Models\Operation;
use App\Models\Route;
use App\Support\ValidatedData;
use Illuminate\Support\Facades\DB;

/**
 * Admits `instance.complete`, the second Operation of a clone create (docs/reference/development-containers.md#complete-a-clone): the
 * database, a nested fleet, the services, a check, and the Route when the create did not publish it. The command, the API and the create's terminal projection all call it.
 */
final readonly class StartInstanceCompleteAction
{
    public const string Kind = 'instance.complete';

    public function __construct(private StartOperationAction $operations, private OperationIdempotency $idempotency) {}

    public function execute(Instance $instance, ?string $caller = null, ?string $requestId = null): Operation
    {
        if (($replay = $this->idempotency->replay(self::Kind)) !== null) {
            return $replay;
        }

        $localReady = DB::transactionLevel() === 0 && $this->localScope($instance, $caller)
            && app(RustEngineWorker::class)->supportsLocalPlan(InstanceCompleteLocalPlan::Name);

        return DB::transaction(function () use ($instance, $caller, $requestId, $localReady): Operation {
            // A retry installs the Processes from the Project's development definitions as they are now, as a create retry does; the
            // first completion, which the create's projection admits, keeps the ones its create admitted.
            app(InstantiateProjectRuntimeDefinitionsAction::class)->captureForDevelopment(Instance::query()->lockForUpdate()->findOrFail($instance->id));

            return $this->admitIntent($instance, $caller, $requestId, $localReady);
        });
    }

    /**
     * Admits inside the caller's transaction, so a create's projection can end the create and take the Instance lock for the completion
     * in one commit. A clone that is not `source_resolved` with its starting commit and a registered T3 server is refused.
     */
    public function admit(Instance $instance, ?string $caller, ?string $requestId): Operation
    {
        return $this->admitIntent($instance, $caller, $requestId, false);
    }

    private function admitIntent(Instance $instance, ?string $caller, ?string $requestId, bool $localReady): Operation
    {
        $instance = Instance::query()->with(['node', 'project'])->lockForUpdate()->findOrFail($instance->id);
        $runtime = $instance->runtime()->first();
        if ($runtime === null || $runtime->clone_source_instance_id === null) {
            self::refuse('Only a container clone can be completed.');
        }
        if ($instance->status !== InstanceState::SourceResolved || $instance->starting_commit === null) {
            self::refuse("Instance [{$instance->name}] is {$instance->status->value}; only a clone whose create checked out its workspace can be completed.");
        }
        if (! app(InstanceLifecycleContributions::class)->registered($instance)) {
            self::refuse("The T3 server of Instance [{$instance->name}] is not registered.");
        }
        $create = Operation::query()->where('kind', 'instance.create')->where('target_type', 'instance')->where('target_id', $instance->id)
            ->orderByDesc('id')->first();
        $admitted = $create?->input['direct_provisioning'] ?? null;
        if (! $create instanceof Operation || ! $create->status->terminal() || ! is_array($admitted) || ! is_array($admitted['container'] ?? null)) {
            self::refuse('The clone has no ended create to complete.');
        }
        $input = ['instance_id' => $instance->id, 'project_id' => $instance->project_id, 'node_id' => $instance->node_id, 'name' => $instance->name,
            'create_operation_id' => $create->id, 'route_id' => $create->input['route_id'] ?? null,
            'ssh_execution' => $create->input['ssh_execution'],
            // The create's admitted database plan; the Processes as they are now, which the run's input checks again at its start.
            'direct_provisioning' => ['instance_id' => $instance->id, 'database' => $admitted['database'] ?? null,
                'server_database' => $admitted['server_database'] ?? null, 'server_valkey' => $admitted['server_valkey'] ?? null,
                'container' => [...ValidatedData::object($admitted['container']), 'processes' => app(ContainerProcesses::class)->units($instance)]]];
        if ($localReady && $caller !== null && $this->localScope($instance, $caller)) {
            $draft = new Operation(['kind' => self::Kind, 'target_type' => 'instance', 'target_id' => $instance->id, 'node_id' => $instance->node_id, 'input' => $input]);
            if (InstanceCompleteLocalPlan::eligible($instance, $runtime, $create, $draft)) {
                return app(RustLocalOperation::class)->admit(self::Kind, 'instance', $instance->id, $instance->node_id, $draft->input, $requestId,
                    InstanceCompleteLocalPlan::Name, ['create_operation_id' => $create->id, 'run_budget_seconds' => OperationBudgetTable::SecondsByKind[self::Kind]],
                    $caller, OperationStore::lockKey('instance', $instance->id));
            }
        }
        $route = $input['route_id'] === null ? null : Route::query()->findOrFail(ValidatedData::integer($input['route_id']));
        if ($route !== null && ! $route->sites_published) {
            // A Route the create did not publish: its Nodes were held at the create's admission, its publication failed there, or an
            // earlier completion's failed (docs/reference/development-containers.md#the-address-during-the-create). The publication
            // from the current site catalog, as a create captures it; the run holds the publication Nodes. A published Route is left as
            // it is, and the run holds no Node.
            $input = [...$input, ...app(NativeRouteAdmission::class)->capture('route.create', $route, ['mode' => 'converge'], $instance->node_id,
                preserveEnvironment: true, preparedWorkloads: true)];
        }

        return $this->operations->execute(self::Kind, 'instance', $instance->id, $instance->node_id, $input, $caller, $requestId,
            lockKey: OperationStore::lockKey('instance', $instance->id));
    }

    private function localScope(Instance $instance, ?string $caller): bool
    {
        return config()->boolean('orbit.rust_instance_complete_prepared') && request()->routeIs('instance:complete')
            && $caller === 'node:'.$instance->node_id && $this->idempotency->parent(self::Kind) === null
            && $instance->status === InstanceState::SourceResolved && $instance->starting_commit !== null && $instance->task_workspace_owner_id === null
            && in_array('instance.create', config()->array('orbit.engine.kinds'), true)
            && OperationVersions::admit(self::Kind) === 1;
    }

    /**
     * A completion that the create's projection could not admit: recorded as a failed `instance.complete` at once, in the projection's
     * transaction, with the recovery of a failed run. So the create names it, and Conn, the alerts and a task copy see an ordinary failed
     * completion. No run starts and no lock is taken.
     */
    public function refused(Instance $instance, Operation $create, string $code, string $detail, bool $keyed = false): Operation
    {
        $store = app(OperationStore::class);
        $record = fn (): Operation => $store->create(self::Kind, 'instance', $instance->id, $instance->node_id,
            ['instance_id' => $instance->id, 'create_operation_id' => $create->id, 'route_id' => $create->input['route_id'] ?? null],
            $create->triggered_by, $create->request_id);
        $operation = $keyed ? $record() : app(OperationIdempotency::class)->suspended($record);
        $instance->update(['failed_step' => 'complete', 'error_code' => $code]);
        $store->change($operation, ['status' => OperationStatus::Failed, 'error_code' => $code, 'failed_step' => 'complete',
            'started_at' => now(), 'finished_at' => now(), 'lock_key' => null,
            'result' => ['instance_id' => $instance->id, 'ready' => false, 'failed_step' => 'complete', 'error_code' => $code,
                'recovery' => InstanceCompleteProjection::recovery($instance)],
            'state' => [...($operation->state ?? []), 'native_failure' => ['failed_step' => 'complete', 'detail' => $detail, 'stderr_recorded' => false]]]);

        return $operation->refresh();
    }

    public static function refuse(string $message): never
    {
        throw new ResourceOperationException('instance.complete_unavailable', $message, 409);
    }
}
