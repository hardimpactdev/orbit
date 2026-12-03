<?php

declare(strict_types=1);

use App\Domain\Tasks\TaskBroadcastObserver;
use App\Domain\Tasks\TaskBroadcasts;
use App\Domain\Tasks\TaskGroupStatus;
use App\Domain\Tasks\TaskStatus;
use App\Models\Project;
use App\Models\Task;
use Illuminate\Foundation\Testing\RefreshDatabase;

uses(RefreshDatabase::class);

it('resolves the active scoped TaskBroadcasts instance after scoped instances are forgotten', function (): void {
    $observer = app(TaskBroadcastObserver::class);
    $stale = app(TaskBroadcasts::class);

    // Simulates Octane resetting scoped services between requests while an observer instance stays constructed.
    app()->forgetScopedInstances();
    $fresh = app(TaskBroadcasts::class);
    expect($fresh)->not->toBe($stale);

    $project = Project::query()->create([
        'name' => 'Broadcast Observer Test',
        'slug' => 'broadcast-observer-test',
        'code' => 'BOT',
        'type' => 'laravel-app',
    ]);
    $group = Task::withoutEvents(static fn (): Task => Task::query()->create([
        'project_id' => $project->id,
        'title' => 'Observer group',
        'brief' => 'Verify request-scoped broadcasts.',
        'status' => TaskGroupStatus::Running,
        'orchestration' => 'external',
        'mode' => 'manual',
    ]));
    $subtask = Task::withoutEvents(static fn (): Task => Task::query()->create([
        'parent_id' => $group->id,
        'position' => 1,
        'title' => 'Observer subtask',
        'brief' => 'Transition status.',
        'status' => TaskStatus::Todo,
    ]));

    $subtask->status = TaskStatus::Running;
    $subtask->syncChanges();
    $observer->updated($subtask);

    $groups = (new ReflectionProperty(TaskBroadcasts::class, 'groups'))->getValue($fresh);
    $staleGroups = (new ReflectionProperty(TaskBroadcasts::class, 'groups'))->getValue($stale);

    expect($groups)->toHaveKey($group->id)
        ->and($staleGroups)->toBe([]);
});
