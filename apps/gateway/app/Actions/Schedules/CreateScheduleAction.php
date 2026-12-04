<?php

declare(strict_types=1);

namespace App\Actions\Schedules;

use App\Data\Schedules\AddScheduleData;
use App\Domain\Engine\EngineTargetFence;
use App\Domain\Schedules\DesiredTimerState;
use App\Domain\Schedules\NativeSchedules;
use App\Domain\Schedules\RustNativeSchedules;
use App\Domain\Schedules\RustScheduleCron;
use App\Domain\Schedules\ScheduleErrorCode;
use App\Domain\Schedules\ScheduleOperationAdmission;
use App\Domain\Schedules\ScheduleSpecificationValidator;
use App\Domain\Schedules\ScheduleTargetResolver;
use App\Domain\Schedules\ScheduleTargetType;
use App\Domain\Schedules\ScheduleTrigger;
use App\Domain\Shared\LifecycleStatus;
use App\Domain\Shared\ResourceOperationException;
use App\Models\Instance;
use App\Models\Node;
use App\Models\Operation;
use App\Models\Schedule;
use Illuminate\Support\Facades\DB;
use SensitiveParameter;

final readonly class CreateScheduleAction
{
    public function __construct(
        private ScheduleSpecificationValidator $validator,
        private ScheduleTargetResolver $targets,
    ) {}

    private function matches(Schedule $schedule, #[SensitiveParameter] AddScheduleData $data): bool
    {
        return
            in_array($schedule->target_type, $data->targetType->storedTypes(), true)
            && $schedule->target_id === $data->targetId
            && $schedule->name === $data->name
            && hash_equals($schedule->calendar, $data->calendar)
            && hash_equals($schedule->command, $data->command)
            && $schedule->timeout_seconds === $data->timeoutSeconds;
    }

    public function admit(AddScheduleData $data, ?Node $caller = null, ?string $requestId = null): Operation
    {
        $this->validator->validate($data);
        $target = $this->targets->placement($data->targetType, $data->targetId);
        $native = app(RustNativeSchedules::class);
        if (($operation = $native->create($data, $caller, $requestId)) !== null) {
            return $operation;
        }
        if ($target->container !== null && ($target->instance?->placedOnAppDev() ?? false)) {
            return DB::transaction(fn (): Operation => $this->admitReserved($data, $native, $caller, $requestId));
        }

        return $this->admitReserved($data, $native, $caller, $requestId);
    }

    private function admitReserved(AddScheduleData $data, RustNativeSchedules $native, ?Node $caller, ?string $requestId): Operation
    {
        ['schedule' => $schedule, 'created' => $created] = $this->reserveAdmission($data);
        if (RustScheduleCron::owns($schedule)) {
            return $native->create($data, $caller, $requestId) ?? throw RustScheduleCron::unavailable();
        }
        if ($schedule->trigger === ScheduleTrigger::Swamp) {
            return app(NativeSchedules::class)->create($schedule, $created, $caller, $requestId);
        }

        return app(ScheduleOperationAdmission::class)->execute($schedule, 'create', caller: $caller, requestId: $requestId, created: $created);
    }

    /** @return array{schedule: Schedule, created: bool} */
    private function reserveAdmission(AddScheduleData $data): array
    {
        return DB::transaction(function () use ($data): array {
            $model = match ($data->targetType) {
                ScheduleTargetType::Node => Node::query()->lockForUpdate()->findOrFail($data->targetId),
                ScheduleTargetType::Instance => Instance::query()->lockForUpdate()->findOrFail($data->targetId),
            };

            $target = $this->targets->placement($data->targetType, $model->id);
            $schedule = Schedule::query()
                ->whereIn('target_type', $data->targetType->storedTypes())
                ->where('target_id', $data->targetId)
                ->where('name', $data->name)
                ->first() ?? new Schedule([
                    'target_type' => $data->targetType->storedType(),
                    'target_id' => $data->targetId,
                    'name' => $data->name,
                    'trigger' => $target->container !== null && ($target->instance?->placedOnAppDev() ?? false)
                        ? ScheduleTrigger::Container : ScheduleTrigger::Swamp,
                ]);
            $created = ! $schedule->exists;
            if (RustScheduleCron::owns($schedule)) {
                return ['schedule' => $schedule, 'created' => false];
            }
            if ($schedule->exists) {
                // A Schedule an engine run holds is refused before its reservation changes it.
                EngineTargetFence::free(EngineTargetFence::scheduleKey($schedule->id));
            }

            if ($schedule->exists && ! $this->matches($schedule, $data)) {
                throw new ResourceOperationException(
                    ScheduleErrorCode::RetryConflict->value,
                    'A Schedule with this target and name has a different specification.',
                    409,
                );
            }

            if ($schedule->exists && $schedule->host_node_id !== $target->node->id) {
                throw new ResourceOperationException(
                    ScheduleErrorCode::TargetInUse->value,
                    'The Schedule target placement changed while the Schedule exists.',
                    409,
                );
            }

            if ($schedule->exists && $schedule->status === LifecycleStatus::Removing) {
                throw new ResourceOperationException(
                    ScheduleErrorCode::StateInvalid->value,
                    'The Schedule is being removed.',
                    409,
                );
            }

            $desired = $created
                ? ($data->start ? DesiredTimerState::Enabled : DesiredTimerState::Disabled)
                : $schedule->desired_timer_state;
            $schedule->fill([
                'host_node_id' => $target->node->id,
                'calendar' => $data->calendar,
                'command' => $data->command,
                'timeout_seconds' => $data->timeoutSeconds,
                'desired_timer_state' => $desired,
                'status' => LifecycleStatus::Provisioning,
                'failed_step' => null,
                'error_code' => null,
            ])->save();

            return ['schedule' => $schedule, 'created' => $created];
        });
    }
}
