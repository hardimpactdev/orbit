<?php

declare(strict_types=1);

use App\Domain\Engine\EngineKinds;
use App\Domain\Firewall\FirewallEngineFlow;
use App\Domain\Instances\InstanceCompleteEngineFlow;
use App\Domain\Instances\InstanceCreateEngineFlow;
use App\Domain\Instances\InstanceDestroyEngineFlow;
use App\Domain\Instances\InstanceFinalizeEngineFlow;
use App\Domain\Instances\InstanceFleetEngineFlow;
use App\Domain\Processes\ProcessControlEngineFlow;
use App\Domain\Routes\RouteDestroyEngineFlow;
use App\Domain\Routes\RouteEngineFlow;
use App\Domain\Routes\RouteUpdateEngineFlow;
use App\Domain\Schedules\ScheduleEnableEngineFlow;
use App\Domain\Tasks\TaskSyncEngineFlow;

// The maps EngineKinds held inline before each flow registered its own kinds (main d50bc693d3), in the same order.
it('gathers the kind-to-flow map from the flows exactly as it was', function (): void {
    expect(EngineKinds::Definitions)->toBe([
        'firewall.allow' => FirewallEngineFlow::class,
        'firewall.deny' => FirewallEngineFlow::class,
        'firewall.remove' => FirewallEngineFlow::class,
        'route.create' => RouteEngineFlow::class,
        'route.destroy' => RouteDestroyEngineFlow::class,
        'route.update' => RouteUpdateEngineFlow::class,
        'instance.create' => InstanceCreateEngineFlow::class,
        'instance.destroy' => InstanceDestroyEngineFlow::class,
        'instance.complete' => InstanceCompleteEngineFlow::class,
        'instance.fleet' => InstanceFleetEngineFlow::class,
        'instance.finalize' => InstanceFinalizeEngineFlow::class,
        'tasks.sync' => TaskSyncEngineFlow::class,
        'process.start' => ProcessControlEngineFlow::class,
        'process.stop' => ProcessControlEngineFlow::class,
        'process.restart' => ProcessControlEngineFlow::class,
        'schedule.enable' => ScheduleEnableEngineFlow::class,
    ]);
});

it('gathers the child kinds from the flows exactly as they were', function (): void {
    expect((new ReflectionClassConstant(EngineKinds::class, 'Follows'))->getValue())
        ->toBe(['instance.fleet' => 'instance.create', 'instance.complete' => 'instance.create', 'instance.finalize' => 'instance.create']);
});

it('binds each kind to the flow that registers it', function (): void {
    foreach (EngineKinds::Definitions as $kind => $flow) {
        expect($flow::Binding)->toHaveKey($kind);
    }
});
