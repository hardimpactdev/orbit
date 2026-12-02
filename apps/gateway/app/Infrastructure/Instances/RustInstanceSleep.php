<?php

declare(strict_types=1);

namespace App\Infrastructure\Instances;

use App\Actions\Operations\StartOperationAction;
use App\Domain\Engine\Engine;
use App\Domain\Engine\EngineRun;
use App\Domain\Engine\MachineBus;
use App\Domain\Instances\DefaultInstanceName;
use App\Domain\Instances\InstanceContainer;
use App\Domain\Instances\InstanceHostIntent;
use App\Domain\Instances\InstanceRuntimePowerState;
use App\Domain\Instances\Power\ExecutorFence;
use App\Domain\Instances\Power\ExecutorPowerIntent;
use App\Domain\Instances\Power\ExecutorWake;
use App\Domain\Instances\Power\InstanceSleep;
use App\Domain\Nodes\RoleName;
use App\Domain\Operations\OperationIdempotency;
use App\Domain\Operations\OperationStatus;
use App\Domain\Operations\OperationStore;
use App\Domain\Operations\OperationVersions;
use App\Domain\Shared\LifecycleStatus;
use App\Domain\Shared\ResourceOperationException;
use App\Infrastructure\Engine\RustEngineWorker;
use App\Infrastructure\Executor\ExecutorJournalLookup;
use App\Models\Instance;
use App\Models\InstanceRuntime;
use App\Models\Operation;
use App\Models\OperationEngineStep;
use Illuminate\Http\Client\ConnectionException;
use Illuminate\Support\Facades\DB;
use Illuminate\Support\Facades\Http;
use Throwable;

/** The manual Sleep admission and the owning Node's read-only journal observation for the Rust worker. */
final readonly class RustInstanceSleep
{
    private const string Step = 'sleep';

    private const int Schema = 1;

    private const int JournalRetryMs = 10_000;

    public function __construct(private MachineBus $bus, private ExecutorJournalLookup $journal) {}

    public static function selected(): bool
    {
        return config()->string('orbit.rust_engine_socket') !== ''
            && ExecutorPowerIntent::enabled()
            && in_array(InstanceSleep::Kind, config()->array('orbit.engine.kinds'), true);
    }

    public static function owns(Operation $operation): bool
    {
        return $operation->kind === InstanceSleep::Kind && RustEngineWorker::owns($operation) && Engine::owns($operation);
    }

    /** @param array<string, mixed> $input */
    public function admit(Instance $instance, InstanceRuntime $runtime, array $input, string $caller, ?string $requestId): ?Operation
    {
        if ($runtime->power_state !== InstanceRuntimePowerState::Running || ($input['route'] ?? false) !== true
            || $runtime->incus_project !== InstanceHostIntent::Project || $runtime->container_name !== InstanceContainer::name($instance)
            || $runtime->node_id !== $instance->node_id || $instance->name === DefaultInstanceName::Name
            || ! $instance->node->roles->contains(static fn ($role): bool => $role->role === RoleName::AppDev && $role->status === LifecycleStatus::Active)
            || app(OperationIdempotency::class)->parent(InstanceSleep::Kind) !== null) {
            return null;
        }
        $version = OperationVersions::admit(InstanceSleep::Kind);
        $binding = [
            'schema' => self::Schema, 'operation_version' => $version, 'node_id' => $runtime->node_id, 'instance_id' => $instance->id,
            'runtime_id' => $runtime->id, 'project' => $runtime->incus_project, 'container' => $runtime->container_name,
            'marker' => $input['marker'], 't3_server' => $runtime->t3_port !== null,
        ];

        // The socket validates this snapshot and the Node capability. PHP still holds the Instance admission lock.
        try {
            $reply = Http::withoutRedirecting()->connectTimeout(1)->timeout(3)
                ->withOptions(['proxy' => '', 'curl' => [CURLOPT_UNIX_SOCKET_PATH => config()->string('orbit.rust_engine_socket')]])
                ->acceptJson()->post('http://127.0.0.1/engine/sleep/admit', $binding);
        } catch (ConnectionException) {
            throw self::unavailable();
        }
        if ($reply->status() === 412) {
            return null; // No advertised NATS Sleep capability on this Node.
        }
        if ($reply->status() !== 204) {
            throw self::unavailable();
        }

        // The ordinary store still binds the request identity and cancels an open fleet wait.
        $operation = app(StartOperationAction::class)->execute(InstanceSleep::Kind, 'instance', $instance->id, $runtime->node_id,
            [...$input, 'container' => ['instance_id' => $instance->id, 'project' => $runtime->incus_project, 'name' => $runtime->container_name],
                ExecutorPowerIntent::Managed => true, 'rust_sleep' => $binding], $caller, $requestId,
            lockKey: OperationStore::lockKey('instance', $instance->id), start: false);
        if (! $operation->wasRecentlyCreated) {
            return $operation;
        }
        if ($operation->operation_version !== $version) {
            throw self::unavailable();
        }

        $state = $operation->state ?? [];
        unset($state['swamp_start']);
        $operation->forceFill(['state' => [...$state, 'swamp_run_id' => EngineRun::runIdOf($operation->id), 'engine' => [
            'owner' => 'rust', 'admitted_ms' => Engine::nowMs(), 'finished_ms' => null,
        ]]])->save();
        OperationEngineStep::query()->create([
            'operation_id' => $operation->id, 'name' => self::Step, 'node_id' => $runtime->node_id, 'action' => self::Step,
            'target' => (string) $instance->id, 'after' => [], 'status' => 'pending', 'sends' => 0,
            'budget_ms' => ExecutorWake::CompletionSeconds * 1000, 'resend_ms' => self::JournalRetryMs,
            'on_failure' => false, 'optional' => false,
        ]);
        DB::afterCommit(function () use ($operation): void {
            try {
                $this->bus->publishStart($operation->id);
            } catch (Throwable $exception) {
                report($exception); // The reconciler can nudge a committed pending step.
            }
        });

        return $operation;
    }

    /** @return array{journal?: array{nonce: string, due_ms: int, state: string, line?: array<string, mixed>}} */
    public function deadline(Operation $operation): array
    {
        $step = OperationEngineStep::query()->where('operation_id', $operation->id)->where('name', self::Step)->first();
        $nonce = data_get($operation->state, 'engine.sleep_nonce');
        $signed = data_get($operation->state, ExecutorFence::Signed.'.'.self::Step.'.signed_ms');
        if ($step === null || $step->status !== 'sent' || $step->sends !== 1 || $step->first_sent_ms === null
            || $step->first_order_expires_ms === null || $step->resend_at_ms === null || $step->resend_at_ms > Engine::nowMs()
            || ! is_string($nonce) || ! is_int($signed) || ! ExecutorFence::holds($operation) || $operation->lock_key === null
            || ! in_array($operation->status, [OperationStatus::Running, OperationStatus::Interrupted], true)) {
            return [];
        }

        $observation = ['nonce' => $nonce, 'due_ms' => $step->resend_at_ms, 'state' => 'unknown'];
        try {
            $found = $this->journal->findStep($operation, self::Step, self::Step, $nonce, $step->first_order_expires_ms, $signed);
            $observation = is_array($found)
                ? [...$observation, 'state' => 'receipt', 'line' => $found]
                : [...$observation, 'state' => $found];
        } catch (Throwable $exception) {
            report($exception);
        }

        return ['journal' => $observation];
    }

    private static function unavailable(): ResourceOperationException
    {
        return new ResourceOperationException('instance.sleep_gateway_unavailable', 'The Gateway could not admit the signed Sleep.', 503);
    }
}
