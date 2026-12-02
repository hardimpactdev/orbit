<?php

declare(strict_types=1);

use App\Domain\Engine\EngineRun;
use App\Domain\NodeFacts\NodeFactKind;
use App\Domain\Schedules\ScheduleInstanceOperation;
use App\Infrastructure\AgentView\CacheAgentStateView;
use App\Models\Instance;
use App\Models\NodeFact;
use App\Models\Project;
use App\Models\Schedule;
use App\Models\ScheduleDefinition;
use Illuminate\Contracts\Console\Kernel;

require 'vendor/autoload.php';
$app = require 'bootstrap/app.php';
$app->make(Kernel::class)->bootstrap();

try {
    $view = app(CacheAgentStateView::class);
    $view->putNode(2, [], null, 1, CacheAgentStateView::now(), null);
    $view->putSubscriber(true, true, 1);
    NodeFact::query()->create([
        'node_id' => 2, 'kind' => NodeFactKind::Accounts, 'subject' => '',
        'digest' => str_repeat('a', 64), 'observed_at' => now(), 'received_at' => now(),
        'data' => ['accounts' => [['user' => 'orbit', 'group' => 'orbit', 'home' => '/home/orbit', 'shell' => '/bin/bash']]],
    ]);
    $project = Project::query()->create(['name' => 'Installer fixture', 'slug' => 'installer', 'type' => 'laravel-app']);
    $instance = Instance::query()->create([
        'project_id' => $project->id, 'node_id' => 2, 'name' => 'retained', 'environment' => 'production',
        'status' => 'active', 'checkout_path' => '/home/orbit/releases/initial', 'production_user' => 'orbit',
        'production_home' => '/home/orbit', 'provisioning_step' => 'active',
    ]);
    $definition = ScheduleDefinition::query()->create([
        'project_id' => $project->id, 'name' => 'archive', 'environments' => ['production'],
        'spec' => ['calendar' => '*-*-* 06:00:00 UTC', 'command' => 'printf fixture-run', 'timeout_seconds' => 60],
    ]);
    $operation = app(ScheduleInstanceOperation::class)->execute($instance);
    $schedule = Schedule::query()->where('source_definition_id', $definition->id)->sole();
    echo json_encode([
        'operation' => $operation->id, 'schedule' => $schedule->id, 'source_definition' => $definition->id,
        'rust' => ($operation->state['swamp_run_id'] ?? null) === EngineRun::runIdOf($operation->id),
    ], JSON_THROW_ON_ERROR);
} catch (Throwable $exception) {
    $location = sprintf('%s:%d', basename($exception->getFile()), $exception->getLine());
    $code = $exception instanceof App\Domain\Shared\ResourceOperationException ? $exception->errorCode : '';
    fwrite(STDERR, sprintf("fixture failure %s %s %s\n", $exception::class, $location, $code));
    exit(1);
}
