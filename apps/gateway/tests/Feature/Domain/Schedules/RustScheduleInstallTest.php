<?php

declare(strict_types=1);

use App\Domain\Engine\EngineTargetFence;
use App\Domain\Operations\OperationStatus;
use App\Domain\Schedules\RustScheduleInstall;
use App\Domain\Schedules\ScheduleInstallUnits;
use App\Domain\Schedules\ScheduleInstanceOperation;
use App\Domain\Shared\LifecycleStatus;
use App\Domain\Shared\ResourceOperationException;
use App\Infrastructure\Engine\RustReceiptSettlement;
use App\Models\Node;
use App\Models\Operation;
use App\Models\Schedule;
use Illuminate\Foundation\Testing\LazilyRefreshDatabase;

uses(LazilyRefreshDatabase::class);

it('renders the same public unit bytes as stock without the command', function (): void {
    $id = '11111111-2222-4333-8444-555555555555';
    $command = 'private fixture command';
    $context = ['user' => 'app', 'group' => 'app', 'home' => '/home/app', 'working_directory' => '/home/app/percent%', 'shell' => '/bin/bash', 'login_shell' => false];
    $input = ['id' => $id, 'command' => $command, 'command_hash' => hash('sha256', $command), 'timeout_seconds' => 60,
        'calendar' => '*-*-* 06:00:00 UTC', 'desired' => 'disabled', ...$context];
    $template = json_decode(file_get_contents(base_path('../../swamp/extensions/behaviors/operations/processes-schedules/unit-templates.json')), true, flags: JSON_THROW_ON_ERROR);
    $expected = array_map(fn (string $unit): string => strtr($template[$unit], [
        '{{id}}' => $id, '{{command_hash}}' => $input['command_hash'], '{{timeout_seconds}}' => '60',
        '{{calendar}}' => $input['calendar'], '{{user}}' => 'app', '{{group}}' => 'app',
        '{{working_directory}}' => '/home/app/percent%%', '{{context}}' => json_encode($context, JSON_UNESCAPED_SLASHES | JSON_THROW_ON_ERROR),
    ]), ['service', 'timer']);
    $rendered = ScheduleInstallUnits::render($input);

    expect($rendered)->toBe(['service' => $expected[0], 'timer' => $expected[1]])
        ->and(implode('', $rendered))->not->toContain($command)
        ->and(ScheduleInstallUnits::render([...$input, 'calendar' => "bad\n[Service]"]))->toBeNull();
});

it('fences just the captured Schedule and applies a durable parent receipt once', function (): void {
    $node = Node::withoutEvents(fn (): Node => Node::query()->create([
        'name' => 'installer', 'platform' => 'linux', 'status' => 'active', 'wireguard_ip' => '10.44.0.2', 'public_ssh_host' => '10.44.0.2', 'user' => 'orbit',
    ]));
    $id = '11111111-2222-4333-8444-555555555555';
    $row = Schedule::query()->create([
        'id' => $id, 'target_type' => 'App\\Models\\Instance', 'target_id' => 33, 'host_node_id' => $node->id, 'name' => 'retained',
        'calendar' => '*-*-* 06:00:00 UTC', 'command' => 'true', 'timeout_seconds' => 60,
        'status' => LifecycleStatus::Provisioning, 'desired_timer_state' => 'disabled',
    ]);
    $operation = Operation::query()->create([
        'kind' => RustScheduleInstall::Kind, 'target_type' => 'instance', 'target_id' => 33, 'node_id' => $node->id,
        'operation_version' => 1, 'status' => OperationStatus::Running, 'sequence' => 2, 'attempts' => 1,
        'lock_key' => 'instance:33', 'input' => ['members' => [['id' => $id, 'input' => ['id' => $id]]]],
    ]);
    $operation->forceFill(['state' => ['swamp_run_id' => 'engine-'.$operation->id, 'engine' => [
        'owner' => 'rust', 'started_ms' => 1000, 'finished_ms' => 2000, 'receipt_plan' => ['kind' => RustScheduleInstall::Kind],
        'receipt_outcome' => ['status' => 'succeeded', 'timed_out' => false, 'failed_step' => null, 'published' => true],
    ]]])->save();
    expect(fn () => EngineTargetFence::free(EngineTargetFence::scheduleKey($id)))->toThrow(ResourceOperationException::class);
    EngineTargetFence::free(EngineTargetFence::scheduleKey('99999999-2222-4333-8444-555555555555'));

    app(RustReceiptSettlement::class)->apply($operation->id);
    expect($operation->refresh()->status)->toBe(OperationStatus::Succeeded)
        ->and($operation->result)->toBe(['ready' => true])
        ->and($row->refresh()->status)->toBe(LifecycleStatus::Active)
        ->and($row->last_run_at)->toBeNull();
    $sequence = $operation->sequence;
    app(ScheduleInstanceOperation::class)->applyReceipt($operation);
    expect($operation->refresh()->sequence)->toBe($sequence);
    EngineTargetFence::free(EngineTargetFence::scheduleKey($id));
});
