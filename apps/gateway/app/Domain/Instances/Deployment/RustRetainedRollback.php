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
use App\Models\Instance;
use App\Models\Operation;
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
        ]);
    }

    /** @param array<string,mixed> $input */
    public function eligible(Instance $instance, array $input): bool
    {
        $environment = $input['direct_environment'] ?? [];
        if (($input['production_release']['retained'] ?? null) !== true
            || ($environment['sql_sha256'] ?? null) !== ProductionDatabaseEndpoints::routeDigest([])
            || ($environment['testing'] ?? null) !== null) {
            return false;
        }
        $units = app(ProductionContainerUnits::class)->forInstance($instance)['units'];

        return array_all($units, static fn (array $unit): bool => str_starts_with($unit['name'], 'orbit-process-'));
    }

    public function prepare(Operation $operation): void
    {
        DB::transaction(function () use ($operation): void {
            $current = Operation::query()->lockForUpdate()->findOrFail($operation->id);
            if ($current->status !== OperationStatus::Queued || $current->cancel_requested_at !== null
                || ! RustReceiptPlan::owns($current)
                || isset($current->state['engine']['receipt_plan']['intent'])
                || now()->getTimestampMs() >= $current->state['engine']['deadline_ms']) {
                return;
            }

            $state = $current->state ?? [];
            try {
                [$instance, $release, $material] = $this->production->admittedMaterial($current);
                $files = $this->environment->admittedFiles($current);
                $live = $instance->production_release;
                if ($current->kind !== OperationKinds::InstanceRollback || $release['expected_live'] !== ($live['live'] ?? null)
                    || ! is_string($live['artifact'] ?? null) || $material['legacy'] !== null || $material['timers'] !== []
                    || $files['sql'] !== [] || $files['testing'] !== null) {
                    throw new ResourceOperationException('operation.execution_forbidden', 'The retained release no longer matches the admitted Rust plan.', 409);
                }
                $node = (int) $current->node_id;
                $units = [];
                foreach ($material['units'] as $unit) {
                    $units[] = ['name' => $unit['name'], 'desired' => $unit['desired'],
                        'content' => $this->bus->putContent($node, $unit['content']),
                        ...isset($unit['environment_file']) ? ['environment_file' => [
                            'path' => $unit['environment_file']['path'],
                            'content' => $this->bus->putContent($node, $unit['environment_file']['content']),
                        ]] : [],
                    ];
                }
                $state['engine']['receipt_plan']['intent'] = ['rollback' => [
                    'live_artifact' => $live['artifact'], 'application_suffix' => $material['application_suffix'],
                    'routes' => $material['routes'], 'health_path' => $material['health_path'],
                    'environment' => $this->bus->putContent($node, $files['content']),
                    'units' => $units,
                ]];
            } catch (ResourceOperationException $exception) {
                $now = now()->getTimestampMs();
                $state['engine']['started_ms'] = $now;
                $state['engine']['finished_ms'] = $now;
                $state['engine']['start_pending'] = false;
                $state['engine']['receipt_outcome'] = ['status' => 'failed', 'error_code' => $exception->errorCode];
            }
            $current->forceFill(['state' => $state])->save();
        });
    }
}
