<?php

declare(strict_types=1);

use App\Domain\Schedules\ContainerScheduleUnits;
use App\Domain\Schedules\RustContainerSchedule;
use App\Models\Instance;
use App\Models\Project;
use App\Models\Schedule;

function containerScheduleUnitFixture(): array
{
    $instance = new Instance(['root' => 'apps/site/public']);
    $instance->setRelation('project', new Project(['php_version' => '8.4']));
    $schedule = new Schedule(['id' => 'b4548e38-fee0-4b13-b744-1de54b16e8cb', 'name' => 'laravel-scheduler',
        'calendar' => '*-*-* *:*:00', 'command' => 'php artisan schedule:run --no-interaction',
        'timeout_seconds' => 300, 'desired_timer_state' => 'enabled']);

    return [$schedule, $instance];
}

it('renders a local development timer and the workspace service', function (): void {
    [$schedule, $instance] = containerScheduleUnitFixture();
    $units = ContainerScheduleUnits::render($schedule, $instance);

    expect($units['service_bytes'])->toContain('User=www-data', 'Group=www-data', 'WorkingDirectory=/srv/workspace/apps/site',
        'EnvironmentFile=-/srv/workspace/apps/site/.env', 'TimeoutStartSec=300')
        ->and($units['timer_bytes'])->toContain('Persistent=false', 'DeferReactivation=true', 'OnCalendar=*-*-* *:*:00', 'Unit='.$units['service'])
        ->and($units['trigger_bytes'])->toContain('OnActiveSec=1s', 'RemainAfterElapse=true', 'Unit='.$units['service']);
});

it('binds each operation to one running guest and keeps timer controls separate from the service', function (string $verb, string $step, string $action): void {
    [$schedule, $instance] = containerScheduleUnitFixture();
    $plan = RustContainerSchedule::steps($schedule, $instance, 'orbit-instances', 'instance-42', $verb, $schedule->command);

    expect(array_key_first($plan))->toBe('check-container')
        ->and($plan['check-container']['expect'])->toBe(['state' => 'present', 'status' => 'Running'])
        ->and($plan[$step]['action'])->toBe($action)
        ->and($plan[$step]['input']['at'])->toBe(['instance' => ['project' => 'orbit-instances', 'name' => 'instance-42']]);

    $controls = array_filter($plan, static fn (array $step): bool => $step['action'] === 'systemd.unit.ensure');
    foreach ($controls as $control) {
        expect($control['input']['unit'])->toEndWith($verb === 'run' ? '-manual.timer' : '.timer');
    }
})->with([
    ['create', 'install-script', 'file.ensure'],
    ['enable', 'apply-timer', 'systemd.unit.ensure'],
    ['disable', 'apply-timer', 'systemd.unit.ensure'],
    ['run', 'trigger-service', 'systemd.unit.ensure'],
    ['destroy', 'remove-script', 'file.ensure'],
]);
