<?php

declare(strict_types=1);

namespace App\Domain\Schedules;

use App\Actions\Operations\StartOperationAction;
use App\Domain\Instances\InstanceRuntimePowerState;
use App\Domain\Instances\Power\ExecutorPowerIntent;
use App\Domain\Operations\OperationStore;
use App\Domain\Shared\ResourceOperationException;
use App\Infrastructure\Engine\RustReceiptPlan;
use App\Models\Instance;
use App\Models\InstanceRuntime;
use App\Models\Operation;
use App\Models\Schedule;

final readonly class ContainerSchedulePower
{
    public function __construct(private RustReceiptPlan $receipts, private StartOperationAction $operations) {}

    /** @param array<string,mixed> $input */
    public function admit(string $action, Instance $instance, InstanceRuntime $runtime, array $input, ?string $caller, ?string $requestId): ?Operation
    {
        $schedules = Schedule::query()->whereIn('target_type', Instance::morphTypes())->where('target_id', $instance->id)
            ->where('host_node_id', $instance->node_id)->where('trigger', ScheduleTrigger::Container)->orderBy('id')->get();
        if ($schedules->isEmpty() || ($action === 'sleep' && $runtime->power_state === InstanceRuntimePowerState::Stopped)) {
            return null;
        }
        // The signed wake primitive resumes a freeze. Cold boot belongs to the ordinary lifecycle path.
        if ($action === 'wake' && ($runtime->power_state !== InstanceRuntimePowerState::Stopped
            || ExecutorPowerIntent::frozenSleep($instance, $runtime) === null)) {
            return null;
        }
        if (! ExecutorPowerIntent::forInstance($instance, $runtime)) {
            throw new ResourceOperationException('schedule.target_unavailable', 'Managed executor power is required to quiesce or re-arm container Schedule timers.', 503);
        }
        if (! $this->receipts->available('schedule.container', $instance->node_id, ['systemd.unit.ensure', 'incus.instance.read'], ['systemd.unit.ensure_at'], owned: true)) {
            throw new ResourceOperationException('schedule.target_unavailable', 'The container Schedule timer worker is unavailable.', 503);
        }
        $steps = self::steps($action, $instance->id, $runtime->incus_project, $runtime->container_name, $schedules,
            ($input['route'] ?? false) === true, data_get($input, 'container.web_config') !== null);
        $operation = $this->operations->execute('instance.'.$action, 'instance', $instance->id, $instance->node_id,
            [...$input, ExecutorPowerIntent::Managed => true, 'container_schedule_power' => true], $caller, $requestId,
            lockKey: OperationStore::lockKey('instance', $instance->id), start: false);
        $this->receipts->bind($operation, $steps);

        return $operation;
    }

    /** @param iterable<int, Schedule> $schedules
     * @return array<string,array<string,mixed>>
     */
    public static function steps(string $action, int $id, string $project, string $guest, iterable $schedules, bool $route, bool $web): array
    {
        $power = ['power-transition' => [
            'action' => $action, 'target' => (string) $id, 'input' => $action === 'wake' && $web ? ['web' => ['ready_seconds' => 30]] : ['power_transition' => true],
            'power_check' => $action === 'sleep' && $route ? 'route' : ($action === 'wake' && ! $web ? 'no_web' : 'default'),
        ]];
        $timers = $restore = [];
        foreach ($schedules as $index => $schedule) {
            $enabled = $schedule->desired_timer_state === DesiredTimerState::Enabled;
            $prefix = 'orbit-schedule-'.$schedule->id;
            $timer = 'timer-'.$index;
            if ($action === 'wake') {
                if ($enabled) {
                    $timers[$timer] = [...RustContainerSchedule::timerStep($project, $guest, $prefix.'.timer', true, true),
                        'cleanup_after' => 'power-transition'];
                }

                continue;
            }
            $timers[$timer] = RustContainerSchedule::timerStep($project, $guest, $prefix.'.timer', false, false);
            $timers['manual-'.$index] = RustContainerSchedule::timerStep($project, $guest, $prefix.'-manual.timer', false, false);
            if ($enabled) {
                $restore['restore-'.$index] = [...RustContainerSchedule::timerStep($project, $guest, $prefix.'.timer', true, true),
                    'cleanup_after' => $timer, 'cleanup_published' => true, 'cleanup_only' => true,
                    'require_done' => ['check-running'], 'optional' => true];
            }
        }
        if ($action === 'wake') {
            return $power + $timers;
        }
        if ($restore !== []) {
            $restore = ['check-running' => [
                'action' => 'incus.instance.read',
                'input' => ['project' => $project, 'name' => $guest, 'timeout_seconds' => 5],
                'expect' => ['state' => 'present', 'status' => 'Running'],
                'cleanup_after' => array_key_first($timers), 'cleanup_published' => true,
                'cleanup_only' => true, 'optional' => true,
            ]] + $restore;
        }

        return $timers + $power + $restore;
    }
}
