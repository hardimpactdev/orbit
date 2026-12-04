<?php

declare(strict_types=1);

namespace App\Domain\Processes;

use App\Domain\Engine\EngineTargetFence;
use App\Domain\Nodes\ManagedUserAccount;
use App\Domain\Nodes\Storage\StoragePath;
use App\Domain\Operations\DirectOperation;
use App\Domain\Operations\OperationStatus;
use App\Domain\Operations\OperationStore;
use App\Domain\Shared\LifecycleStatus;
use App\Domain\Shared\ResourceOperationException;
use App\Infrastructure\Engine\RustReceiptPlan;
use App\Infrastructure\Processes\SystemdProcessRenderer;
use App\Models\Instance;
use App\Models\Operation;
use App\Models\Process;
use App\Support\ValidatedData;
use Illuminate\Support\Facades\DB;

/** Installs the captured Process of a PHP-owned host checkout registration. */
final readonly class RustProcessInstallMember
{
    public const string Kind = 'process.install_instance_definitions';

    public const string Workflow = 'operation-instance-register-rust-member';

    private const array Actions = ['account.read', 'file.ensure', 'file.read', 'systemd.manager.ensure', 'systemd.unit.ensure', 'systemd.unit.read'];

    private const array Features = ['file.read_root', 'systemd.manager.ensure_files', 'systemd.unit.strict_parity'];

    public function __construct(private RustReceiptPlan $plans, private ProcessTargetResolver $targets,
        private ProcessOperationSecrets $secrets, private SystemdProcessRenderer $renderer, private DirectOperation $direct) {}

    /** @param array<string,mixed> $input */
    public function select(Instance $instance, array $input): ?int
    {
        if (! in_array(self::Kind, config()->array('orbit.rust_receipt_plans'), true)
            || ! $instance->placedOnAppDev() || $instance->runtime()->exists()
            || ($input['protect_environment'] ?? null) !== false || ($input['run_setup'] ?? null) !== true
            || data_get($input['setup'] ?? null, 'steps') !== [] || ($input['route_id'] ?? null) !== null) {
            return null;
        }
        $members = $input['members'] ?? null;
        if (! is_array($members) || ! array_is_list($members) || count($members) !== 1) {
            return null;
        }
        $member = ValidatedData::object($members[0]);
        $id = ValidatedData::integer($member['id']);
        $captured = ValidatedData::object($member['input']);
        $process = Process::query()->lockForUpdate()->findOrFail($id);
        if (! self::eligible($instance, $process, $captured)
            || ! $this->plans->available(self::Kind, $instance->node_id, self::Actions, self::Features)) {
            return null;
        }
        $target = $this->targets->forInstallation($process);
        if ($target->user !== $captured['account_user'] || $this->renderer->environmentContent($process, $target) !== self::emptyEnvironment($id)) {
            return null;
        }
        EngineTargetFence::free(OperationStore::lockKey('process', $id));
        if (Operation::query()->where('target_type', 'process')->where('target_id', $id)
            ->whereIn('status', OperationStatus::openValues())->lockForUpdate()->exists()) {
            throw new ResourceOperationException('operation.target_busy', 'Another Operation acts on this Process.', 409);
        }

        return $id;
    }

    /** @param array<string,mixed> $captured */
    private static function eligible(Instance $instance, Process $process, array $captured): bool
    {
        return Instance::isMorphType($process->owner_type) && $process->owner_id === $instance->id
            && $process->source_definition_id !== null && $process->status === LifecycleStatus::Provisioning
            && $process->systemd_activation_hash === null && ! $process->isDevServerPreset()
            && $process->id === ($captured['process_id'] ?? null) && $instance->node_id === ($captured['node_id'] ?? null)
            && ($captured['variant'] ?? null) === 'systemd' && ($captured['desired'] ?? null) === 'running'
            && ($captured['on_demand'] ?? null) === true && ($captured['activation_pending'] ?? null) === false
            && ($captured['required_mount_paths'] ?? null) === []
            && is_string($captured['account_user'] ?? null) && $captured['account_user'] !== 'root'
            && ! isset($captured['retired_runtime']) && ! isset($captured['container']);
    }

    public static function selected(Operation $operation): bool
    {
        return $operation->kind === 'instance.register' && is_int($operation->input['rust_process_member'] ?? null);
    }

    /** @return array{status:string} */
    public function advance(Operation $operation, string $run, int $id): array
    {
        return DB::transaction(function () use ($operation, $run, $id): array {
            $current = Operation::query()->lockForUpdate()->findOrFail($operation->id);
            $this->direct->assertRun($current, $run);
            if (! self::selected($current) || $current->input['rust_process_member'] !== $id
                || $current->lock_key !== OperationStore::lockKey('process', $id)) {
                throw new ResourceOperationException('operation.execution_forbidden', 'The registration has no signed Process member at this index.', 403);
            }
            if (RustReceiptPlan::nativeMember($current)) {
                $status = ValidatedData::nullableString(data_get($current->state, 'engine.receipt_outcome.status'));

                return ['status' => $status ?? 'pending'];
            }
            if ($current->cancel_requested_at !== null) {
                return ['status' => 'cancelled'];
            }
            if ($current->status !== OperationStatus::Running) {
                throw new ResourceOperationException('operation.run_unbound', 'The registration is not ready to install its Process.', 409);
            }
            $members = ProcessInstanceOperation::members($current);
            $instance = Instance::query()->whereKey($current->target_id)->where('node_id', $current->node_id)->firstOrFail();
            $process = Process::query()->lockForUpdate()->findOrFail($id);
            $captured = $members[0]['input'] ?? [];
            if (count($members) !== 1 || $members[0]['id'] !== $id || ! self::eligible($instance, $process, $captured)) {
                throw new ResourceOperationException('operation.execution_forbidden', 'The captured Process no longer matches the registration.', 403);
            }
            $target = $this->targets->forInstallation($process);
            $material = ValidatedData::object($this->secrets->materialFor($process, $target, $captured)->value);
            if ($material['environment'] !== self::emptyEnvironment($id)) {
                throw new ResourceOperationException('operation.execution_forbidden', 'The signed Process member requires an empty private environment.', 403);
            }
            $user = ValidatedData::string($captured['account_user']);
            $read = $this->plans->read($target->node->id, ['account' => ['account.read', ['user' => $user]]]);
            if ($read === null) {
                throw new ResourceOperationException('process.account_unavailable', 'The Process account could not be read.', 503);
            }
            $held = $read['account'];
            $home = ValidatedData::nullableString($held['home'] ?? null);
            if (($held['state'] ?? null) !== 'present' || ($held['user'] ?? null) !== $user
                || ! is_int($held['uid'] ?? null) || $held['uid'] <= 0 || ! is_string($held['group'] ?? null)
                || $home === null || strlen($home) > 4096 || StoragePath::tryParse($home) === null) {
                throw new ResourceOperationException('process.account_unavailable', 'The Process account is not usable.', 422);
            }
            $account = new ManagedUserAccount($user, $held['group'], $home);
            $steps = RustProcessLifecycle::install(self::Kind, ValidatedData::string($captured['name']), $id, $this->renderer->render($process, $target, $account));
            $this->plans->bindNativeMember($current, [
                'confirm-account' => ['action' => 'account.read', 'input' => ['user' => $user],
                    'expect' => ['state' => 'present', 'user' => $user, 'uid' => $held['uid'], 'group' => $held['group'], 'home' => $home]],
                ...$steps,
            ], $run);

            return ['status' => 'pending'];
        });
    }

    private static function emptyEnvironment(int $id): string
    {
        return '# Orbit Process '.$id."\n";
    }
}
