<?php

declare(strict_types=1);

namespace App\Infrastructure\Schedules;

use App\Domain\Engine\EngineKinds;
use App\Domain\Instances\InstanceState;
use App\Domain\Nodes\RoleName;
use App\Domain\Operations\NodeWorkAdmission;
use App\Domain\Operations\OperationIdempotency;
use App\Domain\Operations\OperationVersions;
use App\Domain\Schedules\DesiredTimerState;
use App\Domain\Schedules\ScheduleEnableEngineFlow;
use App\Domain\Schedules\ScheduleOperationAdmission;
use App\Domain\Schedules\ScheduleTrigger;
use App\Domain\Shared\LifecycleStatus;
use App\Domain\Shared\ResourceOperationException;
use App\Models\Instance;
use App\Models\Node;
use App\Models\Operation;
use App\Models\Schedule;
use DateTimeImmutable;
use Illuminate\Http\Client\ConnectionException;
use Illuminate\Http\Request;
use Illuminate\Support\Facades\Http;

/** Selects the durable owner under the ordinary Schedule API middleware. */
final readonly class RustScheduleEnable
{
    public function __construct(
        private ScheduleOperationAdmission $admission,
        private EngineKinds $engine,
        private NodeWorkAdmission $nodeWork,
        private OperationIdempotency $identity,
    ) {}

    public function admit(Request $request, Schedule $schedule): ?Operation
    {
        $kind = ScheduleEnableEngineFlow::Kind;
        $socket = config()->string('orbit.rust_schedule_enable_socket');
        $caller = $request->user();
        if ($socket === '' || config()->string('orbit.rust_engine_socket') === ''
            || ! $caller instanceof Node || ! in_array($kind, config()->array('orbit.engine.kinds'), true)) {
            return null;
        }
        if (($previous = $this->identity->replay($kind)) !== null) {
            return $previous;
        }
        if ($schedule->trigger !== ScheduleTrigger::Node || $schedule->status !== LifecycleStatus::Active
            || ! Instance::isMorphType($schedule->target_type) || $schedule->desired_timer_state !== DesiredTimerState::Disabled
            || $schedule->last_run_at !== null || ! self::hasFutureCalendar($schedule->calendar)) {
            return null;
        }
        $instance = Instance::query()->with('node.roles')->find($schedule->target_id);
        $node = $instance?->node;
        if ($instance === null || $node === null || $node->id !== $schedule->host_node_id
            || $instance->status !== InstanceState::Active || $instance->provisioning_step !== 'active'
            || $node->status !== LifecycleStatus::Active || $node->platform !== 'linux' || ! $node->wireguard_ip
            || ! $instance->placedOnAppDev()
            || ! $node->roles->contains(fn ($role): bool => $role->role === RoleName::AppDev && $role->status === LifecycleStatus::Active)
            || $instance->runtime()->exists()
            || Operation::query()->whereIn('kind', [$kind, 'schedule.run'])->where('input->id', $schedule->id)->exists()) {
            return null;
        }
        $input = $this->admission->inputFor($schedule, 'enable', caller: $caller);
        $probe = new Operation(['kind' => $kind, 'target_type' => 'instance_schedules', 'target_id' => $instance->id,
            'node_id' => $node->id, 'input' => $input]);
        if (! $this->engine->routes($probe)) {
            return null;
        }
        $this->nodeWork->check($kind, $node->id, $input);
        $headers = ['X-Orbit-Ingress-Peer' => $request->server->getString('REMOTE_ADDR'),
            'X-Orbit-Request-Id' => $request->attributes->getString('orbit.request_id')];
        if ($this->identity->kind === $kind && $this->identity->key !== null) {
            $headers['Idempotency-Key'] = $this->identity->key;
            $headers['X-Orbit-Ingress-Fingerprint'] = $this->identity->fingerprint;
        }

        try {
            $reply = Http::withoutRedirecting()->connectTimeout(1)->timeout(15)
                ->withOptions(['proxy' => '', 'curl' => [CURLOPT_UNIX_SOCKET_PATH => $socket]])
                ->withHeaders($headers)->acceptJson()->post("http://127.0.0.1/api/v1/schedules/{$schedule->id}/activate", [
                    'input' => $input,
                    'instance' => $instance->id,
                    'operation_version' => OperationVersions::admit($kind),
                ]);
        } catch (ConnectionException) {
            throw self::unavailable();
        }

        $operation = $reply->json('operation');
        if ($reply->status() === 202 && is_int($operation)) {
            return Operation::query()->find($operation) ?? throw self::unavailable();
        }
        $code = $reply->json('error.code');
        $message = $reply->json('error.message');
        if ($reply->failed() && is_string($code) && is_string($message)) {
            throw new ResourceOperationException($code, $message, $reply->status());
        }

        throw self::unavailable();
    }

    private static function unavailable(): ResourceOperationException
    {
        return new ResourceOperationException('schedule.gateway_unavailable', 'The Gateway could not reach the Schedule handler.', 503);
    }

    private static function hasFutureCalendar(string $calendar): bool
    {
        if (preg_match('/\A[0-9]{4}-[0-9]{2}-[0-9]{2} [0-9]{2}:[0-9]{2}:[0-9]{2} UTC\z/D', $calendar) !== 1) {
            return false;
        }
        $date = DateTimeImmutable::createFromFormat('!Y-m-d H:i:s T', $calendar);

        return $date !== false && $date->format('Y-m-d H:i:s T') === $calendar && $date->getTimestamp() > time() + 120;
    }
}
