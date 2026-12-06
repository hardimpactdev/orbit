<?php

declare(strict_types=1);

namespace App\Domain\Instances\Environment;

use App\Actions\Operations\StartOperationAction;
use App\Domain\DatabaseConnections\DatabaseConnectionEnvProjection;
use App\Domain\Instances\ContainerProcesses;
use App\Domain\Instances\InstanceContainer;
use App\Domain\Instances\InstanceRuntimePowerState;
use App\Domain\Instances\InstanceState;
use App\Domain\Operations\DirectOperation;
use App\Domain\Operations\DirectOperationProjection;
use App\Domain\Operations\OperationIdempotency;
use App\Domain\Operations\OperationStatus;
use App\Domain\Operations\OperationStore;
use App\Domain\Shared\ResourceOperationException;
use App\Domain\WebSocket\WebSocketAppEnvProjection;
use App\Infrastructure\Swamp\SwampCommandStep;
use App\Infrastructure\Swamp\SwampSshExecutionInput;
use App\Models\DatabaseConnectionTarget;
use App\Models\Instance;
use App\Models\Operation;
use App\Models\WebSocketAppTarget;
use App\Support\ValidatedData;
use Illuminate\Support\Facades\DB;

/**
 * `env:sync` on a container Instance. Orbit never renders an existing container's `.env` again, so this writes only the keys of the
 * Instance's attached connections, and the keys env:update stored since the last sync, into the file in place, removes the keys Orbit
 * wrote and no longer stores (a detach's), adds the network paths to their servers, and restarts what runs.
 * The values travel only as one vault copy; the Operation input and result hold key names.
 */
