<?php

declare(strict_types=1);

use App\Domain\NodeFacts\NodeFactKind;
use App\Domain\Schedules\ScheduleInstallUnits;
use App\Infrastructure\AgentView\CacheAgentStateView;
use App\Models\Instance;
use App\Models\NodeFact;
use App\Models\Project;
use App\Models\Schedule;
use Illuminate\Contracts\Console\Kernel;

require 'vendor/autoload.php';
$app = require 'bootstrap/app.php';
$app->make(Kernel::class)->bootstrap();

try {
    $dir = $argv[1];
    $view = app(CacheAgentStateView::class);
    $view->putNode(2, [], null, 1, CacheAgentStateView::now(), null);
    $view->putSubscriber(true, true, 1);
    NodeFact::query()->create([
        'node_id' => 2, 'kind' => NodeFactKind::Accounts, 'subject' => '',
        'digest' => str_repeat('a', 64), 'observed_at' => now(), 'received_at' => now(),
        'data' => ['accounts' => [['user' => 'orbit', 'group' => 'orbit', 'home' => '/home/orbit', 'shell' => '/bin/bash']]],
    ]);
    $project = Project::query()->create(['name' => 'Run fixture', 'slug' => 'run-fixture', 'type' => 'laravel-app']);
    $instance = Instance::query()->create([
        'project_id' => $project->id, 'node_id' => 2, 'name' => 'retained', 'environment' => 'development',
        'status' => 'active', 'checkout_path' => '/home/orbit/current', 'provisioning_step' => 'active',
    ]);
    $id = '3de98680-8c38-43d6-b860-7b35c473140f';
    $calendar = now()->addSeconds(10)->utc()->format('Y-m-d H:i:s').' UTC';
    $command = <<<'CMD'
test "$USER" = orbit && test "$SHELL" = /bin/bash && test "$PWD" = /home/orbit/current && printf '%s\n' 'private-fixture-sentinel' >> .schedule-run-proof && printf '%s\n' 'schedule-run-journal'
CMD;
    $schedule = Schedule::query()->create([
        'id' => $id, 'target_type' => Instance::MorphAlias, 'target_id' => $instance->id, 'host_node_id' => 2,
        'name' => 'retained', 'calendar' => $calendar, 'command' => $command, 'timeout_seconds' => 15,
        'desired_timer_state' => 'enabled', 'trigger' => 'node', 'status' => 'active',
    ]);
    if (getenv('ORBIT_RUST_RECEIPT_PLANS') === 'schedule.run') {
        $worker = app(App\Infrastructure\Engine\RustReceiptPlan::class);
        $bus = app(App\Infrastructure\Engine\EngineBus::class);
        $checks = [
            'worker' => app(App\Infrastructure\Engine\RustEngineWorker::class)->supportsLocalPlan('schedule.run.r1'),
            'protected_stdin' => in_array('systemd.transient.exec.protected_stdin', $bus->nodeFeatures(2), true),
            'recipient_and_profile' => app(App\Domain\Schedules\RustScheduleRun::class)->certified(2) !== null,
            'app_dev' => $instance->placedOnAppDev(),
        ];
        $read = $worker->read(2, ['boot' => ['machine.boot.read', []], 'account' => ['account.read', ['user' => 'orbit']]]);
        $checks['boot'] = isset($read['boot']['boot_id']);
        $checks['account'] = ($read['account']['state'] ?? null) === 'present';
        try {
            $target = app(App\Domain\Schedules\ScheduleTargetResolver::class)->forSchedule($schedule);
            $checks['checkout_account'] = $target->home === ($read['account']['home'] ?? null)
                && $target->group === ($read['account']['group'] ?? null) && $target->shell === '/bin/bash';
        } catch (App\Domain\Schedules\ScheduleOperationException) {
            $checks['checkout_account'] = false;
        }
        foreach ($checks as $check => $passed) {
            if (! $passed) {
                fwrite(STDERR, 'qualification failed '.$check.PHP_EOL);
            }
        }
        if (in_array(false, $checks, true)) {
            exit(1);
        }
    }
    $view->putNode(2, [], null, 2, CacheAgentStateView::now(), null);
    $view->putSubscriber(true, true, 1);
    $calendar = now()->addSeconds(10)->utc()->format('Y-m-d H:i:s').' UTC';
    $schedule->update(['calendar' => $calendar]);
    $units = ScheduleInstallUnits::render([
        'id' => $id, 'command_hash' => hash('sha256', $command), 'calendar' => $calendar, 'timeout_seconds' => 15,
        'user' => 'orbit', 'group' => 'orbit', 'home' => '/home/orbit', 'shell' => '/bin/bash',
        'working_directory' => '/home/orbit/current', 'login_shell' => true,
    ]);
    if ($units === null) {
        throw new RuntimeException('the fixture cannot render the timer');
    }
    file_put_contents($dir.'/schedule.service', $units['service']);
    file_put_contents($dir.'/schedule.timer', $units['timer']);
    echo json_encode(['schedule' => $id], JSON_THROW_ON_ERROR);
} catch (Throwable $exception) {
    $code = $exception instanceof App\Domain\Shared\ResourceOperationException ? $exception->errorCode : '';
    fwrite(STDERR, sprintf("fixture failure %s %s:%d %s\n", $exception::class, basename($exception->getFile()), $exception->getLine(), $code));
    exit(1);
}
