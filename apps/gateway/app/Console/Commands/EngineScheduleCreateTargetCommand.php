<?php

declare(strict_types=1);

namespace App\Console\Commands;

use App\Data\Schedules\AddScheduleData;
use App\Domain\Engine\EngineTargetFence;
use App\Domain\InstanceMigration\MigrateSchedules;
use App\Domain\Instances\InstanceContainer;
use App\Domain\Operations\OperationRunBudgets;
use App\Domain\Schedules\DesiredTimerState;
use App\Domain\Schedules\RustContainerSchedule;
use App\Domain\Schedules\RustScheduleCron;
use App\Domain\Schedules\RustScheduleRun;
use App\Domain\Schedules\ScheduleErrorCode;
use App\Domain\Schedules\ScheduleOperationAdmission;
use App\Domain\Schedules\ScheduleOperationException;
use App\Domain\Schedules\SchedulePrivateMaterial;
use App\Domain\Schedules\ScheduleSpecificationValidator;
use App\Domain\Schedules\ScheduleTargetResolver;
use App\Domain\Schedules\ScheduleTargetType;
use App\Domain\Schedules\ScheduleTrigger;
use App\Domain\Shared\LifecycleStatus;
use App\Domain\Shared\ResourceOperationException;
use App\Infrastructure\Swamp\SwampSshExecutionInput;
use App\Models\Instance;
use App\Models\Node;
use App\Models\Schedule;
use App\Support\ValidatedData;
use Illuminate\Console\Command;
use Illuminate\Http\Request;
use Illuminate\Support\Facades\DB;
use Illuminate\Support\Str;
use JsonException;
use SensitiveParameter;

/** Private read-only target qualifier for public Rust Schedule creation. */
final class EngineScheduleCreateTargetCommand extends Command
{
    protected $signature = 'orbit:engine-schedule-create-target';

    protected $hidden = true;

    public function handle(
        ScheduleSpecificationValidator $validator,
        ScheduleTargetResolver $targets,
        RustScheduleCron $cron,
        SchedulePrivateMaterial $material,
        RustScheduleRun $run,
        RustContainerSchedule $containers,
        MigrateSchedules $commands,
        ScheduleOperationAdmission $admission,
        SwampSshExecutionInput $ssh,
    ): int {
        $raw = stream_get_contents(STDIN);
        if (! is_string($raw) || trim($raw) === '') {
            return self::INVALID;
        }
        try {
            $payload = ValidatedData::object(json_decode($raw, true, flags: JSON_THROW_ON_ERROR));
            $targetType = ScheduleTargetType::tryFrom(ValidatedData::string($payload['target_type'] ?? null));
            if ($targetType === null) {
                return self::INVALID;
            }
            $data = new AddScheduleData(
                targetType: $targetType,
                targetId: ValidatedData::integer($payload['target_id'] ?? null),
                name: ValidatedData::string($payload['name'] ?? null),
                calendar: ValidatedData::string($payload['calendar'] ?? null),
                command: ValidatedData::string($payload['command'] ?? null),
                timeoutSeconds: ValidatedData::integer($payload['timeout_seconds'] ?? null),
                start: is_bool($payload['start'] ?? null) ? $payload['start'] : true,
            );
            $callerId = is_int($payload['caller_node_id'] ?? null) ? $payload['caller_node_id'] : null;
        } catch (JsonException|\UnexpectedValueException) {
            return self::INVALID;
        }

        $request = Request::create('/api/v1/schedules', 'POST');
        try {
            $result = $this->qualify($data, $callerId, $validator, $targets, $cron, $material, $run, $containers, $commands, $admission, $ssh);
            $this->line(json_encode(['status' => 200, 'body' => $result], JSON_THROW_ON_ERROR | JSON_UNESCAPED_SLASHES));

            return self::SUCCESS;
        } catch (ResourceOperationException $exception) {
            $response = $exception->render($request);
            $this->line(json_encode(['status' => $response->getStatusCode(), 'body' => $response->getData()], JSON_THROW_ON_ERROR | JSON_UNESCAPED_SLASHES));

            return self::SUCCESS;
        }
    }

