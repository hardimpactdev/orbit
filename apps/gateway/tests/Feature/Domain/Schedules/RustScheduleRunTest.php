<?php

declare(strict_types=1);

use App\Domain\Operations\OperationStatus;
use App\Domain\Schedules\ScheduleRunStatus;
use App\Domain\Shared\LifecycleStatus;
use App\Infrastructure\Engine\RustReceiptSettlement;
use App\Models\Node;
use App\Models\Operation;
use App\Models\OperationEngineStep;
use App\Models\Schedule;
use Illuminate\Foundation\Testing\LazilyRefreshDatabase;

uses(LazilyRefreshDatabase::class);

it('projects only the frozen invocation result after retirement', function (array $observation, string $expected, ?string $error): void {
    $node = Node::withoutEvents(fn (): Node => Node::query()->create([
        'name' => 'schedule-run', 'platform' => 'linux', 'status' => 'active', 'wireguard_ip' => '10.44.0.2', 'public_ssh_host' => '10.44.0.2', 'user' => 'orbit',
    ]));
    $schedule = Schedule::query()->create([
        'target_type' => Node::class, 'target_id' => $node->id, 'host_node_id' => $node->id, 'name' => 'minute',
        'calendar' => '* * * * *', 'command' => 'true', 'timeout_seconds' => 60,
        'status' => LifecycleStatus::Active, 'desired_timer_state' => 'disabled',
    ]);
    $operation = Operation::query()->create([
        'kind' => 'schedule.run', 'target_type' => 'node_schedules', 'target_id' => $node->id, 'node_id' => $node->id,
        'operation_version' => 1, 'status' => OperationStatus::Running, 'sequence' => 2, 'attempts' => 1,
        'lock_key' => 'schedule-run:fixture', 'input' => ['id' => $schedule->id],
    ]);
    $operation->forceFill(['state' => ['swamp_run_id' => 'engine-'.$operation->id, 'engine' => [
        'owner' => 'rust', 'started_ms' => 1000, 'finished_ms' => 2000, 'receipt_plan' => ['kind' => 'schedule.run'],
        'receipt_outcome' => ['status' => 'succeeded', 'timed_out' => false, 'failed_step' => null, 'published' => true],
    ]]])->save();
    OperationEngineStep::query()->create([
        'operation_id' => $operation->id, 'name' => 'observe', 'node_id' => $node->id, 'action' => 'systemd.transient.exec.read',
        'target' => (string) $node->id, 'after' => [], 'status' => 'done', 'budget_ms' => 1000, 'resend_ms' => 1000, 'output' => json_encode($observation, JSON_THROW_ON_ERROR),
    ]);

    app(RustReceiptSettlement::class)->apply($operation->id);
    expect($operation->refresh()->status->value)->toBe($expected)
        ->and($operation->error_code)->toBe($error)
        ->and($operation->result)->toBe($error === null ? ['ready' => true] : ['error_code' => $error])
        ->and($schedule->refresh()->last_run_status)->toBe($error === null ? ScheduleRunStatus::Success : ScheduleRunStatus::Error)
        ->and($schedule->desired_timer_state->value)->toBe('disabled');
})->with([
    'success' => [['state' => 'exited', 'exit_code' => 0], 'succeeded', null],
    'command failure' => [['state' => 'exited', 'exit_code' => 78], 'failed', 'schedule.run_failed'],
    'boot interrupted' => [['state' => 'boot_changed'], 'interrupted', 'schedule.run_failed'],
]);
