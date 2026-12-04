<?php

declare(strict_types=1);

namespace Orbit\Extensions\Conn\Domain;

use App\Domain\Shared\ResourceOperationException;
use App\Infrastructure\Engine\RustReceiptPlan;
use App\Models\Operation;
use Orbit\Extensions\Conn\Actions\AdmitConnEnvironmentRestartAction;

final readonly class ConnEnvironmentRestartPlan
{
    private const array Features = [
        'file.read_at', 'systemd.unit.read_guest_processes', 'systemd.unit.restart_guest_guard',
        'systemd.unit.restart_guest_members', 'http.probe.at', 'http.probe.body',
    ];

    public function __construct(private RustReceiptPlan $plans) {}

    /** @param array{project: string, name: string} $container
     * @return array<string, array<string, mixed>>|null
     */
    public function steps(int $node, array $container, string $name, string $environmentId, string $machineInfo, int $port): ?array
    {
        $kind = AdmitConnEnvironmentRestartAction::Kind;
        if (! in_array($kind, config()->array('orbit.rust_receipt_plans'), true)) {
            return null;
        }
        $at = ['instance' => $container];
        $unit = ['unit' => 't3.service', 'at' => $at];
        $steps = [
            'container' => ['action' => 'incus.instance.read', 'input' => [...$container, 'timeout_seconds' => 3], 'expect' => ['restart_read' => true]],
            'machine-info' => ['action' => 'file.read', 'input' => ['path' => '/etc/machine-info', 'at' => $at],
                'expect' => ['sha256' => hash('sha256', $machineInfo)]],
            'processes' => ['action' => 'systemd.unit.read', 'input' => [...$unit, 'processes' => true, 'budget_ms' => 3500], 'expect' => ['restart_read' => true]],
            'restart' => ['action' => 'systemd.unit.restart', 'input' => [...$unit, 'budget_ms' => 100_000], 'receipt_expect' => ['restart_receipt' => true]],
            'label' => ['action' => 'http.probe', 'input' => ['at' => $at, 'url' => "http://127.0.0.1:{$port}/.well-known/t3/environment",
                'answer' => 'body', 'budget_ms' => 2000], 'expect' => ['label' => $name, 'environmentId' => $environmentId]],
        ];
        if (! $this->plans->available($kind, $node, array_column($steps, 'action'), self::Features)) {
            throw new ResourceOperationException('conn.restart_unavailable', 'The Gateway or Instance Node cannot run the signed restart.', 503);
        }

        return $steps;
    }

    /** @param array<string, array<string, mixed>> $steps */
    public function bind(Operation $operation, array $steps): void
    {
        $this->plans->bind($operation, $steps);
    }
}
