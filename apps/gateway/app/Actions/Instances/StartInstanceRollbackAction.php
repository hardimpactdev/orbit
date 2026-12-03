<?php

declare(strict_types=1);

namespace App\Actions\Instances;

use App\Actions\Operations\StartOperationAction;
use App\Domain\Instances\Deployment\InstanceDeploymentIntent;
use App\Domain\Instances\Deployment\InstanceDeploymentRecorder;
use App\Domain\Instances\Deployment\InstanceRuntimeDefinitions;
use App\Domain\Instances\Deployment\ProductionContainerRelease;
use App\Domain\Instances\Deployment\RecordedReleases;
use App\Domain\Instances\Deployment\RustRetainedRollback;
use App\Domain\Instances\ProductionPhpRuntimeIdentity;
use App\Domain\Operations\OperationIdempotency;
use App\Domain\Operations\OperationKinds;
use App\Domain\Operations\OperationStore;
use App\Domain\Shared\ResourceOperationException;
use App\Infrastructure\Engine\RustReceiptPlan;
use App\Models\Instance;
use App\Models\InstanceDeployment;
use App\Models\Operation;
use App\Support\ValidatedData;
use Illuminate\Support\Facades\DB;

/**
 * Starts the `instance.rollback` operation (docs/cli/instance/rollback.mmd). It refuses an Instance that cannot be
 * rolled back, or a release its deployment history does not retain, before it records anything. Admission holds the
 * Instance, freezes the full intent for the native run, and records the running rollback, which pauses automatic
 * deployment at once. Swamp then selects the release; the Gateway records the outcome from the run.
 */
final readonly class StartInstanceRollbackAction
{
    public function __construct(
        private InstanceDeploymentIntent $intent,
        private InstanceRuntimeDefinitions $definitions,
        private InstanceDeploymentRecorder $history,
        private StartOperationAction $operations,
    ) {}

    public function execute(Instance $instance, string $release, string $triggeredBy, ?string $requestId): Operation
    {
        $node = $instance->node_id;
        $rustAvailable = $instance->production_release !== null && app(RustRetainedRollback::class)->available((int) $node);

        return DB::transaction(function () use ($instance, $release, $triggeredBy, $requestId, $node, $rustAvailable): Operation {
            $instance = Instance::query()->with(['node', 'project'])->lockForUpdate()->findOrFail($instance->id);
            if (! $instance->placedOnAppProd()) {
                throw new ResourceOperationException('deployment_config.unavailable', 'Only a production Instance can be rolled back.', 409);
            }
            if (($existing = app(OperationIdempotency::class)->replay(OperationKinds::InstanceRollback)) !== null) {
                return $existing;
            }
            if ($instance->production_release === null && $instance->production_release_started_at !== null) {
                throw new ResourceOperationException('deployment.selection_unconfirmed', 'Reconcile the first production release before selecting a rollback.', 409);
            }
            if ($instance->production_release !== null) {
                $old = $instance->production_release['old'];
                if ($old === null || ! in_array($release, [substr($old, 0, 12), $old], true)) {
                    throw new ResourceOperationException('rollback.release_not_retained', 'Only the previous serving container of this Instance can be selected.', 422);
                }
                $input = ['instance_id' => $instance->id, 'release' => $release, 'deployment' => ['variant' => 'production-release'],
                    ...app(ProductionContainerRelease::class)->admission($instance, $old, rollback: true)];
            } else {
                $deployment = $this->intent->snapshot($instance, rollback: true);
                $retained = RecordedReleases::of($instance);
                if (! array_key_exists($release, $retained)) {
                    throw new ResourceOperationException('rollback.release_not_retained', "The Instance does not retain the release [{$release}]. List its releases with instance:release:list.", 422, details: ['release' => $release]);
                }
                $input = [
                    'instance_id' => $instance->id, 'release' => $release, 'commit' => $retained[$release], 'deployment' => $deployment,
                    'php_input' => $deployment['php'] === true ? ['service' => ProductionPhpRuntimeIdentity::from($instance)->service] : null,
                    'runtime_definitions' => ['restart' => $this->restart($instance)],
                ];
            }
            $rust = $rustAvailable && $instance->node_id === $node && app(RustRetainedRollback::class)->eligible($instance, $input);
            $operation = $this->operations->execute(OperationKinds::InstanceRollback, OperationKinds::InstanceTarget, $instance->id, $instance->node_id,
                $input, $triggeredBy, $requestId, lockKey: OperationStore::lockKey(OperationKinds::InstanceTarget, $instance->id), start: ! $rust);
            if (! $operation->wasRecentlyCreated) {
                return $operation;
            }
            // The running row pauses automatic deployment now, not when the run ends.
            $row = $this->history->start($instance, $triggeredBy, kind: InstanceDeployment::Rollback);
            $operation->forceFill(['state' => [...($operation->state ?? []), 'deployment_id' => $row->id]])->save();
            if ($rust) {
                app(RustReceiptPlan::class)->bind($operation, [], dynamic: true);
            }

            return $operation;
        });
    }

    /** @return list<array{process_id:int,runtime:string,name:string}> */
    private function restart(Instance $instance): array
    {
        return array_map(static fn (array $process): array => ['process_id' => ValidatedData::integer($process['process_id']), 'runtime' => ValidatedData::string($process['runtime']),
            'name' => ValidatedData::string($process['name'])], $this->definitions->restartSnapshot($instance)['restart']);
    }
}
