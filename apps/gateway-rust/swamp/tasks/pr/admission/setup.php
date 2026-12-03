<?php

declare(strict_types=1);

use App\Domain\Tasks\TaskExtensionState;
use App\Domain\Tasks\TaskGroupStatus;
use App\Domain\Tasks\TaskStatus;
use App\Models\Node;
use App\Models\Operation;
use App\Models\Project;
use App\Models\Task;
use Illuminate\Contracts\Console\Kernel;
use Illuminate\Support\Facades\DB;

require 'vendor/autoload.php';
$app = require 'bootstrap/app.php';
$app->make(Kernel::class)->bootstrap();

if ($argv[1] === 'cleanup') {
    $fixture = json_decode(stream_get_contents(STDIN), true, flags: JSON_THROW_ON_ERROR);
    DB::transaction(static function () use ($fixture): void {
        $groupIds = $fixture['all_groups'] ?? [];
        if ($groupIds !== []) {
            $ops = DB::table('operations')->where('target_type', 'task_group')->whereIn('target_id', $groupIds)->pluck('id');
            if ($ops->isNotEmpty()) {
                DB::table('rust_firewall_starts')->whereIn('operation_id', $ops)->delete();
                DB::table('operation_engine_steps')->whereIn('operation_id', $ops)->delete();
                DB::table('operation_idempotency_aliases')->whereIn('operation_id', $ops)->delete();
                DB::table('operations')->whereIn('id', $ops)->delete();
            }
            DB::table('tasks')->whereIn('parent_id', $groupIds)->delete();
            DB::table('tasks')->whereIn('id', $groupIds)->delete();
        }
        if (isset($fixture['project_id'])) {
            DB::table('projects')->where('id', $fixture['project_id'])->delete();
        }
        if (($fixture['peers'] ?? []) !== []) {
            DB::table('nodes')->whereIn('id', $fixture['peers'])->delete();
        }
    });
    if (! ($fixture['extension'] ?? true)) {
        app(TaskExtensionState::class)->disable();
    }

    return;
}

$slug = $argv[1];
$fixture = DB::transaction(static function () use ($slug): array {
    $extension = app(TaskExtensionState::class);
    $previous = $extension->enabled();
    $extension->enable();

    $project = Project::withoutEvents(static fn (): Project => Project::query()->create([
        'name' => 'PR Proof '.$slug,
        'slug' => 'pr-proof-'.$slug,
        'code' => 'PRX',
        'type' => 'laravel-app',
        'repository_url' => 'https://github.com/nckrtl/launch',
        'default_branch' => 'main',
        'merge_check' => 'Required checks',
        'source_access' => 'github_app',
        'review_and_merge' => true,
    ]));

    $allGroups = [];
    $legs = [];
    foreach (['php', 'rust'] as $leg) {
        $ready = Task::withoutEvents(static fn (): Task => Task::query()->create([
            'project_id' => $project->id,
            'title' => "PR ready {$slug} {$leg}",
            'brief' => 'PR ready admission fixture.',
            'status' => TaskGroupStatus::Running,
            'orchestration' => 'external',
            'mode' => 'manual',
            'pr_url' => 'https://github.com/nckrtl/launch/pull/43',
            'watched_pr_url' => 'https://github.com/nckrtl/launch/pull/43',
            'watched_pr_number' => 43,
        ]));
        $child = Task::withoutEvents(static fn (): Task => $ready->tasks()->create([
            'position' => 1,
            'title' => 'Subtask for level check',
            'brief' => 'Child slice.',
            'status' => TaskStatus::Todo,
            'deliverables' => [['id' => 'd1', 'type' => 'review', 'description' => 'Check']],
        ]));
        $merge = Task::withoutEvents(static fn (): Task => Task::query()->create([
            'project_id' => $project->id,
            'title' => "PR merge {$slug} {$leg}",
            'brief' => 'PR merge admission fixture.',
            'status' => TaskGroupStatus::Running,
            'orchestration' => 'external',
            'mode' => 'manual',
            'pr_url' => 'https://github.com/nckrtl/launch/pull/44',
            'watched_pr_url' => 'https://github.com/nckrtl/launch/pull/44',
            'watched_pr_number' => 44,
        ]));
        $copyPublished = Task::withoutEvents(static fn (): Task => Task::query()->create([
            'project_id' => $project->id,
            'title' => "PR copy no-merge {$slug} {$leg}",
            'brief' => 'Copy-published group refused before GitHub read.',
            'status' => TaskGroupStatus::Running,
            'orchestration' => 'external',
            'mode' => 'manual',
            'pr_url' => 'https://github.com/nckrtl/launch/pull/44',
            'watched_pr_url' => 'https://github.com/nckrtl/launch/pull/44',
            'watched_pr_number' => 44,
        ]));
        Operation::withoutEvents(static fn (): Operation => Operation::query()->create([
            'kind' => 'tasks.publish',
            'target_type' => 'task_group',
            'target_id' => $copyPublished->id,
            'node_id' => 1,
            'status' => 'succeeded',
            'attempts' => 1,
            'input' => ['workspace' => ['runtime' => ['project' => 'orbit-instances', 'name' => 'copy']], 'repository' => 'nckrtl/launch', 'branch' => 'task-'.$copyPublished->id],
            'result' => ['pull_request_number' => 999],
            'state' => [],
            'triggered_by' => 'gateway',
        ]));

        $allGroups = [...$allGroups, $ready->id, $merge->id, $copyPublished->id];
        $legs[$leg] = [
            'ready_group' => $ready->id,
            'child_task' => $child->id,
            'merge_group' => $merge->id,
            'copy_group' => $copyPublished->id,
        ];
    }

    $switchGroup = Task::withoutEvents(static fn (): Task => Task::query()->create([
        'project_id' => $project->id,
        'title' => "PR switchback {$slug}",
        'brief' => 'Outage and switchback fixture.',
        'status' => TaskGroupStatus::Running,
        'orchestration' => 'external',
        'mode' => 'manual',
        'pr_url' => 'https://github.com/nckrtl/launch/pull/43',
        'watched_pr_url' => 'https://github.com/nckrtl/launch/pull/43',
        'watched_pr_number' => 43,
    ]));
    $allGroups[] = $switchGroup->id;

    $ungranted = Node::withoutEvents(static fn (): Node => Node::query()->create([
        'name' => 'pr-ungranted-'.$slug,
        'status' => 'active',
        'platform' => 'linux',
        'wireguard_ip' => '10.45.0.217',
        'public_ssh_host' => '10.45.0.217',
        'user' => 'orbit',
    ]));

    return [
        'slug' => $slug,
        'extension' => $previous,
        'project_id' => $project->id,
        'legs' => $legs,
        'switchback_group' => $switchGroup->id,
        'ungranted_peer_ip' => '10.45.0.217',
        'unknown_peer_ip' => '10.45.0.218',
        'peers' => [$ungranted->id],
        'all_groups' => $allGroups,
    ];
});

echo json_encode($fixture, JSON_THROW_ON_ERROR);
