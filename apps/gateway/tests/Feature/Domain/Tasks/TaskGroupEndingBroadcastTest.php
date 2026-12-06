<?php

declare(strict_types=1);

use App\Domain\Broadcasting\RecordBroadcast;
use App\Domain\Tasks\TaskBroadcasts;
use App\Domain\Tasks\TaskGroupEnding;
use App\Domain\Tasks\TaskGroupStatus;
use App\Models\Project;
use App\Models\Task;
use Illuminate\Foundation\Testing\LazilyRefreshDatabase;
use Illuminate\Support\Facades\DB;
use Illuminate\Support\Facades\Event;

uses(LazilyRefreshDatabase::class);

// A copy's destroy ends its group inside a long-running worker, where no request or command ends to flush the collected notices.
it('broadcasts the ended group itself, after the commit, without waiting for the process to end', function (bool $inTransaction): void {
    $project = Project::query()->create([
        'name' => 'Ending', 'slug' => 'ending', 'repository_url' => 'https://github.com/orbit/ending.git', 'default_branch' => 'main',
    ]);
    $group = Task::query()->create(['project_id' => $project->id, 'title' => 'Ending group', 'brief' => 'Fixture', 'status' => TaskGroupStatus::Todo]);
    app(TaskBroadcasts::class)->flush();
    $events = [];
    Event::listen(RecordBroadcast::class, static function (RecordBroadcast $event) use (&$events): void {
        $events[] = $event->broadcastAs();
    });

    $end = static fn () => app(TaskGroupEnding::class)->settle(Task::topLevel()->lockForUpdate()->findOrFail($group->id), 'tasks.cancel');
    if ($inTransaction) {
        DB::transaction(static function () use ($end, &$events): void {
            $end();
            expect($events)->toBe([]);
        });
    } else {
        $end();
    }

    expect($events)->toBe(['task_group.updated'])
        ->and($group->refresh()->status)->toBe(TaskGroupStatus::Cancelled);
})->with(['in the caller\'s transaction' => [true], 'outside one' => [false]]);
