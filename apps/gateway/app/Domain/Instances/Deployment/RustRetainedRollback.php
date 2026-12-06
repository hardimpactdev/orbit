<?php

declare(strict_types=1);

namespace App\Domain\Instances\Deployment;

use App\Domain\Engine\MachineBus;
use App\Domain\Instances\Environment\NativeInstanceEnvironmentSync;
use App\Domain\Instances\Environment\ProductionDatabaseEndpoints;
use App\Domain\Operations\OperationKinds;
use App\Domain\Operations\OperationStatus;
use App\Domain\Shared\ResourceOperationException;
use App\Infrastructure\Engine\RustReceiptPlan;
use App\Infrastructure\Engine\UnitStability;
use App\Models\Instance;
use App\Models\Operation;
use App\Support\ValidatedData;
use Illuminate\Support\Facades\DB;

/** Rechecks the frozen retained release and binds private materials by Node-scoped content reference. */
final readonly class RustRetainedRollback
{
    public function __construct(
        private RustReceiptPlan $receipts,
        private ProductionContainerRelease $production,
        private NativeInstanceEnvironmentSync $environment,
        private MachineBus $bus,
    ) {}

    public function available(int $node): bool
    {
        return $this->receipts->available(OperationKinds::InstanceRollback, $node, [
            'account.read', 'config.apply', 'file.ensure', 'file.read', 'git.worktree.read',
            'http.probe', 'incus.config.ensure', 'incus.instance.ensure', 'incus.instance.read',
            'laravel.config.cache', 'php.extensions.read', 'systemd.manager.ensure',
            'systemd.unit.ensure', 'systemd.unit.read', 'tcp.send_queue.read',
        ], [
            'config.apply_guarded_link', 'file.read_link_revision', 'file.read_content',
            'file.read_at', 'file.read_guest_entries', 'file.ensure.guest_path_guard',
            'http.probe.expect', 'incus.instance.read_devices', 'incus.instance.read_ipv4',
            'systemd.manager.ensure_force_at', 'systemd.unit.ensure_at', 'systemd.unit.read_at', 'systemd.unit.read_guest_runtime',
            UnitStability::GuestFeature,
        ]);
    }

    /** @param array<string,mixed> $input */
    public function eligible(Instance $instance, array $input): bool
    {
        $environment = ValidatedData::object($input['direct_environment'] ?? []);
        $release = ValidatedData::object($input['production_release'] ?? []);
        if (($release['retained'] ?? null) !== true
            || ($environment['sql_sha256'] ?? null) !== ProductionDatabaseEndpoints::routeDigest([])
            || ($environment['testing'] ?? null) !== null) {
            return false;
        }
        $units = app(ProductionContainerUnits::class)->forInstance($instance)['units'];

        return array_all($units, static fn (array $unit): bool => str_starts_with(ValidatedData::string($unit['name']), 'orbit-process-'));
    }

    public function prepare(Operation $operation): void
    {
        DB::transaction(function () use ($operation): void {
            $current = Operation::query()->lockForUpdate()->findOrFail($operation->id);
            $state = $current->state ?? [];
            $engine = ValidatedData::object($state['engine'] ?? []);
            $plan = ValidatedData::object($engine['receipt_plan'] ?? []);
            if ($current->status !== OperationStatus::Queued || $current->cancel_requested_at !== null
                || ! RustReceiptPlan::owns($current) || isset($plan['intent'])
                || now()->getTimestampMs() >= ValidatedData::integer($engine['deadline_ms'])) {
                return;
            }

            try {
                [$instance, $release, $material] = $this->production->admittedMaterial($current);
                $files = $this->environment->admittedFiles($current);
                $live = $instance->production_release;
                if ($current->kind !== OperationKinds::InstanceRollback || $release['expected_live'] !== ($live['live'] ?? null)
                    || ! is_string($live['artifact'] ?? null) || $material['legacy'] !== null || $material['timers'] !== []
                    || $files['sql'] !== [] || $files['testing'] !== null) {
                    throw new ResourceOperationException('operation.execution_forbidden', 'The retained release no longer matches the admitted Rust plan.', 409);
                }
                $node = ValidatedData::integer($current->node_id);
                $definitions = $material['units'];
                if (! is_array($definitions) || ! array_is_list($definitions)) {
                    throw new ResourceOperationException('operation.execution_forbidden', 'The retained release unit definitions are invalid.', 409);
                }
                $units = [];
                foreach ($definitions as $definition) {
                    $unit = ValidatedData::object($definition);
                    $environmentFile = ValidatedData::object($unit['environment_file'] ?? []);
                    $units[] = ['name' => ValidatedData::string($unit['name']), 'desired' => ValidatedData::string($unit['desired']),
                        'content' => $this->bus->putContent($node, ValidatedData::string($unit['content'])),
                        ...$environmentFile === [] ? [] : ['environment_file' => [
                            'path' => ValidatedData::string($environmentFile['path']),
                            'content' => $this->bus->putContent($node, ValidatedData::string($environmentFile['content'])),
                        ]],
                    ];
                }
                $plan['intent'] = ['rollback' => [
                    'live_artifact' => $live['artifact'], 'application_suffix' => $material['application_suffix'],
                    'routes' => $material['routes'], 'health_path' => $material['health_path'],
                    'environment' => $this->bus->putContent($node, $files['content']),
                    'units' => $units,
                    // The planner reads the retained units twice, 10 s apart, before the switch; older rollbacks lack the marker.
                    'stability' => true,
                ]];
                $engine['receipt_plan'] = $plan;
            } catch (ResourceOperationException $exception) {
                $now = now()->getTimestampMs();
                $engine['started_ms'] = $now;
                $engine['finished_ms'] = $now;
                $engine['start_pending'] = false;
                $engine['receipt_outcome'] = ['status' => 'failed', 'error_code' => $exception->errorCode];
            }
            $current->forceFill(['state' => [...$state, 'engine' => $engine]])->save();
        });
    }
}
