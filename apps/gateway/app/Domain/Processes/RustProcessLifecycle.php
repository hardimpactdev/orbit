<?php

declare(strict_types=1);

namespace App\Domain\Processes;

use App\Domain\Engine\EngineRun;
use App\Domain\Shared\LifecycleStatus;
use App\Infrastructure\Engine\RustReceiptPlan;
use App\Models\Node;
use App\Models\Operation;
use App\Models\Process;
use App\Support\ValidatedData;
use LogicException;

/** Selects and binds the signed host-unit steps within ordinary Process admission. */
final readonly class RustProcessLifecycle
{
    public const array Kinds = ['process.create', 'process.destroy', 'process.update'];

    private const int Budget = 20_000;

    public function __construct(private RustReceiptPlan $receipts, private ProcessOperationSecrets $secrets, private ProcessTargetResolver $targets) {}

    /** @param array<string,mixed> $input
     * @return array<string,array<string,mixed>>
     */
    public function steps(string $kind, Process $process, array $input, bool $commandUpdate): array
    {
        if (! in_array($kind, self::Kinds, true)
            || ! in_array($kind, config()->array('orbit.rust_receipt_plans'), true)
            || $process->owner_type !== Node::class || $process->owner_id !== $input['node_id']
            || $process->source_definition_id !== null || isset($process->runtime_config['preset'])
            || $input['runtime'] !== 'systemd' || $input['variant'] !== 'systemd' || $input['on_demand'] !== false
            || $input['preserve_record'] !== false
            || isset($input['container']) || isset($input['retired_runtime'])) {
            return [];
        }
        if (! match ($kind) {
            'process.create' => $input['created'] === true && $input['desired'] === 'stopped' && $input['activation_pending'] === true,
            'process.destroy' => $process->status === LifecycleStatus::Active && $input['desired'] === 'running',
            'process.update' => $commandUpdate && $input['desired'] === 'running' && $input['activation_pending'] === true
                && $input['required_mount_paths'] === [],
        }) {
            return [];
        }
        $node = Node::query()->findOrFail(ValidatedData::integer($input['node_id']));
        if ($node->platform !== 'linux' || $node->status !== LifecycleStatus::Active || $node->placementEnvironment() !== 'development') {
            return [];
        }
        $features = ['systemd.unit.strict_parity', 'systemd.manager.ensure_files'];
        $features = [...$features, ...match ($kind) {
            'process.create' => ['systemd.manager.ensure_force', 'file.ensure.path_guard'],
            'process.destroy' => ['systemd.unit.read_runtime', 'systemd.unit.ensure_reset_failed'],
            'process.update' => ['systemd.manager.ensure_force', 'systemd.unit.ensure_try_restart', 'file.read_root'],
        }];
        if (! $this->receipts->available($kind, $node->id, ['file.ensure', 'file.read', 'systemd.manager.ensure', 'systemd.unit.ensure', 'systemd.unit.read'], $features)) {
            return [];
        }
        $unit = ValidatedData::string($input['name']);
        if ($kind === 'process.destroy') {
            return self::destroy($unit, $process->id);
        }
        $target = $this->targets->forInstallation($process);
        $material = ValidatedData::object($this->secrets->materialFor($process, $target, $input)->value);
        if ($material['environment'] !== '# Orbit Process '.$process->id."\n") {
            return [];
        }

        return self::install($kind, $unit, $process->id, ValidatedData::string($material['content']));
    }

    /** @return array<string,array<string,mixed>> */
    public static function install(string $kind, string $unit, int $id, string $unitBytes): array
    {
        $create = $kind === 'process.create';
        $updating = $kind === 'process.update';
        $member = $kind === RustProcessInstallMember::Kind;
        if (! $create && ! $updating && ! $member) {
            throw new LogicException('A signed Process installation kind is required.');
        }
        $path = '/etc/systemd/system/'.$unit;
        $marker = self::marker($id);
        $plan = ! $create
            ? ['check-mount' => self::readFile('/', ['state' => 'present', 'type' => 'directory'])]
            : [];
        $plan['publish-unit'] = ['action' => 'file.ensure', 'input' => [
            'path' => $path, 'state' => 'file', 'content' => ['blob' => ['base64' => base64_encode($unitBytes)]],
            'owner' => ['user' => 'root', 'group' => 'root', 'mode' => '0644'],
            ...($create ? ['expect_absent' => true] : []),
        ]];
        $plan['load-unit-file'] = [...self::manager($unit, $marker), 'when' => ['step' => 'publish-unit', 'changed' => true]];
        $read = ['action' => 'systemd.unit.read', 'input' => ['unit' => $unit, 'budget_ms' => self::Budget]];
        if ($updating) {
            $plan['pin-invocation'] = [...$read, 'expect' => ['load_state' => 'loaded'], 'capture' => true];
        }
        $policy = ['unit' => $unit, 'enabled' => $updating, 'state' => $create ? 'stopped' : 'running', 'budget_ms' => self::Budget, 'strict' => true];
        $plan['apply-unit'] = ['action' => 'systemd.unit.ensure', 'input' => $policy];
        if (! $member) {
            $plan['activate-unit-file'] = ['action' => 'systemd.manager.ensure', 'input' => ['reloaded' => true, 'force' => true, 'budget_ms' => self::Budget]];
        }
        if ($updating) {
            $plan['restart-pinned-run'] = ['action' => 'systemd.unit.ensure', 'input' => [
                'unit' => $unit, 'enabled' => true, 'budget_ms' => self::Budget, 'try_restart' => true,
            ], 'input_from' => ['step' => 'pin-invocation', 'field' => 'invocation_id', 'target' => 'from_invocation']];
        } elseif ($create) {
            $plan['final-stop'] = ['action' => 'systemd.unit.ensure', 'input' => [...$policy, 'final_stop' => true]];
        }
        $plan['verify-unit'] = [...$read, 'expect' => [
            'load_state' => 'loaded', 'active_state' => $create ? 'inactive' : 'active', 'unit_file_state' => $updating ? 'enabled' : 'disabled',
        ]];
        $plan['clear-reload-marker'] = self::absent($marker);

        return $plan;
    }

    /** @return array<string,array<string,mixed>> */
    private static function destroy(string $unit, int $id): array
    {
        $path = '/etc/systemd/system/'.$unit;
        $marker = self::marker($id);
        $read = ['action' => 'systemd.unit.read', 'input' => ['unit' => $unit, 'budget_ms' => self::Budget, 'runtime' => true]];
        $unloaded = ['load_state' => 'not-found', 'unit_file_state' => '', 'main_pid' => 0, 'control_pid' => 0, 'control_group' => '', 'job' => ''];
        $clean = ['active_state' => ['inactive', 'unknown'], 'sub_state' => ['dead', 'unknown']];

        return [
            'stop-unit' => ['action' => 'systemd.unit.ensure', 'input' => [
                'unit' => $unit, 'budget_ms' => self::Budget, 'strict' => true, 'enabled' => false, 'state' => 'stopped', 'final_stop' => true,
            ]],
            'remove-unit' => self::absent($path),
            'remove-environment' => self::absent('/etc/orbit/processes/'.$id, recursive: true),
            'reload-manager' => self::manager($unit, $marker),
            'read-unloaded-unit' => [...$read, 'expect' => $unloaded, 'capture' => true],
            'verify-unit-path' => self::readFile($path, ['state' => 'absent']),
            'verify-boot-link' => self::readFile('/etc/systemd/system/multi-user.target.wants/'.$unit, ['state' => 'absent']),
            'clear-failed-cache' => ['action' => 'systemd.unit.ensure', 'input' => [
                'unit' => $unit, 'budget_ms' => self::Budget, 'strict' => true, 'enabled' => false, 'reset_failed' => true,
            ], 'when' => ['step' => 'read-unloaded-unit', 'expect' => ['active_state' => 'failed', 'sub_state' => 'failed']]],
            'verify-unloaded-unit' => [...$read, 'expect' => $unloaded, 'expect_one_of' => $clean],
            'clear-reload-marker' => self::absent($marker),
        ];
    }

    private static function marker(int $id): string
    {
        return '/run/orbit-process-reload-'.$id;
    }

    /** @return array<string,mixed> */
    private static function manager(string $unit, string $marker): array
    {
        return ['action' => 'systemd.manager.ensure', 'input' => [
            'reloaded' => true, 'budget_ms' => self::Budget,
            'files' => ['nonce' => bin2hex(random_bytes(16)), 'marker' => $marker, 'units' => [$unit]],
        ]];
    }

    /** @return array<string,mixed> */
    private static function absent(string $path, bool $recursive = false): array
    {
        return ['action' => 'file.ensure', 'input' => ['path' => $path, 'state' => 'absent', ...($recursive ? ['recursive' => true] : [])]];
    }

    /** @param array<string,mixed> $expect
     * @return array<string,mixed>
     */
    private static function readFile(string $path, array $expect): array
    {
        return ['action' => 'file.read', 'input' => ['path' => $path], 'expect' => $expect];
    }

    /** @return array<string,mixed> */
    public static function outcome(Operation $operation): array
    {
        $engine = ValidatedData::object($operation->state['engine'] ?? null);
        $outcome = ValidatedData::object($engine['receipt_outcome']);
        $status = ValidatedData::string($outcome['status']);
        $failed = $status === 'failed';
        $timedOut = ($outcome['timed_out'] ?? false) === true;

        return [
            ...(new EngineRun($operation->id, [], ValidatedData::integer($engine['started_ms']), ValidatedData::integer($engine['finished_ms'])))->times(),
            'status' => $status,
            'error_code' => $timedOut ? 'operation.timed_out' : ($failed ? 'operation.native_failed' : null),
            ...($failed && ! $timedOut ? ['failure' => [
                'failed_step' => self::stepName(ValidatedData::string($outcome['failed_step'])),
                'stderr_recorded' => false,
            ]] : []),
        ];
    }

    private static function stepName(string $name): string
    {
        return match ($name) {
            'check-mount' => 'Check required mounts',
            'publish-unit', 'load-unit-file', 'pin-invocation', 'apply-unit' => 'Apply the unit',
            'activate-unit-file', 'reload-manager', 'clear-reload-marker' => 'Reload systemd',
            'restart-pinned-run' => 'Restart if changed',
            'final-stop', 'stop-unit' => 'Stop the unit',
            'verify-unit', 'verify-unloaded-unit' => 'Check the unit',
            'remove-unit' => 'Remove the unit',
            'remove-environment' => 'Remove the environment',
            'read-unloaded-unit' => 'Read removed unit state',
            'verify-unit-path' => 'Check unit removal',
            'verify-boot-link' => 'Check boot removal',
            'clear-failed-cache' => 'Clear failed unit cache',
            default => throw new LogicException('An admitted Process step is required.'),
        };
    }
}
