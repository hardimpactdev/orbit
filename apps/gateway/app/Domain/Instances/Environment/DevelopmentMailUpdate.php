<?php

declare(strict_types=1);

namespace App\Domain\Instances\Environment;

use App\Actions\Operations\StartOperationAction;
use App\Domain\Engine\EngineRun;
use App\Domain\Instances\ContainerProcessCommands;
use App\Domain\Instances\DevelopmentMail;
use App\Domain\Instances\InstanceContainer;
use App\Domain\Instances\InstanceRuntimePowerState;
use App\Domain\Instances\InstanceState;
use App\Domain\Operations\DirectOperation;
use App\Domain\Operations\DirectOperationProjection;
use App\Domain\Operations\DirectOperationReceiptProjection;
use App\Domain\Operations\OperationIdempotency;
use App\Domain\Operations\OperationStatus;
use App\Domain\Operations\OperationStore;
use App\Domain\Shared\ResourceOperationException;
use App\Infrastructure\Engine\RustReceiptPlan;
use App\Infrastructure\Processes\SystemdProcessRenderer;
use App\Infrastructure\Swamp\SwampSshExecutionInput;
use App\Models\Instance;
use App\Models\Operation;
use App\Support\ValidatedData;
use Illuminate\Support\Facades\DB;
use RuntimeException;

