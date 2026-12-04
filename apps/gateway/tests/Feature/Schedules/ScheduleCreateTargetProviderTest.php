<?php

declare(strict_types=1);

use App\Console\Commands\EngineScheduleCreateTargetCommand;
use App\Data\Schedules\AddScheduleData;
use App\Domain\InstanceMigration\MigrateSchedules;
use App\Domain\Nodes\RoleName;
use App\Domain\Schedules\RustContainerSchedule;
use App\Domain\Schedules\RustScheduleCron;
use App\Domain\Schedules\RustScheduleRun;
use App\Domain\Schedules\ScheduleOperationAdmission;
use App\Domain\Schedules\SchedulePrivateMaterial;
use App\Domain\Schedules\ScheduleRuntimeAccount;
use App\Domain\Schedules\ScheduleRuntimeAccountResolver;
use App\Domain\Schedules\ScheduleSpecificationValidator;
use App\Domain\Schedules\ScheduleTargetResolver;
use App\Domain\Schedules\ScheduleTargetType;
use App\Infrastructure\Swamp\SwampSshExecutionInput;
use App\Models\Node;
use App\Models\Schedule;
use Illuminate\Foundation\Testing\LazilyRefreshDatabase;

uses(LazilyRefreshDatabase::class);

it('qualifies a retained node-trigger Schedule create for the Rust public handler', function (): void {
    $node = Node::withoutEvents(fn (): Node => Node::query()->create([
        'name' => 'schedule-node', 'status' => 'active', 'platform' => 'linux',
        'wireguard_ip' => '10.44.0.9', 'public_ssh_host' => '10.44.0.9', 'user' => 'orbit',
    ]));
    $node->roles()->create(['role' => RoleName::Gateway, 'status' => 'active']);
    $schedule = Schedule::query()->create([
        'id' => '66ef0acc-8d20-416f-9080-473422752da6',
        'target_type' => Node::class, 'target_id' => $node->id, 'host_node_id' => $node->id,
        'name' => 'retained-node', 'calendar' => 'daily', 'command' => 'echo retained',
        'timeout_seconds' => 300, 'desired_timer_state' => 'enabled',
        'trigger' => 'node', 'status' => 'active',
    ]);

    app()->instance(ScheduleRuntimeAccountResolver::class, new class implements ScheduleRuntimeAccountResolver
    {
        public function resolve(Node $node, string $user): ScheduleRuntimeAccount
        {
            return new ScheduleRuntimeAccount($user, $user, '/home/'.$user, '/bin/bash');
        }
    });

    $command = app(EngineScheduleCreateTargetCommand::class);
    $method = new ReflectionMethod($command, 'qualify');
    $result = $method->invoke(
        $command,
        new AddScheduleData(
            targetType: ScheduleTargetType::Node,
            targetId: $node->id,
            name: 'retained-node',
            calendar: 'daily',
            command: 'echo retained',
            timeoutSeconds: 300,
            start: true,
        ),
        $node->id,
        app(ScheduleSpecificationValidator::class),
        app(ScheduleTargetResolver::class),
        app(RustScheduleCron::class),
        app(SchedulePrivateMaterial::class),
        app(RustScheduleRun::class),
        app(RustContainerSchedule::class),
        app(MigrateSchedules::class),
        app(ScheduleOperationAdmission::class),
        app(SwampSshExecutionInput::class),
    );

    expect($result['mode'])->toBe('node')
        ->and($result['existing_id'])->toBe($schedule->id)
        ->and($result['workflow'])->toBe('operation-schedule-create')
        ->and($result['operation_input']['id'])->toBe($schedule->id);
    $this->assertDatabaseCount('operations', 0);
});
