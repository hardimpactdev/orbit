<?php

declare(strict_types=1);

namespace App\Domain\Instances\Environment;

use App\Actions\Operations\StartOperationAction;
use App\Domain\DatabaseConnections\DatabaseConnectionEnvProjection;
use App\Domain\Engine\EngineRun;
use App\Domain\Instances\ContainerProcesses;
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
use App\Domain\WebSocket\WebSocketAppEnvProjection;
use App\Infrastructure\Engine\EngineBus;
use App\Infrastructure\Engine\RustReceiptPlan;
use App\Infrastructure\Swamp\SwampCommandStep;
use App\Infrastructure\Swamp\SwampSshExecutionInput;
use App\Models\DatabaseConnectionTarget;
use App\Models\Instance;
use App\Models\Operation;
use App\Models\WebSocketAppTarget;
use App\Support\ValidatedData;
use Illuminate\Support\Facades\DB;
use RuntimeException;

/**
 * `env:sync` on a container Instance. Orbit never renders an existing container's `.env` again, so this writes only the keys of the
 * Instance's attached connections, and the keys env:update stored since the last sync, into the file in place, adds the network paths to their servers, and restarts what runs.
 * The values travel only as one vault copy; the Operation input and result hold key names.
 */
final readonly class ContainerConnectionEnvironment implements DirectOperationProjection, DirectOperationReceiptProjection
{
    public const string Kind = 'instance.connection_environment';

    public function start(Instance $instance, ?string $caller, ?string $requestId): Operation
    {
        if (($replay = app(OperationIdempotency::class)->replay(self::Kind)) !== null) {
            return $replay;
        }

        return DB::transaction(function () use ($instance, $caller, $requestId): Operation {
            $instance = Instance::query()->with(['node', 'project'])->lockForUpdate()->findOrFail($instance->id);
            $runtime = $instance->runtime()->first();
            if ($runtime === null) {
                throw new ResourceOperationException('operation.kind_unavailable', 'This Operation needs a container Instance.', 409);
            }
            if ($instance->status !== InstanceState::Active
                || Operation::query()->where('target_type', 'process')->whereIn('target_id', $instance->processes()->select('id'))
                    ->whereNotIn('status', OperationStatus::terminalValues())->exists()) {
                throw new ResourceOperationException('instance.lifecycle_busy', 'The Instance has unfinished lifecycle work.', 409);
            }
            if ($runtime->power_state !== InstanceRuntimePowerState::Running) {
                throw new ResourceOperationException('process.target_inactive', 'The container is stopped; env:sync does not start it.', 409);
            }
            // With no key to write, the run still reconciles the websocket path: a removed app closes it in the running container.
            $keys = array_keys($this->lines($instance));
            $paths = app(InstanceContainer::class)->connectionPaths($instance, $runtime);
            $container = app(InstanceContainer::class)->intent($instance, $runtime);
            $running = $container['web_config'] === null ? [] : [InstanceContainer::FrankenPhpUnit];
            foreach (app(ContainerProcesses::class)->units($instance) as $unit) {
                if ($unit['desired'] === 'running') {
                    $running[] = $unit['name'];
                }
            }

            $input = [
                'container' => ['instance_id' => $instance->id, 'project' => $container['project'], 'name' => $container['name'],
                    'acl' => $container['acl'], 'network' => $container['network'], 'bridge_cidr' => $container['bridge_cidr'],
                    'bridge_admitted_at' => $container['bridge_admitted_at'], 'environment_file' => $container['environment_file'],
                    'app_account' => $container['app_account']],
                'connection_environment' => ['keys' => $keys, ...$paths,
                    // The one composed NO_PROXY value when it is not the base, for the one guest writer; null leaves the container's files alone.
                    'proxy_environment' => $container['proxy_environment'] ?? null,
                    // What runs in the Instance: its own web unit and its running Process units. try-restart skips a stopped unit.
                    'refresh' => ['php' => $container['php'], 'application' => InstanceContainer::application($instance), 'units' => $running]],
            ];
            $receiptPlan = app(RustReceiptPlan::class);
            $rust = $instance->placementEnvironment() === 'development'
                && $input['connection_environment']['proxy_environment'] === null
                && $receiptPlan->available(self::Kind, $instance->node_id,
                    ['account.read', 'incus.acl.read', 'incus.acl.ensure', 'incus.bridge_endpoint.ensure', 'ufw.rule.list', 'ufw.ensure_rule', 'file.line.ensure',
                        'dotenv.ensure', 'systemd.unit.read', 'systemd.unit.ensure', 'laravel.config.clear'],
                    ['incus.acl.ensure_etag', 'ufw.ensure_rule_tuple', 'ufw.ensure_rule_fenced', 'file.line.ensure_at',
                        'dotenv.ensure_guest_report', 'systemd.unit.read_effective', 'systemd.unit.ensure_try_restart_at']);
            if ($rust && $keys !== []) {
                $at = ['instance' => ['name' => $container['name'], 'project' => $container['project']]];
                $accounts = $receiptPlan->read($instance->node_id, [
                    'app' => ['account.read', ['at' => $at, 'user' => 'www-data']],
                    'old' => ['account.read', ['at' => $at, 'user' => 'orbit']],
                ]);
                $rust = ($accounts['app']['state'] ?? null) === 'present' && ($accounts['app']['uid'] ?? null) === 33
                    && ($accounts['old']['state'] ?? null) === 'absent';
            }
            $operation = app(StartOperationAction::class)->execute(self::Kind, 'instance', $instance->id, $instance->node_id,
                $input, $caller, $requestId, lockKey: OperationStore::lockKey('instance', $instance->id), start: ! $rust);
            if ($rust) {
                $receiptPlan->bind($operation, [], dynamic: true);
            }

            return $operation;
        });
    }

    /** Publish the admitted key values before the Rust worker can claim the start. Only their digest reaches the order. */
    public function publish(Operation $operation): bool
    {
        return DB::transaction(function () use ($operation): bool {
            $current = Operation::query()->lockForUpdate()->findOrFail($operation->id);
            $input = $current->input;
            $intent = ValidatedData::object($input['connection_environment'] ?? []);
            if ($current->kind !== self::Kind || $current->status !== OperationStatus::Queued || $current->cancel_requested_at !== null
                || ! RustReceiptPlan::owns($current) || ($intent['keys'] ?? []) === [] || isset($intent['lines_sha256'])) {
                return true;
            }
            $lines = $this->lines(Instance::query()->findOrFail($current->target_id));
            if (array_keys($lines) !== $intent['keys']) {
                $at = now()->getTimestampMs();
                $this->apply($current, [
                    ...(new EngineRun($current->id, [], $at, $at))->times(),
                    'status' => 'failed', 'error_code' => 'env.connection_changed', 'result' => [],
                ]);

                return false;
            }
            $content = json_encode(['lines' => $lines], JSON_THROW_ON_ERROR | JSON_UNESCAPED_SLASHES);
            $reference = app(EngineBus::class)->putContent(ValidatedData::integer($current->node_id), $content);
            $intent['lines_sha256'] = $reference['sha256'];
            $input['connection_environment'] = $intent;
            $current->forceFill(['input' => $input])->saveOrFail();

            return true;
        });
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
                throw new RuntimeException('engine.connection_environment_outcome_invalid');
            }
            $code = null;
            $result = [];
            if ($status === 'succeeded') {
                $result = ValidatedData::object($engine['receipt_result'] ?? []);
                if (! is_array($result['environment'] ?? null) || ! is_array($result['network'] ?? null) || ! is_array($result['restarted'] ?? null)) {
                    throw new RuntimeException('engine.connection_environment_outcome_invalid');
                }
            } elseif ($status === 'failed') {
                $code = match (true) {
                    ($outcome['timed_out'] ?? false) === true => 'operation.timed_out',
                    ($outcome['failed_step'] ?? null) === 'edit-environment' => 'env.configuration_invalid',
                    default => ValidatedData::nullableString($outcome['error_code'] ?? null) ?? 'operation.native_failed',
                };
            }
            $this->apply($current, [
                ...(new EngineRun($current->id, [], $started, $finished))->times(),
                'status' => $status, 'error_code' => $code, 'result' => $result,
            ]);
        });
    }

    /**
     * The `.env` line of each key of each attached connection, rendered from the connection records now, as the create renders them.
     *
     * @return array<string, string>
     */
    public function lines(Instance $instance): array
    {
        $projection = app(DatabaseConnectionEnvProjection::class);
        $lines = [];
        // Each key env:update stored since the last sync, once; a connection's own line below wins.
        $pending = $instance->environment_pending_keys ?? [];
        $values = $pending === [] ? [] : array_intersect_key(app(InstanceEnvironmentStore::class)->values($instance), array_flip($pending));
        if ($values !== []) {
            // Rendered as a full render renders them, so `{{instance.domain}}` names this Instance's Route.
            $context = app(InstanceEnvironmentContextResolver::class)->resolve($instance, requireActiveNode: true);
            foreach ($values as $key => $value) {
                $lines[$key] = rtrim(app(InstanceEnvironmentRenderer::class)->render($context, [$key => $value]), "\n");
            }
        }
        foreach (DatabaseConnectionTarget::query()->with('databaseConnection')->where('instance_id', $instance->id)->orderBy('id')->get() as $target) {
            $projected = $projection->project($target->databaseConnection, $target->prefix, $target->network, $instance->node);
            foreach ($projected['values'] as $key => $value) {
                $lines[$key] = $key.'='.InstanceEnvironmentRenderer::quote($value);
            }
        }
        // The Instance's websocket app: its keys as the attach stored them, the one source (docs/reference/websocket-apps.md#reach-from-a-container).
        if (WebSocketAppTarget::query()->where('instance_id', $instance->id)->exists()) {
            $stored = app(InstanceEnvironmentStore::class)->values($instance);
            foreach (WebSocketAppEnvProjection::Keys as $key) {
                if (isset($stored[$key])) {
                    $lines[$key] = $key.'='.InstanceEnvironmentRenderer::quote($stored[$key]);
                }
            }
        }
        ksort($lines, SORT_STRING);

        return $lines;
    }

    public function input(Operation $operation): array
    {
        $instance = Instance::query()->with('node')->findOrFail($operation->target_id);
        $admitted = ValidatedData::stringList(ValidatedData::object($operation->input['connection_environment'])['keys']);
        $lines = $this->lines($instance);
        if (array_keys($lines) !== $admitted) {
            throw new ResourceOperationException('env.connection_changed', 'The attached connections or the stored keys to write changed after admission; run env:sync again.', 409);
        }
        $secrets = ['connection_environment' => ['vault' => 'orbit-control-inputs', 'key' => 'instance-environment-'.$operation->id]];
        if (! $operation->status->terminal()) {
            $secrets['connection_environment'] = app(SwampCommandStep::class)->executionCopy('orbit-control-inputs', 'instance-environment-'.$operation->id,
                json_encode(['lines' => $lines], JSON_THROW_ON_ERROR | JSON_UNESCAPED_SLASHES));
        }

        return ['intent' => [...$operation->input, 'ssh_execution' => app(SwampSshExecutionInput::class)->forNode($instance->node)],
            'execution_secrets' => $secrets];
    }

    public function apply(Operation $operation, array $data): Operation
    {
        return DB::transaction(function () use ($operation, $data): Operation {
            $wasTerminal = $operation->refresh()->status->terminal();
            $result = is_array($data['result'] ?? null) ? $data['result'] : [];
            $environment = is_array($result['environment'] ?? null) ? $result['environment'] : [];
            $projected = app(DirectOperation::class)->project($operation,
                [...$data, 'error_code' => $result['error_code'] ?? $data['error_code'] ?? null], $result);
            if (! $wasTerminal && $projected->status === OperationStatus::Succeeded) {
                // The keys Orbit now holds in the file; a `${...}` value the Project wrote stays the Project's.
                $instance = Instance::query()->lockForUpdate()->findOrFail($operation->target_id);
                $keys = [...($instance->environment_owned_keys ?? []), ...ValidatedData::stringList($environment['written'] ?? []),
                    ...ValidatedData::stringList($environment['added'] ?? []), ...ValidatedData::stringList($environment['unchanged'] ?? [])];
                $keys = array_values(array_unique($keys));
                sort($keys, SORT_STRING);
                // The admitted keys of env:update are written (or kept as the Project's reference): later syncs leave their lines alone.
                $admitted = ValidatedData::stringList(ValidatedData::object($operation->input['connection_environment'])['keys']);
                // A key whose stored value is gone leaves the list too: only a new env:update marks it again.
                $stored = array_keys(app(InstanceEnvironmentStore::class)->values($instance));
                $pending = array_values(array_intersect(array_diff($instance->environment_pending_keys ?? [], $admitted), $stored));
                $instance->forceFill(['environment_owned_keys' => $keys, 'environment_pending_keys' => $pending === [] ? null : $pending])->saveOrFail();
            }

            return $projected;
        });
    }
}
