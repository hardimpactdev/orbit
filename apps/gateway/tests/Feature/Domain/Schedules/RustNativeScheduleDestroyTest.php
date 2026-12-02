<?php

declare(strict_types=1);

use App\Domain\Operations\OperationStatus;
use App\Domain\Schedules\RustNativeSchedules;
use App\Domain\Schedules\RustScheduleCron;
use App\Domain\Schedules\RustScheduleDue;
use App\Domain\Shared\ResourceOperationException;
use App\Infrastructure\Engine\RustReceiptSettlement;
use App\Models\Node;
use App\Models\Operation;
use App\Models\OperationEngineStep;
use App\Models\Schedule;
use App\Support\ValidatedData;
use Illuminate\Foundation\Testing\LazilyRefreshDatabase;
use Illuminate\Support\Facades\DB;
use Illuminate\Support\Facades\Http;

uses(LazilyRefreshDatabase::class);

it('fences retirement against cached due slots while an admitted fire retains its own input', function (): void {
    $node = Node::withoutEvents(fn (): Node => Node::query()->create([
        'name' => 'schedule-retirement', 'platform' => 'linux', 'status' => 'active', 'wireguard_ip' => '10.44.0.2',
        'public_ssh_host' => '10.44.0.2', 'user' => 'orbit',
    ]));
    $schedule = new Schedule([
        'target_type' => Node::class, 'target_id' => $node->id, 'host_node_id' => $node->id, 'name' => 'retiring',
        'calendar' => '* * * * *', 'command' => '', 'status' => 'active', 'desired_timer_state' => 'enabled',
    ]);
    $schedule->runtime_owner = RustScheduleCron::Owner;
    $schedule->save();
    DB::table('schedule_native_definitions')->insert([
        'schedule_id' => $schedule->id, 'revision' => 'definition', 'material_revision' => 'material',
        'command_sha256' => hash('sha256', 'true'), 'placement_hash' => str_repeat('a', 64), 'trigger_epoch' => 3, 'last_fire_sequence' => 1,
    ]);
    DB::table('schedule_native_material')->insert([
        'schedule_id' => $schedule->id, 'revision' => 'material', 'wrapped_key' => 'fixture', 'content' => 'fixture',
    ]);
    $at = time();
    DB::table('schedule_native_lease')->insert([
        'id' => 1, 'epoch' => 4, 'worker' => 'fixture', 'started_at' => $at - 100, 'expires_at' => $at + 120,
    ]);
    DB::table('schedule_native_triggers')->insert([
        'schedule_id' => $schedule->id, 'definition_revision' => 'definition', 'epoch' => 3, 'enabled_after' => $at - 60,
        'cursor' => $at - 30, 'next_due' => $at,
    ]);
    $fire = Operation::query()->create([
        'kind' => 'schedule.run', 'target_type' => 'node_schedules', 'target_id' => $node->id, 'node_id' => $node->id,
        'operation_version' => 1, 'status' => OperationStatus::Running, 'sequence' => 2, 'attempts' => 1,
        'triggered_by' => 'schedule', 'lock_key' => 'schedule-run:fixture', 'input' => ['id' => $schedule->id],
    ]);
    DB::table('schedule_native_fires')->insert([
        'schedule_id' => $schedule->id, 'sequence' => 1, 'trigger_epoch' => 3, 'due_at' => $at - 30,
        'operation_id' => $fire->id, 'disposition' => 'admitted',
    ]);

    $runtime = app(RustNativeSchedules::class);
    expect(fn () => $runtime->destroy($schedule, $node, null))->toThrow(ResourceOperationException::class, 'The Schedule retirement is unconfirmed.');
    expect($schedule->refresh()->status->value)->toBe('removing')
        ->and(DB::table('schedule_native_effective')->where('schedule_id', $schedule->id)->exists())->toBeFalse()
        ->and(DB::table('schedule_native_material')->where('schedule_id', $schedule->id)->exists())->toBeTrue();

    $fire->forceFill(['state' => ['swamp_run_id' => 'engine-'.$fire->id, 'engine' => [
        'owner' => 'rust', 'started_ms' => 1000, 'receipt_plan' => ['kind' => 'schedule.run',
            'steps' => ['start' => ['input' => ['stdin' => ['ciphertext' => ['blob' => ['base64' => 'fixture']]]]]]],
    ]]])->save();
    $destroyed = $runtime->destroy($schedule, $node, null);
    $retirement = ValidatedData::object($destroyed->state['schedule_retirement'] ?? []);
    expect($destroyed->result)->toBe(['ready' => true])
        ->and($retirement['last_fire_operation'] ?? null)->toBe($fire->id)
        ->and(Schedule::query()->whereKey($schedule->id)->exists())->toBeFalse()
        ->and(DB::table('schedule_native_material')->where('schedule_id', $schedule->id)->exists())->toBeFalse();

    config()->set('orbit.rust_engine_socket', '/fixture/engine.sock');
    Http::fake(['http://127.0.0.1/engine/schedule/due' => Http::response(['slots' => [
        ['schedule_id' => $schedule->id, 'definition_revision' => 'definition', 'epoch' => 3, 'lease_epoch' => 4,
            'due_at' => $at, 'seen_next_due' => $at, 'next_due' => $at + 60, 'missed' => false],
    ]])]);
    app(RustScheduleDue::class)->dispatch();
    expect(DB::table('schedule_native_fires')->where('schedule_id', $schedule->id)->count())->toBe(1);

    $state = $fire->state ?? [];
    $state['engine'] = [...ValidatedData::object($state['engine'] ?? []), 'finished_ms' => 2000,
        'receipt_outcome' => ['status' => 'succeeded', 'published' => true]];
    $fire->forceFill(['state' => $state])->save();
    OperationEngineStep::query()->create([
        'operation_id' => $fire->id, 'name' => 'observe', 'node_id' => $node->id, 'action' => 'systemd.transient.exec.read',
        'target' => (string) $node->id, 'after' => [], 'status' => 'done', 'budget_ms' => 1000, 'resend_ms' => 1000,
        'output' => '{"state":"exited","exit_code":0}',
    ]);
    app(RustReceiptSettlement::class)->apply($fire->id);
    expect($fire->refresh()->status)->toBe(OperationStatus::Succeeded)
        ->and(Schedule::query()->whereKey($schedule->id)->exists())->toBeFalse();
});
