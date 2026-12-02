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
        // A stopped guest starts its enabled timers at boot. Only an actual managed freeze needs a thaw graph.
        if ($action === 'wake' && ExecutorPowerIntent::frozenSleep($instance, $runtime) === null) {
            return null;
        }
        if (! $this->receipts->available('schedule.container', $instance->node_id, ['systemd.unit.ensure'], ['systemd.unit.ensure_at'], owned: true)) {
            throw new ResourceOperationException('schedule.target_unavailable', 'The container Schedule timer worker is unavailable.', 503);
        }
        $steps = self::steps($action, $instance->id, $runtime->incus_project, $runtime->container_name, $schedules,
            ($input['route'] ?? false) === true, data_get($input, 'container.web_config') !== null);
        $operation = $this->operations->execute('instance.'.$action, 'instance', $instance->id, $instance->node_id,
            [...$input, 'container_schedule_power' => true], $caller, $requestId,
            lockKey: OperationStore::lockKey('instance', $instance->id), start: false);
        $this->receipts->bind($operation, $steps);

        return $operation;
    }

    /** @param iterable<Schedule> $schedules
     * @return array<string,array<string,mixed>>
     */
    public static function steps(string $action, int $id, string $project, string $guest, iterable $schedules, bool $route, bool $web): array
    {
        $power = ['power-transition' => [
            'action' => $action, 'target' => (string) $id, 'input' => $action === 'wake' && $web ? ['web' => ['ready_seconds' => 30]] : ['power_transition' => true],
            'power_check' => $action === 'sleep' && $route ? 'route' : ($action === 'wake' && ! $web ? 'no_web' : 'default'),
        ]];
        $timers = [];
        foreach ($schedules as $index => $schedule) {
            $enabled = $schedule->desired_timer_state === DesiredTimerState::Enabled;
            $prefix = 'orbit-schedule-'.$schedule->id;
            if ($action === 'sleep' || $enabled) {
                $timers['timer-'.$index] = RustContainerSchedule::timerStep($project, $guest, $prefix.'.timer', $enabled, $action === 'wake');
            }
            if ($action === 'sleep') {
                $timers['manual-'.$index] = RustContainerSchedule::timerStep($project, $guest, $prefix.'-manual.timer', false, false);
            }
        }

        return $action === 'sleep' ? $timers + $power : $power + $timers;
    }
}
