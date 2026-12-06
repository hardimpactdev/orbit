<?php

declare(strict_types=1);

use App\Domain\Broadcasting\RecordBroadcast;
use App\Domain\Tasks\TaskBroadcasts;
use App\Domain\Tasks\TaskExecutionLock;
use App\Domain\Tasks\TaskGroupStatus;
use App\Domain\Tasks\TaskWorkspaceWaiting;
use App\Infrastructure\Engine\RustFirewallNotices;
use App\Infrastructure\Tasks\RustTaskCancelEffects;
use App\Models\Project;
use App\Models\Task;
use Illuminate\Foundation\Testing\LazilyRefreshDatabase;
use Illuminate\Support\Facades\DB;
use Illuminate\Support\Facades\Event;

uses(LazilyRefreshDatabase::class);

it('keeps task cancellation snapshots together until the idle relay can claim the group', function (): void {
    $project = Project::query()->create([
        'name' => 'Relay', 'slug' => 'relay', 'repository_url' => 'https://github.com/orbit/relay.git', 'default_branch' => 'main',
    ]);
    $group = Task::query()->create([
        'project_id' => $project->id, 'title' => 'Cancelled group', 'brief' => 'Fixture', 'status' => TaskGroupStatus::Cancelled,
    ]);
    app(TaskBroadcasts::class)->flush();
    $events = [];
    Event::listen(RecordBroadcast::class, static function (RecordBroadcast $event) use (&$events): void {
        $events[] = [$event->broadcastAs(), $event->channel];
    });
    foreach (['operation.created', 'operation.updated'] as $index => $type) {
        DB::table('rust_firewall_notices')->insert([
            'id' => $index + 1, 'type' => $type, 'fleet' => true, 'notice' => '{"id":7}',
        ]);
    }
    DB::table('rust_task_cancel_effects')->insert([
        'operation_id' => 7, 'group_id' => $group->id, 'created_notice_id' => 1, 'updated_notice_id' => 2,
    ]);
    $lock = new class implements TaskExecutionLock
    {
        public bool $busy = true;

        public function synchronized(int $groupId, Closure $operation, bool $wait = true): mixed
        {
            expect($wait)->toBeFalse();
            if ($this->busy) {
                throw new TaskWorkspaceWaiting('Fixture group is busy.');
            }

            return $operation();
        }
    };
    app()->instance(TaskExecutionLock::class, $lock);
    app(RustFirewallNotices::class)->relay();
    app(RustTaskCancelEffects::class)->relay();
    expect($events)->toBe([])->and(DB::table('rust_firewall_notices')->count())->toBe(2);

    $lock->busy = false;
    app(RustTaskCancelEffects::class)->relay();
    app(RustTaskCancelEffects::class)->relay();
    app(RustFirewallNotices::class)->relay();

    // The claim runs the Task effects; the engine subscriber's own notice relay then sends the released Operation snapshots.
    expect($events)->toBe([
        ['task_group.updated', 'orbit'],
        ['operation.created', 'orbit'],
        ['operation.updated', 'operation.7'],
        ['operation.updated', 'orbit'],
    ])->and(DB::table('rust_task_cancel_effects')->count())->toBe(0)
        ->and(DB::table('rust_firewall_notices')->count())->toBe(0);
});
