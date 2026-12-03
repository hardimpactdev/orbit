<?php

declare(strict_types=1);

use App\Domain\Operations\OperationStatus;
use App\Domain\Projects\ProjectMaintenanceProjection;
use App\Domain\Tasks\TaskExtensionState;
use App\Domain\Tasks\TaskGroupStatus;
use App\Domain\Tasks\TaskStatus;
use App\Models\Operation;
use App\Models\Project;
use App\Models\Task;
use Illuminate\Foundation\Testing\LazilyRefreshDatabase;
use Illuminate\Support\Facades\DB;
use Illuminate\Support\Facades\Queue;
use Tests\Support\SwampNodeFixture;

uses(LazilyRefreshDatabase::class);

it('settles an ended published PR once inside the observed project transaction', function (string $state): void {
    Queue::fake();
    SwampNodeFixture::ensure();
    app(TaskExtensionState::class)->enable();
    $repository = 'https://github.com/example/trial.git';
    $url = 'https://github.com/example/trial/pull/7';
    $project = Project::query()->create([
        'name' => 'Trial', 'slug' => 'trial', 'repository_url' => $repository,
        'default_branch' => 'main', 'task_check' => 'bin/task-check', 'maintenance' => true,
    ]);
    $group = Task::query()->create([
        'project_id' => $project->id, 'title' => 'Update dependencies', 'brief' => 'Fixture',
        'status' => TaskGroupStatus::Running, 'orchestration' => 'external',
        'pr_url' => $url, 'watched_pr_url' => $url, 'watched_pr_state' => 'open',
    ]);
    $work = Task::query()->create([
        'parent_id' => $group->id, 'position' => 1, 'title' => 'Check', 'brief' => 'Fixture',
        'status' => TaskStatus::Completed,
    ]);
    $target = ['target_type' => 'task_group', 'target_id' => $group->id, 'input' => [], 'status' => OperationStatus::Succeeded];
    $check = Operation::query()->create([...$target, 'kind' => 'tasks.check', 'result' => ['outcome' => 'passed']]);
    $publish = Operation::query()->create([...$target, 'kind' => 'tasks.publish', 'result' => ['pull_request_url' => $url]]);
    $group->update(['maintenance' => ['changed' => true, 'check_operation_id' => $check->id, 'publish_operation_id' => $publish->id]]);
    $observe = Operation::query()->create([
        'kind' => 'project.observe', 'target_type' => 'project', 'target_id' => $project->id,
        'status' => OperationStatus::Running, 'state' => ['swamp_run_id' => 'stock-observe-run'],
        'input' => [
            'project' => ['repository' => $repository, 'default_branch' => 'main', 'check' => 'bin/task-check'],
            'groups' => [['id' => $group->id, 'watched_pr_state' => 'open']],
        ],
    ]);
    $result = [
        'run_id' => 'stock-observe-run', 'status' => 'succeeded',
        'started_at' => now()->subMinute()->toIso8601String(), 'finished_at' => now()->toIso8601String(),
        'result' => ['maintenance' => [
            'project_id' => $project->id,
            'observations' => [['group_id' => $group->id, 'url' => $url, 'state' => $state]],
        ]],
    ];

    $projector = app(ProjectMaintenanceProjection::class);
    DB::beginTransaction();
    try {
        $projector->apply($observe, $result);
        expect(Operation::query()->where('kind', 'tasks.maintenance_finish')->sole()->status)
            ->toBe(OperationStatus::Succeeded);
    } finally {
        DB::rollBack();
    }
    expect(Operation::query()->where('kind', 'tasks.maintenance_finish')->count())->toBe(0)
        ->and($observe->refresh()->status)->toBe(OperationStatus::Running)
        ->and($group->refresh()->status)->toBe(TaskGroupStatus::Running)
        ->and($group->watched_pr_state)->toBe('open');

    $projector->apply($observe, $result);
    $finish = Operation::query()->where('kind', 'tasks.maintenance_finish')->sole();
    $key = "maintenance-finish:{$group->id}:{$publish->id}";
    expect($observe->refresh()->status)->toBe(OperationStatus::Succeeded)
        ->and($finish->status)->toBe(OperationStatus::Succeeded)
        ->and($finish->idempotency_key)->toBe($key)
        ->and($finish->idempotency_fingerprint)->toBe(hash('sha256', $key))
        ->and($finish->result)->toBe(['group_id' => $group->id, 'instance_id' => null, 'released' => true])
        ->and($finish->state['swamp_run_id'] ?? null)->toBeNull()
        ->and($finish->lock_key)->toBeNull()
        ->and($group->refresh()->status)->toBe(TaskGroupStatus::Completed)
        ->and($group->watched_pr_number)->toBe(7)
        ->and($group->watched_pr_state)->toBe($state)
        ->and($group->watched_pr_completion)->toBe($state)
        ->and($group->maintenance['check_operation_id'])->toBe($check->id)
        ->and($group->maintenance['publish_operation_id'])->toBe($publish->id)
        ->and($work->refresh()->status)->toBe(TaskStatus::Completed);

    $projector->apply($observe, $result);
    expect(Operation::query()->where('kind', 'tasks.maintenance_finish')->sole()->getAttributes())
        ->toBe($finish->getAttributes());
    Queue::assertNothingPushed();
})->with(['merged', 'closed']);