/** Admission and terminal projection for the narrow current-file update, never a general environment sync. */
final readonly class DevelopmentMailUpdate implements DirectOperationProjection, DirectOperationReceiptProjection
{
    public const string Kind = 'instance.mail_update';

    public function start(Instance $instance, ?string $caller, ?string $requestId): Operation
    {
        if (($replay = app(OperationIdempotency::class)->replay(self::Kind)) !== null) {
            return $replay;
        }

        return DB::transaction(function () use ($instance, $caller, $requestId): Operation {
            $instance = Instance::query()->with(['node', 'project'])->lockForUpdate()->findOrFail($instance->id);
            $runtime = $instance->runtime()->first();
            if ($runtime === null) {
                throw new ResourceOperationException('operation.kind_unavailable', 'Mail update requires a container Instance.', 409);
            }
            $endpoint = app(DevelopmentMail::class)->forInstance($instance);
            if ($instance->placementEnvironment() !== 'development' || $endpoint === null) {
                throw new ResourceOperationException('instance.host_unavailable', 'This placement has no development Mailpit endpoint.', 409);
            }
            if ($instance->status !== InstanceState::Active
                || Operation::query()->where('target_type', 'process')->whereIn('target_id', $instance->processes()->select('id'))
                    ->whereNotIn('status', OperationStatus::terminalValues())->exists()) {
                throw new ResourceOperationException('instance.lifecycle_busy', 'The Instance has unfinished lifecycle work.', 409);
            }
            if ($runtime->power_state !== InstanceRuntimePowerState::Running) {
                throw new ResourceOperationException('process.target_inactive', 'The container is stopped; mail update does not start it.', 409);
            }
            $container = app(InstanceContainer::class)->intent($instance, $runtime);
            $units = $container['web_config'] === null ? [] : [InstanceContainer::FrankenPhpUnit];
            foreach ($instance->processes()->where('runtime', 'systemd')->where('status', 'active')->where('desired_state', 'running')->get() as $process) {
                $command = $process->runtime_config['command'] ?? [];
                $index = is_array($command) && array_is_list($command) && array_all($command, static fn (mixed $argument): bool => is_string($argument))
                    ? app(ContainerProcessCommands::class)->commandIndex($command) : null;
                if ($index !== null && preg_match('/^php(?:[0-9]+[.][0-9]+)?$/', basename($command[$index])) === 1
                    && basename($command[$index + 1] ?? '') === 'artisan'
                    && in_array($command[$index + 2] ?? null, ['queue:work', 'queue:listen', 'horizon'], true)) {
                    $units[] = app(SystemdProcessRenderer::class)->unitName($process);
                }
            }
            $refresh = ['php' => $container['php'], 'application' => InstanceContainer::application($instance),
                'units' => array_values(array_unique($units))];

            $receipts = app(RustReceiptPlan::class);
            $rust = $receipts->available(self::Kind, $instance->node_id,
                ['account.read', 'file.read', 'file.ensure', 'systemd.unit.read', 'systemd.unit.ensure', 'systemd.manager.ensure',
                    'tcp.listen.read', 'incus.acl.read', 'incus.acl.ensure', 'incus.bridge_endpoint.ensure', 'dotenv.ensure', 'laravel.config.clear'],
                ['file.read_at', 'file.read_content', 'file.read_guest_prefix', 'file.ensure.guest_path_guard', 'file.ensure.path_guard',
                    'systemd.unit.read_effective', 'systemd.unit.ensure_at', 'systemd.unit.ensure_try_restart_at', 'systemd.unit.ensure_preserve_enabled',
                    'systemd.manager.ensure_force_at', 'tcp.listen.read_at', 'incus.acl.ensure_etag', 'dotenv.ensure_guest_literal']);
            if ($rust) {
                $at = ['instance' => ['project' => $container['project'], 'name' => $container['name']]];
                $accounts = $receipts->read($instance->node_id, [
                    'app' => ['account.read', ['at' => $at, 'user' => 'www-data']],
                    'old' => ['account.read', ['at' => $at, 'user' => 'orbit']],
                ]);
                $rust = ($accounts['app']['state'] ?? null) === 'present' && ($accounts['app']['uid'] ?? null) === 33
                    && ($accounts['old']['state'] ?? null) === 'absent';
            }
            $operation = app(StartOperationAction::class)->execute(self::Kind, 'instance', $instance->id, $instance->node_id,
                ['container' => $container, 'mail_refresh' => $refresh], $caller, $requestId,
                lockKey: OperationStore::lockKey('instance', $instance->id), start: ! $rust);
            if ($rust) {
                $receipts->bind($operation, [], dynamic: true);
            }

            return $operation;
        });
    }

    public function input(Operation $operation): array
    {
        $instance = Instance::query()->with('node')->findOrFail($operation->target_id);

        return ['intent' => [...$operation->input,
            'ssh_execution' => app(SwampSshExecutionInput::class)->forNode($instance->node)]];
    }

    public function apply(Operation $operation, array $data): Operation
    {
        $result = is_array($data['result'] ?? null) ? $data['result'] : [];

        return app(DirectOperation::class)->project($operation,
            [...$data, 'error_code' => $result['error_code'] ?? $data['error_code'] ?? null], $result);
    }

    public function applyReceipt(Operation $operation): void
    {
        DB::transaction(function () use ($operation): void {
            $current = Operation::query()->lockForUpdate()->findOrFail($operation->id);
            if ($current->status->terminal() || $current->kind !== self::Kind || ! RustReceiptPlan::owns($current)) {
                return;
            }
            $engine = ValidatedData::object($current->state['engine'] ?? []);
            $outcome = ValidatedData::object($engine['receipt_outcome'] ?? []);
            $status = ValidatedData::nullableString($outcome['status'] ?? null);
            $started = $engine['started_ms'] ?? null;
            $finished = $engine['finished_ms'] ?? null;
            if (! is_int($started) || ! is_int($finished) || $finished < $started
                || ! in_array($status, ['succeeded', 'failed', 'cancelled'], true)) {
                throw new RuntimeException('engine.mail_update_outcome_invalid');
            }
            $code = null;
            $result = [];
            if ($status === 'succeeded') {
                $result = ValidatedData::object($engine['receipt_result'] ?? []);
                if (! is_array($result['mail'] ?? null) || ($result['mail']['ports'] ?? null) !== [1025, 2525]) {
                    throw new RuntimeException('engine.mail_update_outcome_invalid');
                }
            } elseif ($status === 'failed') {
                $code = match (true) {
                    ($outcome['timed_out'] ?? false) === true => 'operation.timed_out',
                    ($outcome['failed_step'] ?? null) === 'edit-mailer' => 'env.configuration_invalid',
                    ($outcome['failed_step'] ?? null) === 'check-proxy-binary' => 'instance.host_unavailable',
                    default => ValidatedData::nullableString($outcome['error_code'] ?? null) ?? 'instance.mail_update_failed',
                };
                $result['error_code'] = $code;
            }
            $this->apply($current, [
                ...(new EngineRun($current->id, [], $started, $finished))->times(),
                'status' => $status, 'error_code' => $code, 'result' => $result,
            ]);
        });
    }
}
