<?php

declare(strict_types=1);

namespace App\Console\Commands;

use App\Domain\Engine\EngineTargetFence;
use App\Domain\InstanceMigration\InstanceMigration;
use App\Domain\Instances\InstanceContainer;
use App\Domain\Operations\DirectOperation;
use App\Domain\Operations\OperationRunBudgets;
use App\Domain\Operations\OperationVersions;
use App\Domain\Schedules\RustContainerSchedule;
use App\Domain\Schedules\RustScheduleCron;
use App\Domain\Schedules\ScheduleOperationAdmission;
use App\Domain\Schedules\ScheduleTrigger;
use App\Domain\Shared\ResourceOperationException;
use App\Http\Responses\ApiErrorResponse;
use App\Models\Instance;
use App\Models\Node;
use App\Models\Schedule;
use App\Support\ValidatedData;
use Illuminate\Console\Command;
use Illuminate\Http\Request;
use Illuminate\Support\Facades\DB;

/** Private read-only target qualifier for public Rust Schedule removal. */
final class EngineScheduleDestroyTargetCommand extends Command
{
    protected $signature = 'orbit:engine-schedule-destroy-target {schedule} {caller?}';

    protected $hidden = true;

    public function handle(
        RustContainerSchedule $containers,
        ScheduleOperationAdmission $admission,
        DirectOperation $direct,
    ): int {
        $id = $this->argument('schedule');
        if (preg_match('/\A[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}\z/D', $id) !== 1) {
            return self::INVALID;
        }
        $callerArg = $this->argument('caller');
        $caller = is_string($callerArg) && ctype_digit($callerArg) ? Node::query()->find((int) $callerArg) : null;

        $request = Request::create('/api/v1/schedules/'.$id, 'DELETE');
        $schedule = Schedule::query()->find($id);
        try {
            if ($schedule instanceof Schedule) {
                $target = $this->qualify($schedule, $caller, $containers, $admission, $direct);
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
        RustContainerSchedule $containers,
        ScheduleOperationAdmission $admission,
        DirectOperation $direct,
    ): array {
        if ($schedule->trigger === ScheduleTrigger::Swamp) {
            if (RustScheduleCron::owns($schedule)) {
                if (! DB::table('schedule_native_definitions')->where('schedule_id', $schedule->id)->exists()) {
                    throw RustScheduleCron::unavailable();
                }

                return ['mode' => 'cron'];
            }
            if (Instance::isMorphType($schedule->target_type) && ($instance = Instance::query()->find($schedule->target_id)) !== null) {
                InstanceMigration::assertSettled($instance);
            }

            return [
                'mode' => 'swamp',
                'published' => $schedule->swamp_workflow_id !== null,
            ];
        }

        if (Instance::isMorphType($schedule->target_type) && $schedule->trigger === ScheduleTrigger::Container) {
            $instance = Instance::query()->find($schedule->target_id);
            if ($instance === null) {
                throw new ResourceOperationException('http.404', 'Resource not found.', 404);
            }
            $runtime = $containers->qualify($schedule, $instance, 'destroy');

            return [
                'mode' => 'container',
                'project' => $runtime->incus_project,
                'name' => $runtime->container_name,
                'directory' => InstanceContainer::application($instance),
                'environment' => InstanceContainer::environmentFile($instance),
                'path' => InstanceContainer::path($instance->project),
                'budget_seconds' => OperationRunBudgets::historySeconds('schedule.destroy'),
            ];
        }

        $input = $admission->inputFor($schedule, 'destroy', false, $caller);
        $owner = Instance::isMorphType($schedule->target_type) ? 'instance_schedules' : 'node_schedules';
        EngineTargetFence::free(EngineTargetFence::scheduleKey($schedule->id));
        $nodeId = ValidatedData::integer($input['node_id']);
        $version = OperationVersions::admit('schedule.destroy');
        $definition = $direct->definition('schedule.destroy', $version);
        if ($definition === null) {
            throw new ResourceOperationException('operation.version_unavailable', 'This Gateway does not have the pinned Operation handler.', 503);
        }

        return [
            'mode' => 'node_swamp',
            'owner' => $owner,
            'node_id' => $nodeId,
            'target_id' => $schedule->target_id,
            'workflow' => $definition['workflow'],
            'operation_input' => $input,
            'fence_key' => EngineTargetFence::scheduleKey($schedule->id),
        ];
    }
}
