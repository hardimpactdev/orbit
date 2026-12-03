<?php

declare(strict_types=1);

namespace App\Console\Commands;

use App\Domain\Instances\InstanceContainer;
use App\Domain\Operations\OperationRunBudgets;
use App\Domain\Schedules\RustContainerSchedule;
use App\Domain\Schedules\RustScheduleCron;
use App\Domain\Schedules\ScheduleTargetResolver;
use App\Domain\Schedules\ScheduleTrigger;
use App\Domain\Shared\LifecycleStatus;
use App\Domain\Shared\ResourceOperationException;
use App\Http\Responses\ApiErrorResponse;
use App\Models\Instance;
use App\Models\Schedule;
use Illuminate\Console\Command;
use Illuminate\Http\Request;

final class EngineScheduleDisableTargetCommand extends Command
{
    protected $signature = 'orbit:engine-schedule-disable-target {schedule}';

    protected $hidden = true;

    public function handle(ScheduleTargetResolver $targets, RustContainerSchedule $containers): int
    {
        $id = $this->argument('schedule');
        if (preg_match('/\A[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}\z/D', $id) !== 1) {
            return self::INVALID;
        }

        $request = Request::create('/api/v1/schedules/'.$id.'/disable', 'POST');
        $schedule = Schedule::query()->find($id);
        try {
            if ($schedule instanceof Schedule) {
                $target = $this->qualify($schedule, $targets, $containers);
                $this->line(json_encode(['status' => 200, 'body' => $target], JSON_THROW_ON_ERROR));

                return self::SUCCESS;
            }
            $response = ApiErrorResponse::make($request, 'http.404', 'Resource not found.', [], 404);
        } catch (ResourceOperationException $exception) {
            $response = $exception->render($request);
        }

        $this->line(json_encode(['status' => $response->getStatusCode(), 'body' => $response->getData()], JSON_THROW_ON_ERROR));

        return self::SUCCESS;
    }

    /** @return array<string, int|string> */
    private function qualify(Schedule $schedule, ScheduleTargetResolver $targets, RustContainerSchedule $containers): array
    {
        if ($schedule->trigger === ScheduleTrigger::Container) {
            $instance = Instance::query()->find($schedule->target_id);
            if ($instance === null) {
                throw new ResourceOperationException('http.404', 'Resource not found.', 404);
            }
            $runtime = $containers->qualify($schedule, $instance, 'disable');

            return [
                'mode' => 'container',
                'project' => $runtime->incus_project,
                'name' => $runtime->container_name,
                'directory' => InstanceContainer::application($instance),
                'environment' => InstanceContainer::environmentFile($instance),
                'path' => InstanceContainer::path($instance->project),
                'budget_seconds' => OperationRunBudgets::historySeconds('schedule.disable'),
            ];
        }

        $native = RustScheduleCron::owns($schedule);
        if ($schedule->trigger !== ScheduleTrigger::Swamp || $schedule->status !== LifecycleStatus::Active) {
            $message = $native ? 'Only an active native Schedule can change its trigger.' : 'Only an active native Schedule can be disabled.';

            throw new ResourceOperationException('schedule.state_invalid', $message, 409);
        }
        $targets->placementOf($schedule);

        return ['mode' => $native ? 'cron' : 'swamp'];
    }
}