final readonly class ContainerConnectionEnvironment implements DirectOperationProjection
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
            $remove = $this->withdrawn($instance, $keys);
            $paths = app(InstanceContainer::class)->connectionPaths($instance, $runtime);
            $container = app(InstanceContainer::class)->intent($instance, $runtime);
            $running = $container['web_config'] === null ? [] : [InstanceContainer::FrankenPhpUnit];
            foreach (app(ContainerProcesses::class)->units($instance) as $unit) {
                if ($unit['desired'] === 'running') {
                    $running[] = $unit['name'];
                }
            }

            return app(StartOperationAction::class)->execute(self::Kind, 'instance', $instance->id, $instance->node_id, [
                'container' => ['instance_id' => $instance->id, 'project' => $container['project'], 'name' => $container['name'],
                    'acl' => $container['acl'], 'network' => $container['network'], 'bridge_cidr' => $container['bridge_cidr'],
                    'bridge_admitted_at' => $container['bridge_admitted_at'], 'environment_file' => $container['environment_file'],
                    'app_account' => $container['app_account']],
                'connection_environment' => ['keys' => $keys, 'remove' => $remove, ...$paths,
                    // The one composed NO_PROXY value when it is not the base, for the one guest writer; null leaves the container's files alone.
                    'proxy_environment' => $container['proxy_environment'] ?? null,
                    // What runs in the Instance: its own web unit and its running Process units. try-restart skips a stopped unit.
                    'refresh' => ['php' => $container['php'], 'application' => InstanceContainer::application($instance), 'units' => $running]],
            ], $caller, $requestId, lockKey: OperationStore::lockKey('instance', $instance->id));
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

    /**
     * The keys to remove: owned, no longer stored or rendered, and with a fingerprint of the value Orbit wrote for them
     * (`environment_written_fingerprints`, EnvironmentFingerprints). The writer then removes only an assignment with that value, so
     * a line Orbit never wrote, or one someone replaced or appended, stays.
     *
     * @param  list<string>  $keys  The keys this sync writes.
     * @return list<string>
     */
    public function withdrawn(Instance $instance, array $keys): array
    {
        $stored = array_keys(app(InstanceEnvironmentStore::class)->values($instance));
        $owned = array_intersect($instance->environment_owned_keys ?? [], array_keys($instance->environment_written_fingerprints ?? []));
        $remove = array_values(array_diff($owned, $stored, $keys));
        sort($remove, SORT_STRING);

        return $remove;
    }

    public function input(Operation $operation): array
    {
        $instance = Instance::query()->with('node')->findOrFail($operation->target_id);
        $plan = ValidatedData::object($operation->input['connection_environment']);
        $admitted = ValidatedData::stringList($plan['keys']);
        $lines = $this->lines($instance);
        // A plan admitted before removal existed has no `remove`: it runs as admitted, write-only. A plan with `remove`, also `[]`, is checked.
        $remove = array_key_exists('remove', $plan) ? $this->withdrawn($instance, array_keys($lines)) : null;
        if (array_keys($lines) !== $admitted || ($remove !== null && $remove !== ValidatedData::stringList($plan['remove']))) {
            throw new ResourceOperationException('env.connection_changed', 'The attached connections or the stored keys to write changed after admission; run env:sync again.', 409);
        }
        $secrets = ['connection_environment' => ['vault' => 'orbit-control-inputs', 'key' => 'instance-environment-'.$operation->id]];
        if (! $operation->status->terminal()) {
            $fingerprints = app(EnvironmentFingerprints::class);
            // The fingerprints of the exact lines this run writes; its projection keeps those of the keys its writer wrote.
            $fingerprints->stage($operation, $fingerprints->ofContent($instance->id, implode("\n", $lines)));
            $written = $instance->environment_written_fingerprints ?? [];
            $secrets['connection_environment'] = app(SwampCommandStep::class)->executionCopy('orbit-control-inputs', 'instance-environment-'.$operation->id,
                self::copy($lines, $remove === null ? null : array_intersect_key($written, array_flip($remove)), $fingerprints->key($instance->id)));
        }

        return ['intent' => [...$operation->input, 'ssh_execution' => app(SwampSshExecutionInput::class)->forNode($instance->node)],
            'execution_secrets' => $secrets];
    }

    /**
     * The vault copy the Node writer reads (swamp/ansible/instance_env_keys.py): `lines` is always a JSON object, also with no line,
     * so a removal-only sync is valid input. `remove` maps each key to withdraw to the fingerprint of the value Orbit wrote for it, with
     * the Instance's fingerprint key; both are left out for a plan admitted without `remove`.
     *
     * @param  array<string, string>  $lines
     * @param  array<string, string>|null  $remove
     */
    public static function copy(#[\SensitiveParameter] array $lines, ?array $remove, #[\SensitiveParameter] string $fingerprintKey): string
    {
        return json_encode(['lines' => (object) $lines, ...($remove === null ? [] : ['remove' => (object) $remove, 'fingerprint_key' => $fingerprintKey])],
            JSON_THROW_ON_ERROR | JSON_UNESCAPED_SLASHES);
    }

    public function apply(Operation $operation, array $data): Operation
    {
        return DB::transaction(function () use ($operation, $data): Operation {
            $wasTerminal = $operation->refresh()->status->terminal();
            $result = is_array($data['result'] ?? null) ? $data['result'] : [];
            $environment = is_array($result['environment'] ?? null) ? $result['environment'] : [];
            $projected = app(DirectOperation::class)->project($operation,
                [...$data, 'error_code' => $result['error_code'] ?? $data['error_code'] ?? null], $result);
            $passed = $projected->status === OperationStatus::Succeeded;
            // A failed run whose writer had already changed the file (a later restart failed) keeps the writer's receipt: those lines are
            // Orbit's writes all the same.
            if (! $wasTerminal && ($passed || ($projected->status->terminal() && ($environment['status'] ?? null) === 'changed'))) {
                $instance = Instance::query()->lockForUpdate()->findOrFail($operation->target_id);
                $plan = ValidatedData::object($operation->input['connection_environment']);
                $stored = array_keys(app(InstanceEnvironmentStore::class)->values($instance));
                // The lines the writer put into the file: proven Orbit's. A line found `unchanged` already held Orbit's value, so it counts
                // as owned, but proves no write; a `${...}` value the Project wrote stays the Project's.
                $wrote = [...ValidatedData::stringList($environment['written'] ?? []), ...ValidatedData::stringList($environment['added'] ?? [])];
                // A key to remove is no longer Orbit's: its line is gone, or it holds the Project's reference. A passed run settled every
                // admitted key; a failed one only those its receipt names.
                $admittedRemove = ValidatedData::stringList($plan['remove'] ?? []);
                $gone = $passed ? $admittedRemove : array_values(array_intersect($admittedRemove,
                    [...ValidatedData::stringList($environment['removed'] ?? []), ...ValidatedData::stringList($environment['kept'] ?? [])]));
                // Each written line's value is the one this run was handed: its staged fingerprint replaces the key's old one. A key without
                // one (a run started before fingerprints) proves no value, so it loses the old one too.
                $staged = app(EnvironmentFingerprints::class)->staged($operation, $instance);
                $written = $instance->environment_written_fingerprints ?? [];
                foreach ($wrote as $key) {
                    if (isset($staged[$key])) {
                        $written[$key] = $staged[$key];
                    } else {
                        unset($written[$key]);
                    }
                }
                $written = array_diff_key($written, array_flip($gone));
                ksort($written, SORT_STRING);
                $owned = [...($instance->environment_owned_keys ?? []), ...$wrote, ...ValidatedData::stringList($environment['unchanged'] ?? [])];
                if ($passed) {
                    // An owned key that is no longer stored, rendered or fingerprinted can never be removed: it is the owner's line.
                    $owned = array_intersect($owned, [...$stored, ...ValidatedData::stringList($plan['keys']), ...array_keys($written)]);
                }
                $owned = array_values(array_diff(array_unique($owned), $gone));
                sort($owned, SORT_STRING);
                $instance->forceFill(['environment_owned_keys' => $owned, 'environment_written_fingerprints' => $written === [] ? null : $written,
                    ...(($instance->environment_staged_fingerprints['operation'] ?? null) === $operation->id ? ['environment_staged_fingerprints' => null] : [])])->saveOrFail();
                if ($passed) {
                    // The admitted keys of env:update are written (or kept as the Project's reference): later syncs leave their lines alone.
                    // A key whose stored value is gone leaves the list too: only a new env:update marks it again. A failed run keeps the list.
                    $admitted = ValidatedData::stringList($plan['keys']);
                    $pending = array_values(array_intersect(array_diff($instance->environment_pending_keys ?? [], $admitted), $stored));
                    $instance->forceFill(['environment_pending_keys' => $pending === [] ? null : $pending])->saveOrFail();
                }
            }

            return $projected;
        });
    }
}
