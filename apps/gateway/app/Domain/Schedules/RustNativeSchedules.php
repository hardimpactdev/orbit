<?php

declare(strict_types=1);

namespace App\Domain\Schedules;

use App\Actions\Operations\StartOperationAction;
use App\Data\Schedules\AddScheduleData;
use App\Data\Schedules\ScheduleData;
use App\Domain\Broadcasting\RecordEventBroadcaster;
use App\Domain\Broadcasting\RecordEventType;
use App\Domain\Operations\OperationIdempotency;
use App\Domain\Shared\LifecycleStatus;
use App\Domain\Shared\ResourceOperationException;
use App\Models\Node;
use App\Models\Operation;
use App\Models\Schedule;
use Illuminate\Support\Facades\DB;
use SensitiveParameter;

final readonly class RustNativeSchedules
{
    public function __construct(
        private RustScheduleCron $cron,
        private SchedulePrivateMaterial $material,
        private RustScheduleRun $run,
        private StartOperationAction $operations,
        private OperationIdempotency $idempotency,
        private RecordEventBroadcaster $events,
        private ScheduleTargetResolver $targets,
    ) {}

    /** @phpstan-impure */
    public function create(#[SensitiveParameter] AddScheduleData $data, ?Node $caller, ?string $requestId): ?Operation
    {
        if ($data->targetType !== ScheduleTargetType::Node || DB::connection()->getDriverName() !== 'sqlite') {
            return null;
        }
        $select = in_array('schedule.create', config()->array('orbit.rust_receipt_plans'), true);
        $existing = Schedule::query()->where('target_type', Node::class)->where('target_id', $data->targetId)->where('name', $data->name)->first();
        if ($existing === null ? ! $select : ! RustScheduleCron::owns($existing)) {
            return null;
        }
        $plan = $this->cron->plan($data->calendar);
        $ready = $plan !== null && $this->material->ready() && $this->run->certified($data->targetId, owned: $existing !== null) !== null;
        if (! $ready) {
            if ($existing !== null) {
                throw RustScheduleCron::unavailable();
            }

            return null;
        }
        try {
            $resolved = $this->targets->resolve($data->targetType, $data->targetId);
        } catch (ScheduleOperationException) {
            if ($existing !== null) {
                throw RustScheduleCron::unavailable();
            }

            return null;
        }

        return DB::transaction(function () use ($data, $caller, $requestId, $plan, $resolved): ?Operation {
            RustScheduleCron::writer();
            if (($replay = $this->idempotency->replay('schedule.create')) !== null) {
                return $replay;
            }
            $target = $this->targets->placement($data->targetType, $data->targetId);
            $schedule = Schedule::query()->where('target_type', Node::class)->where('target_id', $data->targetId)->where('name', $data->name)->first();
            if ($schedule !== null && ! RustScheduleCron::owns($schedule)) {
                return null;
            }
            $plan = $plan['next_due'] <= time() ? $this->cron->plan($data->calendar) : $plan;
            if ($plan === null || ! RustScheduleCron::ownsLease($plan['lease_epoch']) || $resolved->user !== $target->user) {
                throw RustScheduleCron::unavailable();
            }
            $placementHash = RustScheduleCron::placementHash($resolved);
            if ($schedule !== null && $this->definition($schedule)['placement_hash'] !== $placementHash) {
                throw new ResourceOperationException('schedule.target_in_use', 'The Schedule target placement changed while the Schedule exists.', 409);
            }

            $created = $schedule === null;
            if ($schedule === null) {
                $schedule = new Schedule([
                    'target_type' => Node::class, 'target_id' => $data->targetId, 'host_node_id' => $target->node->id,
                    'name' => $data->name, 'calendar' => $data->calendar, 'command' => '',
                    'timeout_seconds' => $data->timeoutSeconds, 'trigger' => ScheduleTrigger::Swamp,
                    'desired_timer_state' => $data->start ? DesiredTimerState::Enabled : DesiredTimerState::Disabled,
                    'status' => LifecycleStatus::Active,
                ]);
                $schedule->runtime_owner = RustScheduleCron::Owner;
                $schedule->save();
                $revision = bin2hex(random_bytes(16));
                $materialRevision = bin2hex(random_bytes(16));
                DB::table('schedule_native_definitions')->insert([
                    'schedule_id' => $schedule->id, 'revision' => $revision,
                    'material_revision' => $materialRevision, 'command_sha256' => hash('sha256', $data->command), 'placement_hash' => $placementHash,
                ]);
                $this->material->put($schedule, $materialRevision, $data->command);
                if ($schedule->desired_timer_state === DesiredTimerState::Enabled) {
                    $this->arm($schedule, $revision, 1, $plan);
                }
            } elseif (! hash_equals($schedule->calendar, $data->calendar) || ! hash_equals($schedule->command, $data->command)
                || $schedule->timeout_seconds !== $data->timeoutSeconds) {
                throw new ResourceOperationException('schedule.retry_conflict', 'A Schedule with this target and name has a different specification.', 409);
            }
            if ($schedule->status !== LifecycleStatus::Active || $schedule->host_node_id !== $target->node->id) {
                throw new ResourceOperationException('schedule.state_invalid', 'The Schedule is being removed.', 409);
            }
            $this->confirmTrigger($schedule);
            $event = $created ? RecordEventType::ScheduleCreated : RecordEventType::ScheduleUpdated;
            $this->events->broadcast($event, $schedule->id, ScheduleData::fromModel($schedule)->toArray());

            return $this->record($schedule, 'create', $caller, $requestId, ['created' => $created]);
        });
    }

    public function setTrigger(Schedule $schedule, DesiredTimerState $desired, ?Node $caller, ?string $requestId): Operation
    {
        $kind = $desired === DesiredTimerState::Enabled ? 'enable' : 'disable';
        $plan = $desired === DesiredTimerState::Enabled ? $this->cron->plan($schedule->calendar) : null;
        if ($desired === DesiredTimerState::Enabled && ($plan === null || $this->run->certified($schedule->host_node_id, owned: true) === null)) {
            throw RustScheduleCron::unavailable();
        }

        return DB::transaction(function () use ($schedule, $desired, $caller, $requestId, $kind, $plan): Operation {
            RustScheduleCron::writer();
            if (($replay = $this->idempotency->replay('schedule.'.$kind)) !== null) {
                return $replay;
            }
            $schedule = Schedule::query()->findOrFail($schedule->id);
            if ($schedule->status !== LifecycleStatus::Active || ! RustScheduleCron::owns($schedule)) {
                throw new ResourceOperationException('schedule.state_invalid', 'Only an active native Schedule can change its trigger.', 409);
            }
            $this->targets->placementOf($schedule);
            $definition = $this->definition($schedule);
            if ($desired === DesiredTimerState::Disabled) {
                DB::table('schedule_native_triggers')->where('schedule_id', $schedule->id)->delete();
            } elseif (! $this->armed($schedule)) {
                if (! RustScheduleCron::ownsLease($plan['lease_epoch'])) {
                    throw RustScheduleCron::unavailable();
                }
                $this->arm($schedule, $definition['revision'], $definition['trigger_epoch'] + 1, $plan);
            }
            $operation = $this->record($schedule, $kind, $caller, $requestId);
            $schedule->update(['desired_timer_state' => $desired]);
            $this->confirmTrigger($schedule);
            $this->events->broadcast(RecordEventType::ScheduleUpdated, $schedule->id, ScheduleData::fromModel($schedule)->toArray());

            return $operation;
        });
    }

    public function destroy(Schedule $schedule, ?Node $caller, ?string $requestId): Operation
    {
        $replay = DB::transaction(function () use ($schedule): ?Operation {
            RustScheduleCron::writer();
            if (($existing = $this->idempotency->replay('schedule.destroy')) !== null) {
                return $existing;
            }
            $current = Schedule::query()->findOrFail($schedule->id);
            $this->definition($current);
            $current->update(['status' => LifecycleStatus::Removing, 'failed_step' => null, 'error_code' => null]);
            DB::table('schedule_native_triggers')->where('schedule_id', $current->id)->delete();

            return null;
        });
        if ($replay !== null) {
            return $replay;
        }

        try {
            return DB::transaction(function () use ($schedule, $caller, $requestId): Operation {
                RustScheduleCron::writer();
                if (($replay = $this->idempotency->replay('schedule.destroy')) !== null) {
                    return $replay;
                }
                $current = Schedule::query()->findOrFail($schedule->id);
                $definition = $this->definition($current);
                if ($current->status !== LifecycleStatus::Removing || $this->armed($current)
                    || DB::table('schedule_native_fires as fire')->join('operations as operation', 'fire.operation_id', '=', 'operation.id')
                        ->where('fire.schedule_id', $current->id)->whereNull('operation.finished_at')->whereNull('operation.state->engine->finished_ms')
                        ->whereNull('operation.state->engine->receipt_plan->steps->start->input->stdin->ciphertext')->exists()) {
                    throw new ResourceOperationException('schedule.remove_failed', 'The Schedule retirement is unconfirmed.', 409);
                }
                $material = DB::table('schedule_native_material')->where('schedule_id', $current->id);
                if ((clone $material)->where('revision', '!=', $definition['material_revision'])->exists()) {
                    throw new ResourceOperationException('schedule.remove_failed', 'The Schedule material revision changed.', 409);
                }
                $material->where('revision', $definition['material_revision'])->delete();
                DB::table('schedule_native_definitions')->where('schedule_id', $current->id)->where('revision', $definition['revision'])->delete();
                foreach (['schedule_native_material', 'schedule_native_definitions', 'schedule_native_triggers'] as $table) {
                    if (DB::table($table)->where('schedule_id', $current->id)->exists()) {
                        throw new ResourceOperationException('schedule.remove_failed', 'The Schedule retirement is unconfirmed.', 409);
                    }
                }
                $lastFire = DB::table('schedule_native_fires')->where('schedule_id', $current->id)
                    ->where('sequence', $definition['last_fire_sequence'])->value('operation_id');
                $operation = $this->record($current, 'destroy', $caller, $requestId, ['cascade' => false]);
                $operation->update(['state' => [...($operation->state ?? []), 'schedule_retirement' => [
                    'definition_revision' => $definition['revision'], 'material_revision' => $definition['material_revision'],
                    'last_fire_sequence' => $definition['last_fire_sequence'], 'last_fire_operation' => $lastFire,
                ]]]);
                $current->delete();
                $this->events->broadcast(RecordEventType::ScheduleDeleted, $current->id, ['id' => $current->id, 'name' => $current->name]);

                return $operation;
            });
        } catch (ResourceOperationException $exception) {
            Schedule::query()->whereKey($schedule->id)->where('status', LifecycleStatus::Removing)
                ->update(['failed_step' => 'remove', 'error_code' => $exception->errorCode]);

            throw $exception;
        }
    }

    /** @param array{lease_epoch:int,enabled_after:int,next_due:int} $plan */
    private function arm(Schedule $schedule, string $revision, int $epoch, array $plan): void
    {
        DB::table('schedule_native_definitions')->where('schedule_id', $schedule->id)->where('revision', $revision)->update(['trigger_epoch' => $epoch]);
        DB::table('schedule_native_triggers')->insert([
            'schedule_id' => $schedule->id, 'definition_revision' => $revision, 'epoch' => $epoch,
            'enabled_after' => $plan['enabled_after'], 'cursor' => $plan['enabled_after'], 'next_due' => $plan['next_due'],
        ]);
    }

    /** @return array{revision:string,material_revision:string,placement_hash:string,trigger_epoch:int,last_fire_sequence:int} */
    private function definition(Schedule $schedule): array
    {
        $definition = RustScheduleCron::owns($schedule)
            ? DB::table('schedule_native_definitions')->where('schedule_id', $schedule->id)->first()
            : null;
        if ($definition === null) {
            throw RustScheduleCron::unavailable();
        }

        return ['revision' => (string) $definition->revision, 'material_revision' => (string) $definition->material_revision,
            'placement_hash' => (string) $definition->placement_hash, 'trigger_epoch' => (int) $definition->trigger_epoch, 'last_fire_sequence' => (int) $definition->last_fire_sequence];
    }

    private function armed(Schedule $schedule): bool
    {
        return DB::table('schedule_native_effective')->where('schedule_id', $schedule->id)->exists();
    }

    private function confirmTrigger(Schedule $schedule): void
    {
        if ($this->armed($schedule) !== ($schedule->desired_timer_state === DesiredTimerState::Enabled)) {
            throw RustScheduleCron::unavailable();
        }
    }

    /** @param array<string,mixed> $extra */
    private function record(Schedule $schedule, string $verb, ?Node $caller, ?string $requestId, array $extra = []): Operation
    {
        $input = ['id' => $schedule->id, 'node_id' => $schedule->host_node_id, 'caller_node_id' => $caller?->id, ...$extra];
        if ($verb !== 'destroy') {
            $input += ['calendar' => $schedule->calendar, 'timeout_seconds' => $schedule->timeout_seconds, 'desired' => $schedule->desired_timer_state->value,
                'command_hash' => hash('sha256', $schedule->command), 'command' => ['$secret' => 'schedule.command', 'id' => $schedule->target_id]];
        }

        return $this->operations->record('schedule.'.$verb, NativeSchedules::owner($schedule), $schedule->target_id, $schedule->host_node_id,
            $input, ['ready' => true], 'operator', $requestId);
    }
}
