<?php

declare(strict_types=1);

namespace App\Domain\Processes;

use App\Domain\Engine\EngineRun;
use App\Domain\Shared\LifecycleStatus;
use App\Domain\Shared\ResourceOperationException;
use App\Infrastructure\Engine\RustReceiptPlan;
use App\Infrastructure\Engine\UnitStability;
use App\Models\Node;
use App\Models\Operation;
use App\Models\OperationEngineStep;
use App\Models\Process;
use App\Support\ValidatedData;
use LogicException;

/**
 * Selects and binds the signed host-unit steps within ordinary Process admission. `process.create` of a Node-owned systemd
 * Process runs only on the executor (docs/cli/process/create.mmd): a Node that cannot run it refuses with 409
 * `process.executor_unavailable` before anything is recorded. Update and destroy keep their opt-in plans.
 */
final readonly class RustProcessLifecycle
{
    public const array Kinds = ['process.create', 'process.destroy', 'process.update'];

    private const int Budget = 20_000;

    /** The executor actions and features a Node reports to run `process.create`; a started unit also needs the stability read. */
    public const array CreateActions = ['account.read', 'file.ensure', 'file.read', 'systemd.manager.ensure', 'systemd.unit.ensure', 'systemd.unit.read'];

    public const array CreateFeatures = ['systemd.unit.strict_parity', 'systemd.manager.ensure_files', 'systemd.manager.ensure_force', 'file.ensure.owner_line'];

    public function __construct(private RustReceiptPlan $receipts, private ProcessOperationSecrets $secrets, private ProcessTargetResolver $targets) {}

    /** @param array<string,mixed> $input
     * @return array<string,array<string,mixed>>
     */
    public function steps(string $kind, Process $process, array $input, bool $commandUpdate): array
    {
        if ($kind === 'process.create') {
            return $this->createSteps($process, $input);
        }
        if (($kind !== 'process.destroy' && $kind !== 'process.update')
            || ! in_array($kind, config()->array('orbit.rust_receipt_plans'), true)
            || $process->owner_type !== Node::class || $process->owner_id !== $input['node_id']
            || $process->source_definition_id !== null || isset($process->runtime_config['preset'])
            || $input['runtime'] !== 'systemd' || $input['variant'] !== 'systemd' || $input['on_demand'] !== false
            || $input['preserve_record'] !== false
            || isset($input['container']) || isset($input['retired_runtime'])) {
            return [];
        }
        if (! match ($kind) {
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

    /**
     * Whether `process.create` runs on the executor: a Node-owned systemd Process with no container, Vite plan, preset, Project
     * definition, on-demand start, retired runtime or managed environment. Every other create keeps its Swamp workflow until its
     * slice moves; a managed environment (such as the AI Router collector's) waits for a sealed environment file.
     *
     * @param  array<string,mixed>  $input
     */
    public static function engineCreate(Process $process, array $input): bool
    {
        return $process->owner_type === Node::class && $process->owner_id === ($input['node_id'] ?? null)
            && ($input['runtime'] ?? null) === 'systemd' && ($input['variant'] ?? null) === 'systemd'
            && ! isset($input['container']) && ! isset($input['vite_plan']) && ($input['vite'] ?? null) === null
            && ! isset($process->runtime_config['preset']) && $process->source_definition_id === null
            && ($input['on_demand'] ?? null) === false && ! isset($input['retired_runtime'])
            && ($process->runtime_config['environment'] ?? []) === []
            && in_array($input['desired'] ?? null, ['running', 'stopped'], true);
    }

    /**
     * @param  array<string,mixed>  $input
     * @return array<string,array<string,mixed>>
     */
    private function createSteps(Process $process, array $input): array
    {
        if (! self::engineCreate($process, $input)) {
            return [];
        }
        $node = Node::query()->findOrFail(ValidatedData::integer($input['node_id']));
        $running = $input['desired'] === 'running';
        $features = [...self::CreateFeatures, ...($running ? [UnitStability::Feature] : [])];
        $actions = self::CreateActions;
        if ($node->platform !== 'linux' || $node->status !== LifecycleStatus::Active
            || ! $this->receipts->available('process.create', $node->id, $actions, $features, owned: true)) {
            throw new ResourceOperationException('process.executor_unavailable', "Node [{$node->name}] cannot run the Process create on its executor.", 409);
        }
        $target = $this->targets->forInstallation($process);
        $material = ValidatedData::object($this->secrets->materialFor($process, $target, $input)->value);
        // With no managed environment there is no environment file to write; anything else stays on Swamp (engineCreate).
        if ($material['environment'] !== '# Orbit Process '.$process->id."\n") {
            return [];
        }
        $mounts = array_values(array_map(ValidatedData::string(...), (array) ($input['required_mount_paths'] ?? [])));

        return self::create(ValidatedData::string($input['name']), $process->id, ValidatedData::string($material['content']), $running, $mounts, $target->user);
    }

    /**
     * The create plan of one Node-owned systemd unit. The unit file is published only when it is missing or already holds this
     * Process's own `X-Orbit-Process-ID` line; any other file there fails `file.owner_mismatch` and nothing changes. A started
     * unit must stay up across the two stability reads.
     *
     * @param  list<string>  $mounts
     * @return array<string,array<string,mixed>>
     */
    public static function create(string $unit, int $id, string $unitBytes, bool $running, array $mounts, string $user): array
    {
        $marker = self::marker($id);
        $plan = ['check-account' => ['action' => 'account.read', 'input' => ['user' => $user], 'expect' => ['state' => 'present']]];
        // The mounts the unit requires must be there before it starts; a stopped unit does not need them yet.
        if ($running) {
            foreach ($mounts === [] ? ['/'] : $mounts as $index => $mount) {
                $plan['check-mount'.($index === 0 ? '' : '-'.$index)] = self::readFile($mount, ['state' => 'present', 'type' => 'directory']);
            }
        }
        $plan['publish-unit'] = ['action' => 'file.ensure', 'input' => [
            'path' => '/etc/systemd/system/'.$unit, 'state' => 'file', 'content' => ['blob' => ['base64' => base64_encode($unitBytes)]],
            'owner' => ['user' => 'root', 'group' => 'root', 'mode' => '0644'], 'owner_line' => 'X-Orbit-Process-ID='.$id,
        ]];
        $plan['load-unit-file'] = [...self::manager($unit, $marker), 'when' => ['step' => 'publish-unit', 'changed' => true]];
        $policy = ['unit' => $unit, 'enabled' => $running, 'state' => $running ? 'running' : 'stopped', 'budget_ms' => self::Budget, 'strict' => true];
        $plan['apply-unit'] = ['action' => 'systemd.unit.ensure', 'input' => $policy];
        $plan['activate-unit-file'] = ['action' => 'systemd.manager.ensure', 'input' => ['reloaded' => true, 'force' => true, 'budget_ms' => self::Budget]];
        $read = ['unit' => $unit, 'budget_ms' => self::Budget];
        if ($running) {
            $plan['first-stability-read'] = UnitStability::first($read);
            $plan['second-stability-read'] = UnitStability::second('first-stability-read', $read);
        } else {
            $plan['final-stop'] = ['action' => 'systemd.unit.ensure', 'input' => [...$policy, 'final_stop' => true]];
        }
        $plan['verify-unit'] = ['action' => 'systemd.unit.read', 'input' => $read, 'expect' => [
            'load_state' => 'loaded', 'active_state' => $running ? 'active' : 'inactive', 'unit_file_state' => $running ? 'enabled' : 'disabled',
        ]];
        $plan['clear-reload-marker'] = self::absent($marker);

        return $plan;
    }

    /** @return array<string,array<string,mixed>> */
    public static function install(string $kind, string $unit, int $id, string $unitBytes): array
    {
        $updating = $kind === 'process.update';
        $member = $kind === RustProcessInstallMember::Kind;
        if (! $updating && ! $member) {
            throw new LogicException('A signed Process installation kind is required.');
        }
        $path = '/etc/systemd/system/'.$unit;
        $marker = self::marker($id);
        $plan = ['check-mount' => self::readFile('/', ['state' => 'present', 'type' => 'directory'])];
        $plan['publish-unit'] = ['action' => 'file.ensure', 'input' => [
            'path' => $path, 'state' => 'file', 'content' => ['blob' => ['base64' => base64_encode($unitBytes)]],
            'owner' => ['user' => 'root', 'group' => 'root', 'mode' => '0644'],
        ]];
        $plan['load-unit-file'] = [...self::manager($unit, $marker), 'when' => ['step' => 'publish-unit', 'changed' => true]];
        $read = ['action' => 'systemd.unit.read', 'input' => ['unit' => $unit, 'budget_ms' => self::Budget]];
        if ($updating) {
            $plan['pin-invocation'] = [...$read, 'expect' => ['load_state' => 'loaded'], 'capture' => true];
        }
        $policy = ['unit' => $unit, 'enabled' => $updating, 'state' => 'running', 'budget_ms' => self::Budget, 'strict' => true];
        $plan['apply-unit'] = ['action' => 'systemd.unit.ensure', 'input' => $policy];
        if (! $member) {
            $plan['activate-unit-file'] = ['action' => 'systemd.manager.ensure', 'input' => ['reloaded' => true, 'force' => true, 'budget_ms' => self::Budget]];
        }
        if ($updating) {
            $plan['restart-pinned-run'] = ['action' => 'systemd.unit.ensure', 'input' => [
                'unit' => $unit, 'enabled' => true, 'budget_ms' => self::Budget, 'try_restart' => true,
            ], 'input_from' => ['step' => 'pin-invocation', 'field' => 'invocation_id', 'target' => 'from_invocation']];
        }
        $plan['verify-unit'] = [...$read, 'expect' => [
            'load_state' => 'loaded', 'active_state' => 'active', 'unit_file_state' => $updating ? 'enabled' : 'disabled',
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
        $failedStep = $failed ? ValidatedData::string($outcome['failed_step']) : null;
        // A unit file that is not this Process's own: the publish refused to replace it.
        $foreign = $failedStep === 'publish-unit' && OperationEngineStep::query()->where('operation_id', $operation->id)
            ->where('name', 'publish-unit')->value('error_code') === 'file.owner_mismatch';

        return [
            ...(new EngineRun($operation->id, [], ValidatedData::integer($engine['started_ms']), ValidatedData::integer($engine['finished_ms'])))->times(),
            'status' => $status,
            'error_code' => $timedOut ? 'operation.timed_out' : ($foreign ? 'process.unit_foreign' : ($failed ? 'operation.native_failed' : null)),
            ...($failed && ! $timedOut ? ['failure' => [
                'failed_step' => self::stepName(ValidatedData::string($outcome['failed_step'])),
                'stderr_recorded' => false,
            ]] : []),
        ];
    }

    private static function stepName(string $name): string
    {
        if (str_starts_with($name, 'check-mount')) {
            return 'Check required mounts';
        }

        return match ($name) {
            'check-account' => 'Check the account',
            'first-stability-read', 'second-stability-read' => 'Verify it runs',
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
