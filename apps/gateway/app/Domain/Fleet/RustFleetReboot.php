<?php

declare(strict_types=1);

namespace App\Domain\Fleet;

use App\Domain\Engine\EngineRun;
use App\Domain\Engine\MachineBus;
use App\Domain\Instances\RustInstanceAdmission;
use App\Domain\Nodes\RoleName;
use App\Domain\Operations\OperationStore;
use App\Infrastructure\Engine\RustEngineWorker;
use App\Models\Node;
use App\Models\Operation;
use App\Support\ValidatedData;
use Illuminate\Support\Carbon;
use Illuminate\Support\Facades\DB;
use RuntimeException;

final readonly class RustFleetReboot
{
    private const string Plan = 'fleet.reboot.held.r1';

    private const array Reads = ['machine.boot.read', 'machine.kernel.read', 'file.stat', 'systemd.unit.failed_list'];

    public function __construct(private MachineBus $bus, private RustEngineWorker $worker) {}

    /**
     * @param  list<Node>  $members
     * @param  array<int, array<string, mixed>>  $intent
     */
    public function available(array $members, array $intent): bool
    {
        if (! config()->boolean('orbit.rust_held_fleet_reboot') || ! $this->worker->supportsLocalPlan(self::Plan)) {
            return false;
        }
        foreach ($members as $node) {
            $member = $intent[$node->id];
            if ($member['defer'] !== 'operator_hold' || $member['kind'] !== 'node' || $member['group'] >= 5
                || $member['ci_project'] !== null || $node->roles->contains('role', RoleName::AppDev)
                || array_diff(self::Reads, $this->bus->nodeTargetActions($node->id)) !== []
                || array_diff(self::Reads, $this->bus->nodeActions($node->id)) !== []) {
                return false;
            }
        }

        return true;
    }

    public function bind(Operation $operation): void
    {
        app(RustInstanceAdmission::class)->bind($operation, ['instance_plan' => self::Plan, 'reboot_observations' => []]);
    }

    public static function owns(Operation $operation): bool
    {
        return $operation->kind === FleetReboot::Kind && $operation->operation_version === 1
            && $operation->target_type === 'fleet' && $operation->parent_operation_id === null
            && $operation->lock_key === OperationStore::lockKey('fleet_reboot', $operation->target_id)
            && ($operation->state['swamp_run_id'] ?? null) === EngineRun::runIdOf($operation->id)
            && RustEngineWorker::owns($operation)
            && data_get($operation->state, 'engine.instance_plan') === self::Plan;
    }

    public function settle(int $id): void
    {
        DB::transaction(static function () use ($id): void {
            $operation = Operation::query()->lockForUpdate()->findOrFail($id);
            if ($operation->status->terminal()) {
                return;
            }
            $engine = ValidatedData::object($operation->state['engine'] ?? []);
            $finished = $engine['finished_ms'] ?? null;
            if ($finished === null) {
                return;
            }
            $started = $engine['started_ms'] ?? null;
            $outcome = ValidatedData::object($engine['instance_outcome'] ?? []);
            $result = ValidatedData::object($outcome['result'] ?? []);
            if (! self::owns($operation) || ! is_int($started) || ! is_int($finished) || $finished < $started
                || ! in_array($outcome['status'] ?? null, ['succeeded', 'failed', 'cancelled'], true)
                || ! is_array($result['nodes'] ?? null)) {
                throw new RuntimeException('engine.reboot_outcome_invalid');
            }
            app(FleetRebootProjection::class)->apply($operation, [
                'run_id' => EngineRun::runIdOf($id),
                'status' => $outcome['status'],
                'started_at' => Carbon::createFromTimestampMs($started)->toIso8601ZuluString(),
                'finished_at' => Carbon::createFromTimestampMs($finished)->toIso8601ZuluString(),
                'error_code' => $outcome['error_code'] ?? null,
                'result' => $result,
            ]);
        });
    }
}
