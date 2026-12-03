<?php

declare(strict_types=1);

namespace App\Console\Commands;

use App\Domain\Engine\EngineKinds;
use App\Domain\Engine\EngineTargetFence;
use App\Domain\Instances\InstanceContainer;
use App\Domain\Instances\InstanceState;
use App\Domain\Operations\DirectOperation;
use App\Domain\Operations\OperationRunBudgets;
use App\Domain\Operations\OperationStatus;
use App\Domain\Operations\OperationVersions;
use App\Domain\Schedules\DesiredTimerState;
use App\Domain\Schedules\RustContainerSchedule;
use App\Domain\Schedules\RustScheduleCron;
use App\Domain\Schedules\RustScheduleRun;
use App\Domain\Schedules\ScheduleEnableEngineFlow;
use App\Domain\Schedules\ScheduleErrorCode;
use App\Domain\Schedules\ScheduleOperationAdmission;
use App\Domain\Schedules\ScheduleTargetResolver;
use App\Domain\Schedules\ScheduleTrigger;
use App\Domain\Shared\LifecycleStatus;
use App\Domain\Shared\ResourceOperationException;
use App\Http\Responses\ApiErrorResponse;
use App\Infrastructure\Engine\RustEngineWorker;
use App\Infrastructure\Swamp\SwampSshExecutionInput;
use App\Models\Instance;
use App\Models\Node;
use App\Models\Operation;
use App\Models\Schedule;
use App\Support\ValidatedData;
use DateTimeImmutable;
use Illuminate\Console\Command;
use Illuminate\Http\Request;
use Illuminate\Support\Facades\DB;

/** Private read-only target qualifier for public Rust Schedule activation. */
final class EngineScheduleEnableTargetCommand extends Command
{
    protected $signature = 'orbit:engine-schedule-enable-target {schedule} {caller?}';

    protected $hidden = true;

    public function handle(
        ScheduleTargetResolver $targets,
        RustScheduleCron $cron,
        RustScheduleRun $run,
        RustContainerSchedule $containers,
        ScheduleOperationAdmission $admission,
        SwampSshExecutionInput $ssh,
        DirectOperation $direct,
        RustEngineWorker $worker,
        EngineKinds $engineKinds,
    ): int {
        $id = $this->argument('schedule');
        if (preg_match('/\A[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}\z/D', $id) !== 1) {
            return self::INVALID;
        }
        $callerArg = $this->argument('caller');
        $caller = is_string($callerArg) && ctype_digit($callerArg) ? Node::query()->find((int) $callerArg) : null;

        $request = Request::create('/api/v1/schedules/'.$id.'/activate', 'POST');
        $schedule = Schedule::query()->find($id);
        try {
            if ($schedule instanceof Schedule) {
                $target = $this->qualify($schedule, $caller, $targets, $cron, $run, $containers, $admission, $ssh, $direct, $worker, $engineKinds);
                $this->line(json_encode(['status' => 200, 'body' => $target], JSON_THROW_ON_ERROR | JSON_UNESCAPED_SLASHES));

                return self::SUCCESS;
            }
            $response = ApiErrorResponse::make($request, 'http.404', 'Resource not found.', [], 404);
        } catch (ResourceOperationException $exception) {
            $response = $exception->render($request);
        }

        $this->line(json_encode(['status' => $response->getStatusCode(), 'body' => $response->getData()], JSON_THROW_ON_ERROR | JSON_UNESCAPED_SLASHES));

        return self::SUCCESS;
    }

    /** @return array<string, mixed> */
    private function qualify(
        Schedule $schedule,
        ?Node $caller,
        ScheduleTargetResolver $targets,
        RustScheduleCron $cron,
        RustScheduleRun $run,
        RustContainerSchedule $containers,
        ScheduleOperationAdmission $admission,
        SwampSshExecutionInput $ssh,
        DirectOperation $direct,
        RustEngineWorker $worker,
        EngineKinds $engineKinds,
    ): array {
        if ($schedule->trigger === ScheduleTrigger::Swamp && $schedule->status === LifecycleStatus::Active) {
            if (RustScheduleCron::owns($schedule)) {
                $plan = $cron->plan($schedule->calendar);
                if ($plan === null || $run->certified($schedule->host_node_id, owned: true) === null) {
                    throw RustScheduleCron::unavailable();
                }
                $targets->placementOf($schedule);
                if (! DB::table('schedule_native_definitions')->where('schedule_id', $schedule->id)->exists()) {
                    throw RustScheduleCron::unavailable();
                }

                return ['mode' => 'cron'];
            }

            $target = $targets->placementOf($schedule);
            if ($schedule->swamp_workflow_id === null) {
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
                    'mode' => 'swamp_publish',
                    'node_id' => $target->node->id,
                    'target_type' => $schedule->target_type,
                    'user' => $target->user,
                    'working_directory' => $target->workingDirectory ?? '',
                    'shell' => $target->shell ?? '',
                    'login_shell' => $target->loginShell,
                    'container' => $container,
                    'production_control' => $productionControl,
                    'ssh_execution' => $ssh->forNode($target->node),
                ];
            }

            return ['mode' => 'swamp_trigger'];
        }

