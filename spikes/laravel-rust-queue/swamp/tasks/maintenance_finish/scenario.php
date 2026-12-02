<?php

declare(strict_types=1);

use App\Models\Operation;
use App\Models\Task;

require __DIR__.'/project-scenario.php';

if ($action === 'seed') {
    $group = Task::topLevel()->where('project_id', 32)->sole();
    $url = $group->watched_pr_url;
    $group->update(['status' => 'settling', 'pr_url' => $url]);
    Task::query()->create([
        'parent_id' => $group->id, 'position' => 1, 'title' => 'Check', 'brief' => 'Fixture',
        'status' => 'completed',
    ]);
    $operation = [
        'target_type' => 'task_group', 'target_id' => $group->id, 'input' => [],
        'status' => 'succeeded',
    ];
    $check = Operation::query()->create([...$operation, 'kind' => 'tasks.check', 'result' => ['outcome' => 'passed']]);
    $publish = Operation::query()->create([...$operation, 'kind' => 'tasks.publish', 'result' => ['pull_request_url' => $url]]);
    $group->update(['maintenance' => [
        'changed' => true, 'check_operation_id' => $check->id, 'publish_operation_id' => $publish->id,
    ]]);
}
