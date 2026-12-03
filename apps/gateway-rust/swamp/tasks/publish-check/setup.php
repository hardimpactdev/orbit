<?php

declare(strict_types=1);

use App\Domain\Instances\InstanceState;
use App\Domain\Operations\OperationKinds;
use App\Domain\Operations\OperationStatus;
use App\Domain\Tasks\TaskExtensionState;
use App\Domain\Tasks\TaskGroupStatus;
use App\Domain\Tasks\TaskStatus;
use App\Models\AgentThread;
use App\Models\Instance;
use App\Models\InstanceRuntime;
use App\Models\Node;
use App\Models\Operation;
use App\Models\Project;
use App\Models\Task;
use App\Models\TaskCheck;
use Illuminate\Contracts\Console\Kernel;
use Illuminate\Support\Facades\DB;

require 'vendor/autoload.php';
$app = require 'bootstrap/app.php';
$app->make(Kernel::class)->bootstrap();

if ($argv[1] === 'cleanup') {
    $fixture = json_decode(stream_get_contents(STDIN), true, flags: JSON_THROW_ON_ERROR);
    DB::transaction(static function () use ($fixture): void {
        $groupIds = $fixture['all_groups'] ?? [];
        $instanceIds = $fixture['all_instances'] ?? [];
        if ($groupIds !== []) {
            $subtaskIds = DB::table('tasks')->whereIn('parent_id', $groupIds)->pluck('id')->all();
            $allTaskIds = array_values(array_unique([...$groupIds, ...$subtaskIds]));
            $ops = DB::table('operations')->where('target_type', 'task_group')->whereIn('target_id', $groupIds)->pluck('id');
            if ($ops->isNotEmpty()) {
                DB::table('rust_firewall_starts')->whereIn('operation_id', $ops)->delete();
                DB::table('operation_engine_steps')->whereIn('operation_id', $ops)->delete();
                DB::table('operation_idempotency_aliases')->whereIn('operation_id', $ops)->delete();
                DB::table('operations')->whereIn('id', $ops)->delete();
            }
            DB::table('task_checks')->whereIn('task_id', $allTaskIds)->delete();
            DB::table('tasks')->whereIn('id', $groupIds)->update([
                'taskable_type' => null,
                'taskable_id' => null,
                'reviewer_agent_thread_id' => null,
                'implementer_agent_thread_id' => null,
            ]);
            DB::table('tasks')->whereIn('parent_id', $groupIds)->update([
                'implementer_agent_thread_id' => null,
            ]);
            DB::table('agent_threads')->whereIn('task_group_id', $groupIds)->delete();
            DB::table('tasks')->whereIn('parent_id', $groupIds)->delete();
            DB::table('tasks')->whereIn('id', $groupIds)->delete();
        }
        if ($instanceIds !== []) {
            DB::table('instance_runtimes')->whereIn('instance_id', $instanceIds)->delete();
            DB::table('instances')->whereIn('id', $instanceIds)->delete();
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

    $node = Node::query()->findOrFail(3);
    $project = Project::withoutEvents(static fn (): Project => Project::query()->create([
        'name' => 'Publish Check '.$slug,
        'slug' => 'pc-'.$slug,
        'code' => 'PCX',
        'type' => 'laravel-app',
        'repository_url' => 'https://github.com/hardimpactdev/orbit',
        'default_branch' => 'main',
        'review_and_merge' => false,
        'source_access' => 'github_app',
        'task_check' => 'composer test',
    ]));

    $allGroups = [];
    $allInstances = [];
    $ipOctet = 210;
    $portNum = 3950;

    $makeCopy = static function (Task $group, string $name) use ($project, $node, &$allInstances, &$ipOctet, &$portNum): Instance {
        $ipOctet++;
        $portNum++;
        $copy = Instance::withoutEvents(static fn (): Instance => Instance::query()->create([
            'project_id' => $project->id,
            'node_id' => $node->id,
            'name' => $name,
            'status' => InstanceState::Active,
            'checkout_path' => '/srv/'.$name,
            'branch' => 'task-'.$group->id,
            'starting_commit' => str_repeat('1', 40),
            'task_workspace_owner_id' => $group->id,
        ]));
        InstanceRuntime::withoutEvents(static fn (): InstanceRuntime => InstanceRuntime::query()->create([
            'instance_id' => $copy->id,
            'node_id' => $node->id,
            'incus_project' => 'orbit-instances-nested',
            'container_name' => 'instance-'.$copy->id,
            'bridge_address' => '10.253.1.'.$ipOctet,
            'runtime_version' => 'aac700e50d8e',
            'agent_version' => 'ad9752f02fc3',
            'power_state' => 'running',
            't3_port' => $portNum,
            'container_server' => 'conn',
            'idmap_size' => 101_000_000,
        ]));
        DB::table('tasks')->where('id', $group->id)->update([
            'taskable_type' => Instance::class,
            'taskable_id' => $copy->id,
        ]);
        $allInstances[] = $copy->id;

        return $copy;
    };

    $makePublishGroup = static function (string $label) use ($project, $slug, &$allGroups, $makeCopy): array {
        $group = Task::withoutEvents(static fn (): Task => Task::query()->create([
            'project_id' => $project->id,
            'title' => "Publish {$slug} {$label}",
            'brief' => 'Publish admission fixture.',
            'status' => TaskGroupStatus::Running,
            'orchestration' => 'external',
            'mode' => 'manual',
            'issue_number' => 42,
        ]));
        $allGroups[] = $group->id;
        $copy = $makeCopy($group, "pcp-{$label}-{$slug}");

        $subtask = Task::withoutEvents(static fn (): Task => Task::query()->create([
            'project_id' => $project->id,
            'parent_id' => $group->id,
            'position' => 1,
            'title' => 'Completed subtask',
            'brief' => 'Subtask brief.',
            'status' => TaskStatus::Completed,
        ]));

        $failedCheck = TaskCheck::withoutEvents(static fn (): TaskCheck => TaskCheck::query()->create([
            'task_id' => $subtask->id,
            'kind' => 'handoff',
            'status' => 'failed',
            'pid' => 0,
            'process_started' => '',
            'head_before' => str_repeat('1', 40),
            'tree_before' => str_repeat('1', 40),
            'started_at' => now(),
            'commit_sha' => str_repeat('2', 40),
            'head_after' => str_repeat('2', 40),
            'tree_after' => str_repeat('3', 40),
        ]));

        $commit = str_repeat('a', 40);
        $tree = str_repeat('b', 40);
        $thread = AgentThread::withoutEvents(static fn (): AgentThread => AgentThread::query()->create([
            'task_group_id' => $group->id,
            'role' => 'reviewer',
            'driver' => 't3',
            'runtime_key' => 'instance-'.$copy->id,
            'provider_instance' => 'codexHigh',
            'model' => 'gpt-5.4',
            'effort' => 'high',
            'external_id' => "rev-{$label}-{$slug}",
            'state' => 'done',
        ]));
        DB::table('tasks')->where('id', $group->id)->update([
            'reviewer_agent_thread_id' => $thread->id,
        ]);

        $doneCheck = TaskCheck::withoutEvents(static fn (): TaskCheck => TaskCheck::query()->create([
            'task_id' => $subtask->id,
            'kind' => 'handoff',
            'status' => 'passed',
            'pid' => 0,
            'process_started' => '',
            'head_before' => str_repeat('1', 40),
            'tree_before' => str_repeat('1', 40),
            'started_at' => now(),
            'commit_sha' => $commit,
            'head_after' => $commit,
            'tree_after' => $tree,
        ]));

        Operation::withoutEvents(static fn (): Operation => Operation::query()->create([
            'kind' => OperationKinds::TasksCheck,
            'target_type' => OperationKinds::TaskGroupTarget,
            'target_id' => $group->id,
            'node_id' => 3,
            'status' => OperationStatus::Succeeded,
            'input' => [
                'subtask' => $subtask->id,
                'phase' => 'handoff',
                'check_id' => $doneCheck->id,
                'base' => str_repeat('1', 40),
                'command' => 'composer test',
            ],
            'result' => [
                'outcome' => 'passed',
                'check_id' => $doneCheck->id,
                'commit' => $commit,
                'head' => $commit,
                'tree' => $tree,
                'ci' => null,
            ],
            'called_by' => 'gateway',
            'request_id' => "chk-op-{$label}-{$slug}",
        ]));

        $reviewTurn = Operation::withoutEvents(static fn (): Operation => Operation::query()->create([
            'kind' => OperationKinds::TasksCopyTurn,
            'target_type' => OperationKinds::TaskGroupTarget,
            'target_id' => $group->id,
            'node_id' => 3,
            'status' => OperationStatus::Succeeded,
            'input' => [
                'role' => 'reviewer',
                'subtask' => $subtask->id,
                'check' => $doneCheck->id,
                'candidate' => $commit,
                'thread_id' => $thread->id,
            ],
            'result' => [
                'agent_id' => $thread->id,
                'state' => 'done',
                'ended' => true,
            ],
            'called_by' => 'gateway',
            'request_id' => "rev-turn-{$label}-{$slug}",
        ]));

        DB::table('task_checks')->where('id', $doneCheck->id)->update([
            'pr_title' => 'Ship publish parity',
            'pr_body' => 'Summary of the reviewed commit.',
            'pr_text_operation_id' => $reviewTurn->id,
        ]);

        return [
            'group' => $group->id,
            'subtask' => $subtask->id,
            'done_check' => $doneCheck->id,
            'failed_check' => $failedCheck->id,
        ];
    };

    $makeCheckBaselineGroup = static function (string $label) use ($project, $slug, &$allGroups, $makeCopy): array {
        $group = Task::withoutEvents(static fn (): Task => Task::query()->create([
            'project_id' => $project->id,
            'title' => "Check baseline {$slug} {$label}",
            'brief' => 'Check baseline fixture.',
            'status' => TaskGroupStatus::Running,
            'orchestration' => 'external',
            'mode' => 'manual',
        ]));
        $allGroups[] = $group->id;
        $makeCopy($group, "pcb-{$label}-{$slug}");

        $subtask = Task::withoutEvents(static fn (): Task => Task::query()->create([
            'project_id' => $project->id,
            'parent_id' => $group->id,
            'position' => 1,
            'title' => 'Baseline subtask',
            'brief' => 'Run baseline check.',
            'status' => TaskStatus::Todo,
            'deliverables' => [['id' => 'd1', 'type' => 'command', 'command' => 'composer test']],
            'subtask_start_commit' => str_repeat('1', 40),
        ]));

        return ['group' => $group->id, 'subtask' => $subtask->id];
    };

    $makeCheckHandoffGroup = static function (string $label) use ($project, $slug, &$allGroups, $makeCopy): array {
        $group = Task::withoutEvents(static fn (): Task => Task::query()->create([
            'project_id' => $project->id,
            'title' => "Check handoff {$slug} {$label}",
            'brief' => 'Check handoff fixture.',
            'status' => TaskGroupStatus::Running,
            'orchestration' => 'external',
            'mode' => 'manual',
        ]));
        $allGroups[] = $group->id;
        $copy = $makeCopy($group, "pch-{$label}-{$slug}");

        $implThread = AgentThread::withoutEvents(static fn (): AgentThread => AgentThread::query()->create([
            'task_group_id' => $group->id,
            'role' => 'implementer',
            'driver' => 't3',
            'runtime_key' => 'instance-'.$copy->id,
            'provider_instance' => 'codexMedium',
            'model' => 'gpt-5.4',
            'effort' => 'medium',
            'external_id' => "impl-{$label}-{$slug}",
            'state' => 'done',
        ]));

        $workRow = Task::withoutEvents(static fn (): Task => Task::query()->create([
            'project_id' => $project->id,
            'parent_id' => $group->id,
            'position' => 1,
            'type' => 'work',
            'title' => 'Parent work row',
            'brief' => 'Run handoff check through parent ID.',
            'status' => TaskStatus::Running,
            'deliverables' => [['id' => 'd2', 'type' => 'command', 'command' => 'composer test']],
            'subtask_start_commit' => str_repeat('1', 40),
            'implementer_agent_thread_id' => $implThread->id,
        ]));

        return ['group' => $group->id, 'subtask' => $workRow->id];
    };

    $legs = [];
    foreach (['php', 'rust'] as $leg) {
        $noWorkParent = Task::withoutEvents(static fn (): Task => Task::query()->create([
            'project_id' => $project->id,
            'title' => "No work parent {$slug} {$leg}",
            'brief' => 'Parent without work row.',
            'status' => TaskGroupStatus::Running,
            'orchestration' => 'external',
            'mode' => 'manual',
        ]));
        $allGroups[] = $noWorkParent->id;
        $legs[$leg] = [
            'publish' => $makePublishGroup($leg),
            'baseline' => $makeCheckBaselineGroup($leg),
            'handoff' => $makeCheckHandoffGroup($leg),
            'no_work_parent' => $noWorkParent->id,
        ];
    }

    $switchbackPublish = $makePublishGroup('switch');
    $switchbackCheck = $makeCheckBaselineGroup('switch');

    $ungranted = Node::withoutEvents(static fn (): Node => Node::query()->create([
        'name' => 'pc-ungranted-'.$slug,
        'status' => 'active',
        'platform' => 'linux',
        'wireguard_ip' => '10.45.0.221',
        'public_ssh_host' => '10.45.0.221',
        'user' => 'orbit',
    ]));

    return [
        'slug' => $slug,
        'extension' => $previous,
        'project_id' => $project->id,
        'all_groups' => $allGroups,
        'all_instances' => $allInstances,
        'peers' => [$ungranted->id],
        'ungranted_peer_ip' => '10.45.0.221',
        'unknown_peer_ip' => '10.45.0.222',
        'legs' => $legs,
        'switchback' => [
            'publish' => $switchbackPublish,
            'check' => $switchbackCheck,
        ],
    ];
});

echo json_encode($fixture, JSON_THROW_ON_ERROR);