        if (! Instance::isMorphType($schedule->target_type)) {
            throw new ResourceOperationException(
                ScheduleErrorCode::TargetInvalid->value,
                'Only an Instance Schedule can be activated.',
                422,
            );
        }

        if ($schedule->status !== LifecycleStatus::Active) {
            throw new ResourceOperationException(
                ScheduleErrorCode::StateInvalid->value,
                'The Schedule cannot be activated in its current state.',
                409,
            );
        }

        $instance = Instance::query()->find($schedule->target_id);
        if ($instance === null) {
            throw new ResourceOperationException('http.404', 'Resource not found.', 404);
        }

        if ($schedule->trigger === ScheduleTrigger::Container) {
            $runtime = $containers->qualify($schedule, $instance, 'enable');

            return [
                'mode' => 'container',
                'project' => $runtime->incus_project,
                'name' => $runtime->container_name,
                'directory' => InstanceContainer::application($instance),
                'environment' => InstanceContainer::environmentFile($instance),
                'path' => InstanceContainer::path($instance->project),
                'budget_seconds' => OperationRunBudgets::historySeconds('schedule.enable'),
            ];
        }

        $input = $admission->inputFor($schedule, 'enable', false, $caller);
        EngineTargetFence::free(EngineTargetFence::scheduleKey($schedule->id));
        $nodeId = ValidatedData::integer($input['node_id']);
        $version = OperationVersions::admit('schedule.enable');
        $definition = $direct->definition('schedule.enable', $version);
        if ($definition === null) {
            throw new ResourceOperationException('operation.version_unavailable', 'This Gateway does not have the pinned Operation handler.', 503);
        }

        if ($this->qualifiesForHostControl($schedule, $instance, $nodeId, $input, $worker, $engineKinds)) {
            return [
                'mode' => 'host_control',
                'node_id' => $nodeId,
                'target_type' => 'instance_schedules',
                'operation_input' => $input,
                'fence_key' => EngineTargetFence::scheduleKey($schedule->id),
            ];
        }

        $workflow = $definition['workflow'];

        return [
            'mode' => 'node_swamp',
            'node_id' => $nodeId,
            'target_type' => 'instance_schedules',
            'workflow' => $workflow,
            'operation_input' => $input,
            'fence_key' => EngineTargetFence::scheduleKey($schedule->id),
        ];
    }

    /** @param array<string, mixed> $input */
    private function qualifiesForHostControl(
        Schedule $schedule,
        Instance $instance,
        int $nodeId,
        array $input,
        RustEngineWorker $worker,
        EngineKinds $engineKinds,
    ): bool {
        if (! config()->boolean('orbit.rust_host_control')
            || isset($input['production_control'])
            || isset($input['container'])) {
            return false;
        }
        $calendar = $input['calendar'] ?? null;
        if (! is_string($calendar)
            || preg_match('/\A[0-9]{4}-[0-9]{2}-[0-9]{2} [0-9]{2}:[0-9]{2}:[0-9]{2} UTC\z/D', $calendar) !== 1) {
            return false;
        }
        $fire = DateTimeImmutable::createFromFormat('!Y-m-d H:i:s T', $calendar);
        if ($fire === false || $fire->format('Y-m-d H:i:s T') !== $calendar || $fire->getTimestamp() <= time() + 128
            || $schedule->trigger !== ScheduleTrigger::Node
            || $schedule->status !== LifecycleStatus::Active
            || $schedule->calendar !== $calendar
            || $schedule->desired_timer_state !== DesiredTimerState::Disabled
            || $schedule->last_run_at !== null) {
            return false;
        }
        if ($instance->status !== InstanceState::Active
            || $instance->provisioning_step !== 'active'
            || $instance->node_id !== $nodeId
            || $schedule->host_node_id !== $nodeId
            || ! $instance->placedOnAppDev()
            || $instance->runtime()->exists()) {
            return false;
        }
        if (Operation::query()
            ->whereIn('kind', [ScheduleEnableEngineFlow::Kind, 'schedule.run'])
            ->where('input->id', $schedule->id)
            ->whereIn('status', [...OperationStatus::openValues(), OperationStatus::Succeeded->value])
            ->exists()) {
            return false;
        }
        if (! $worker->supportsLocalPlan('schedule.first-timer-enable')) {
            return false;
        }
        $probe = new Operation([
            'kind' => ScheduleEnableEngineFlow::Kind,
            'node_id' => $nodeId,
            'input' => $input,
        ]);

        return $engineKinds->routes($probe);
    }
}
