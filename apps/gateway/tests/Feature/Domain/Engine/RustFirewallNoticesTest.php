<?php

declare(strict_types=1);

use App\Domain\Broadcasting\RecordBroadcast;
use App\Domain\Tasks\TaskExecutionLock;
use App\Infrastructure\Engine\RustFirewallNotices;
use App\Infrastructure\Tasks\NativeTaskExecutionLock;
use App\Models\Project;
use App\Models\Task;
use Illuminate\Foundation\Testing\LazilyRefreshDatabase;
use Illuminate\Support\Facades\DB;
use Illuminate\Support\Facades\Event;
use Illuminate\Support\Facades\File;

uses(LazilyRefreshDatabase::class);

it('relays committed operation and rule snapshots in order once with the original time and identity', function (): void {
    Event::fake([RecordBroadcast::class]);
    $table = DB::table('rust_firewall_notices');
    $snapshot = ['id' => 42, 'status' => 'running', 'sequence' => 5];
    $row = ['type' => 'operation.updated', 'fleet' => false, 'created_at' => '2026-01-02 03:04:05', 'notice' => json_encode($snapshot, JSON_THROW_ON_ERROR)];
    DB::beginTransaction();
    $table->insert($row);
    DB::rollBack();
    app(RustFirewallNotices::class)->relay();
    Event::assertNotDispatched(RecordBroadcast::class);

    $table->insert($row);
    $table->insert([...$row, 'fleet' => true, 'notice' => '{"id":42,"status":"succeeded","sequence":7}']);
    $table->insert([...$row, 'type' => 'firewall.deleted', 'fleet' => true, 'notice' => '{"id":3,"port":"8443","protocol":"tcp","source":"any"}']);
    app(RustFirewallNotices::class)->relay();
    app(RustFirewallNotices::class)->relay();
    $sent = Event::dispatched(RecordBroadcast::class)->map(static fn (array $args): RecordBroadcast => $args[0])->all();
    expect(array_map(static fn (RecordBroadcast $event): array => [$event->channel, $event->id, $event->type->value], $sent))->toBe([
        ['operation.42', 42, 'operation.updated'], ['operation.42', 42, 'operation.updated'],
        ['orbit', 42, 'operation.updated'], ['orbit', 3, 'firewall.deleted'],
    ])->and($sent[0]->broadcastWith())->toBe(['type' => 'operation.updated', 'id' => 42, 'at' => '2026-01-02T03:04:05+00:00', 'data' => $snapshot])
        ->and($table->count())->toBe(0);
});

it('keeps task cancellation snapshots together until the group lock is free', function (): void {
    Event::fake([RecordBroadcast::class]);
    $project = Project::query()->create(['name' => 'Orbit', 'slug' => 'orbit', 'repository_url' => 'https://github.com/hardimpactdev/orbit.git',
        'default_branch' => 'main', 'root' => 'public']);
    $group = Task::withoutEvents(fn (): Task => Task::query()->create(['project_id' => $project->id, 'title' => 'Group', 'brief' => 'Brief', 'status' => 'todo']));
    DB::table('tasks')->where('id', $group->id)->update(['status' => 'cancelled', 'ended_at' => now(), 'settled_at' => now()]);

    $notices = DB::table('rust_firewall_notices');
    $created = $notices->insertGetId(['type' => 'operation.created', 'fleet' => true, 'notice' => '{"id":42,"status":"queued","sequence":1}']);
    $updated = $notices->insertGetId(['type' => 'operation.updated', 'fleet' => true, 'notice' => '{"id":42,"status":"succeeded","sequence":2}']);
    $pending = DB::table('rust_task_cancel_effects');
    $pending->insert(['operation_id' => 42, 'group_id' => $group->id, 'created_notice_id' => $created, 'updated_notice_id' => $updated]);

    $directory = sys_get_temp_dir().'/task-cancel-notices-'.bin2hex(random_bytes(6));
    app()->instance(TaskExecutionLock::class, new NativeTaskExecutionLock($directory));
    try {
        $relay = app(RustFirewallNotices::class);
        (new NativeTaskExecutionLock($directory))->synchronized($group->id, $relay->relay(...));
        Event::assertNotDispatched(RecordBroadcast::class);
        expect($pending->count())->toBe(1)->and($notices->count())->toBe(2);

        $relay->relay();
        $relay->relay();
        $sent = Event::dispatched(RecordBroadcast::class)->map(static fn (array $args): RecordBroadcast => $args[0])->all();
        expect(array_map(static fn (RecordBroadcast $event): array => [$event->type->value, $event->channel], $sent))->toBe([
            ['operation.created', 'orbit'], ['operation.updated', 'operation.42'], ['operation.updated', 'orbit'], ['task_group.updated', 'orbit'],
        ])->and($pending->count())->toBe(0)->and($notices->count())->toBe(0)
            ->and(DB::table('task_insight_records')->where('task_id', $group->id)->exists())->toBeTrue();
    } finally {
        File::deleteDirectory($directory);
    }
});
