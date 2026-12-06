<?php

declare(strict_types=1);

namespace App\Domain\Instances;

use App\Domain\Nodes\ManagedUserAccount;
use App\Domain\Processes\ProcessInstallationBatch;
use App\Domain\Processes\ProcessTarget;
use App\Infrastructure\Engine\UnitStability;
use App\Infrastructure\Processes\SystemdProcessRenderer;
use App\Models\Operation;
use App\Models\Process;
use App\Support\ValidatedData;
use RuntimeException;
use SensitiveParameter;

/** Reuses the frozen parent Process batches for the signed host-systemd phases of Transfer. */
final readonly class RustInstanceTransferProcesses
{
    public function __construct(private ProcessInstallationBatch $batches, private SystemdProcessRenderer $renderer) {}

    /**
     * @param  array<int,ManagedUserAccount>  $accounts
     * @return array{source:list<array{id:int,name:string,node:int,mounts:list<string>,on_demand:bool,unit:string}>,destination:list<array{id:int,name:string,node:int,mounts:list<string>,on_demand:bool,unit:string}>}
     */
    public function render(Operation $operation, array $accounts): array
    {
        $render = function (Process $process, ProcessTarget $target, array $input, #[SensitiveParameter] array $material) use ($accounts): array {
            $node = $target->node->id;
            $account = $accounts[$node] ?? null;
            if ($account === null || $account->user !== $target->user || $target->user === 'root'
                || ($input['runtime'] ?? null) !== 'systemd' || ($input['desired'] ?? null) !== 'running'
                || ! is_bool($input['on_demand'] ?? null) || isset($input['container']) || isset($input['retired_name'])
                || ($input['variant'] ?? null) !== 'systemd'
                || $material['environment'] !== '# Orbit Process '.$process->id."\n") {
                throw new RuntimeException('instance.transfer_process_plan_unsupported');
            }

            return ['id' => $process->id, 'name' => $this->renderer->unitName($process), 'node' => $node,
                'mounts' => ValidatedData::stringList($input['required_mount_paths']),
                'on_demand' => $input['on_demand'],
                'unit' => $this->renderer->render($process, $target, $account)];
        };

        return [
            'source' => $this->batches->renderTransfer($operation, 'source_installations', $render),
            'destination' => $this->batches->renderTransfer($operation, 'destination_installations', $render),
        ];
    }

    /**
     * @param  array{source:list<array{id:int,name:string,node:int,mounts:list<string>,on_demand:bool,unit:string}>,destination:list<array{id:int,name:string,node:int,mounts:list<string>,on_demand:bool,unit:string}>}  $members
     * @return array<string,array<string,array<string,mixed>>>
     */
    public static function steps(#[SensitiveParameter] array $members, string $cutover): array
    {
        $stages = ['preflight' => [], 'quiesce' => [], 'install' => [], 'remove' => [], 'recovery' => []];
        $stable = [];
        foreach (['source', 'destination'] as $placement) {
            foreach ($members[$placement] as $member) {
                $id = $member['id'];
                $node = $member['node'];
                $unit = $member['name'];
                $path = '/etc/systemd/system/'.$unit;
                $sha256 = hash('sha256', $member['unit']);
                $stages['preflight']["read-{$placement}-unit-{$id}"] = [
                    'node' => $node, 'action' => 'file.read', 'input' => ['path' => $path],
                    'expect' => $placement === 'source'
                        ? ['state' => 'present', 'type' => 'file', 'sha256' => $sha256]
                        : ['state' => 'absent'],
                ];
                $stages['preflight']["read-{$placement}-process-environment-{$id}"] = [
                    'node' => $node, 'action' => 'file.read', 'input' => ['path' => "/etc/orbit/processes/{$id}"],
                    'expect' => ['state' => 'absent'],
                ];
                $remove = ['node' => $node, 'action' => 'file.delete_if_digest', 'input' => ['path' => $path, 'sha256' => $sha256]];
                $reload = ['node' => $node, 'action' => 'systemd.manager.ensure',
                    'input' => ['reloaded' => true, 'force' => true, 'budget_ms' => 20_000]];

                if ($placement === 'source') {
                    $stop = "stop-source-unit-{$id}";
                    $stages['quiesce'][$stop] = self::unit($node, $unit, false);
                    $stages['remove']["remove-source-unit-{$id}"] = $remove;
                    $stages['remove']["reload-source-manager-{$id}"] = $reload;
                    $stages['recovery']["restart-source-unit-{$id}"] = [
                        ...self::unit($node, $unit, true, $member['on_demand']), 'cleanup_after' => $stop, 'before_cutover' => $cutover,
                    ];

                    continue;
                }

                foreach ($member['mounts'] === [] ? ['/'] : $member['mounts'] as $index => $mount) {
                    $stages['install']["read-destination-mount-{$id}-{$index}"] = [
                        'node' => $node, 'action' => 'file.read', 'input' => ['path' => $mount], 'expect' => ['state' => 'present'],
                    ];
                }
                $write = "write-destination-unit-{$id}";
                $load = "load-destination-unit-{$id}";
                $stages['install'][$write] = [
                    'node' => $node, 'action' => 'file.create_if_absent', 'input' => ['path' => $path,
                        'content' => ['blob' => ['sha256' => $sha256]], 'owner' => ['user' => 'root', 'group' => 'root', 'mode' => '0644']],
                ];
                $stages['install'][$load] = $reload;
                $stages['install']["start-destination-unit-{$id}"] = self::unit($node, $unit, true, $member['on_demand']);
                $stages['install']["verify-destination-unit-{$id}"] = [
                    'node' => $node, 'action' => 'systemd.unit.read', 'input' => ['unit' => $unit, 'budget_ms' => 20_000],
                    'expect' => ['load_state' => 'loaded', 'active_state' => 'active',
                        'unit_file_state' => $member['on_demand'] ? 'disabled' : 'enabled'],
                ];
                // A unit that crash-loops reads `active` right after its start: read its restart count, and read it again once
                // every destination unit has started (UnitStability).
                $restarts = "read-destination-unit-restarts-{$id}";
                $read = ['unit' => $unit, 'budget_ms' => 20_000];
                $stages['install'][$restarts] = UnitStability::first($read, ['node' => $node]);
                $stable["verify-destination-unit-stable-{$id}"] = UnitStability::second($restarts, $read, ['node' => $node]);
                $stages['recovery']["stop-destination-unit-{$id}"] = [
                    ...self::unit($node, $unit, false), 'cleanup_after' => $load, 'before_cutover' => $cutover, 'requires_route_restore' => true,
                ];
                $stages['recovery']["remove-destination-unit-{$id}"] = [
                    ...$remove, 'cleanup_after' => $write, 'before_cutover' => $cutover, 'requires_route_restore' => true,
                ];
                $stages['recovery']["reload-destination-manager-{$id}"] = [
                    ...$reload, 'cleanup_after' => "remove-destination-unit-{$id}", 'before_cutover' => $cutover,
                ];
            }
        }

        $stages['install'] = [...$stages['install'], ...$stable];

        return $stages;
    }

    /** @return array<string,mixed> */
    private static function unit(int $node, string $unit, bool $start, bool $onDemand = false): array
    {
        return ['node' => $node, 'action' => 'systemd.unit.ensure', 'input' => [
            'unit' => $unit, 'enabled' => $start && ! $onDemand, 'state' => $start ? 'running' : 'stopped',
            'budget_ms' => 20_000, 'strict' => true, ...($start ? [] : ['final_stop' => true]),
        ]];
    }
}