    /** @return array<string, mixed> */
    private function qualify(
        #[SensitiveParameter] AddScheduleData $data,
        ?int $callerId,
        ScheduleSpecificationValidator $validator,
        ScheduleTargetResolver $targets,
        RustScheduleCron $cron,
        SchedulePrivateMaterial $material,
        RustScheduleRun $run,
        RustContainerSchedule $containers,
        MigrateSchedules $commands,
        ScheduleOperationAdmission $admission,
        SwampSshExecutionInput $ssh,
    ): array {
        $validator->validate($data);
        $target = $targets->placement($data->targetType, $data->targetId);
        $existing = Schedule::query()
            ->whereIn('target_type', $data->targetType->storedTypes())
            ->where('target_id', $data->targetId)
            ->where('name', $data->name)
            ->first();

        if ($data->targetType === ScheduleTargetType::Node && DB::connection()->getDriverName() === 'sqlite') {
            $select = in_array('schedule.create', config()->array('orbit.rust_receipt_plans'), true);
            if ($existing === null ? $select : RustScheduleCron::owns($existing)) {
                $plan = $cron->plan($data->calendar);
                $ready = $plan !== null && $material->ready() && $run->certified($data->targetId, owned: $existing !== null) !== null;
                if (! $ready) {
                    if ($existing !== null) {
                        throw RustScheduleCron::unavailable();
                    }
                } else {
                    $resolved = null;
                    try {
                        $resolved = $targets->resolve($data->targetType, $data->targetId);
                    } catch (ScheduleOperationException) {
                        if ($existing !== null) {
                            throw RustScheduleCron::unavailable();
                        }
                    }
                    if ($resolved !== null) {
                        if (! RustScheduleCron::ownsLease($plan['lease_epoch']) || $resolved->user !== $target->user) {
                            throw RustScheduleCron::unavailable();
                        }
                        $placementHash = RustScheduleCron::placementHash($resolved);
                        if ($existing !== null) {
                            $definition = DB::table('schedule_native_definitions')->where('schedule_id', $existing->id)->first();
                            if ($definition === null) {
                                throw RustScheduleCron::unavailable();
                            }
                            if ((string) $definition->placement_hash !== $placementHash) {
                                throw new ResourceOperationException('schedule.target_in_use', 'The Schedule target placement changed while the Schedule exists.', 409);
                            }
                            if (! hash_equals($existing->calendar, $data->calendar)
                                || ! hash_equals($existing->command, $data->command)
                                || $existing->timeout_seconds !== $data->timeoutSeconds) {
                                throw new ResourceOperationException('schedule.retry_conflict', 'A Schedule with this target and name has a different specification.', 409);
                            }
                            if ($existing->status !== LifecycleStatus::Active || $existing->host_node_id !== $target->node->id) {
                                throw new ResourceOperationException('schedule.state_invalid', 'The Schedule is being removed.', 409);
                            }
                        }

                        return [
                            'mode' => 'cron',
                            'node_id' => $target->node->id,
                            'existing_id' => $existing?->id,
                            'placement_hash' => $placementHash,
                        ];
                    }
                }
            }
        }

        if ($existing !== null) {
            EngineTargetFence::free(EngineTargetFence::scheduleKey($existing->id));
            if (! $this->matches($existing, $data)) {
                throw new ResourceOperationException(
                    ScheduleErrorCode::RetryConflict->value,
                    'A Schedule with this target and name has a different specification.',
                    409,
                );
            }
            if ($existing->host_node_id !== $target->node->id) {
                throw new ResourceOperationException(
                    ScheduleErrorCode::TargetInUse->value,
                    'The Schedule target placement changed while the Schedule exists.',
                    409,
                );
            }
            if ($existing->status === LifecycleStatus::Removing) {
                throw new ResourceOperationException(
                    ScheduleErrorCode::StateInvalid->value,
                    'The Schedule is being removed.',
                    409,
                );
            }
        }

        $trigger = $existing !== null
            ? $existing->trigger
            : ($target->container !== null && ($target->instance?->placedOnAppDev() ?? false)
                ? ScheduleTrigger::Container
                : ScheduleTrigger::Swamp);

        if ($trigger === ScheduleTrigger::Container) {
            $instance = $target->instance;
            if (! $instance instanceof Instance) {
                throw new ResourceOperationException(ScheduleErrorCode::TargetInvalid->value, 'The Schedule target is invalid.');
            }
            $candidate = $existing !== null ? clone $existing : new Schedule([
                'id' => (string) Str::uuid(),
                'target_type' => $data->targetType->storedType(),
                'target_id' => $data->targetId,
                'host_node_id' => $target->node->id,
                'name' => $data->name,
                'calendar' => $data->calendar,
                'command' => $data->command,
                'timeout_seconds' => $data->timeoutSeconds,
                'trigger' => ScheduleTrigger::Container,
                'desired_timer_state' => $data->start ? DesiredTimerState::Enabled : DesiredTimerState::Disabled,
                'status' => LifecycleStatus::Provisioning,
            ]);
            $runtime = $containers->qualify($candidate, $instance, 'create');
            $compiled = $commands->compileContainerCommand($candidate, $instance, InstanceContainer::application($instance));

            return [
                'mode' => 'container',
                'node_id' => $target->node->id,
                'instance_id' => $instance->id,
                'existing_id' => $existing?->id,
                'existing_desired' => $existing?->desired_timer_state->value,
                'project' => $runtime->incus_project,
                'name' => $runtime->container_name,
                'directory' => InstanceContainer::application($instance),
                'environment' => InstanceContainer::environmentFile($instance),
                'path' => InstanceContainer::path($instance->project),
                'compiled_command' => $compiled,
                'budget_seconds' => OperationRunBudgets::historySeconds('schedule.create'),
            ];
        }

        if ($trigger === ScheduleTrigger::Swamp) {
            $container = null;
            $productionControl = null;
            if ($target->container !== null) {
                if (isset($target->container['release'], $target->container['instance_id'])) {
                    $productionControl = [
                        'instance_id' => $target->container['instance_id'],
                        'release' => 'current',
                    ];
                } else {
                    $container = $target->container;
                }
            }

            return [
                'mode' => 'swamp',
                'node_id' => $target->node->id,
                'target_type' => $data->targetType->storedType(),
                'existing_id' => $existing?->id,
                'existing_workflow_id' => $existing?->swamp_workflow_id,
                'existing_desired' => $existing?->desired_timer_state->value,
                'user' => $target->user,
                'working_directory' => $target->workingDirectory ?? '',
                'shell' => $target->shell ?? '',
                'login_shell' => $target->loginShell,
                'container' => $container,
                'production_control' => $productionControl,
                'ssh_execution' => $ssh->forNode($target->node),
            ];
        }

        $caller = $callerId !== null ? Node::query()->find($callerId) : null;
        $input = $admission->inputFor($existing, 'create', caller: $caller, created: false);

        return [
            'mode' => 'node',
            'node_id' => ValidatedData::integer($input['node_id']),
            'target_type' => $existing->target_type,
            'existing_id' => $existing->id,
            'workflow' => isset($input['production_control']) ? 'production-schedule-control' : 'operation-schedule-create',
            'operation_input' => $input,
        ];
    }

    private function matches(Schedule $schedule, #[SensitiveParameter] AddScheduleData $data): bool
    {
        return in_array($schedule->target_type, $data->targetType->storedTypes(), true)
            && $schedule->target_id === $data->targetId
            && $schedule->name === $data->name
            && hash_equals($schedule->calendar, $data->calendar)
            && hash_equals($schedule->command, $data->command)
            && $schedule->timeout_seconds === $data->timeoutSeconds;
    }
}
