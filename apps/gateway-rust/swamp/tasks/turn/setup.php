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
        'name' => 'Turn Parity '.$slug,
        'slug' => 'tr-'.$slug,
        'code' => 'TRX',
        'type' => 'laravel-app',
        'repository_url' => 'https://github.com/hardimpactdev/orbit',
        'default_branch' => 'main',
        'nested_fleet' => false,
        'review_and_merge' => false,
        'source_access' => 'github_app',
        'task_check' => 'composer test',
    ]));

    $allGroups = [];
    $allInstances = [];
    $ipOctet = 180;
    $portNum = 3920;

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

    $makeImplNewGroup = static function (string $label) use ($project, $slug, &$allGroups, $makeCopy): array {
        $group = Task::withoutEvents(static fn (): Task => Task::query()->create([
            'project_id' => $project->id,
            'title' => "Turn impl {$slug} {$label}",
            'brief' => 'Implement feature cleanly.',
            'status' => TaskGroupStatus::Running,
            'orchestration' => 'external',
            'mode' => 'manual',
            'implementer_agent_provider' => 'claude',
            'implementer_agent_model' => 'claude-opus-5-5',
            'implementer_agent_effort' => 'medium',
        ]));
        $allGroups[] = $group->id;
        $makeCopy($group, "tri-{$label}-{$slug}");

        $subtask = Task::withoutEvents(static fn (): Task => Task::query()->create([
            'parent_id' => $group->id,
            'position' => 1,
            'title' => 'First subtask',
            'brief' => 'Write tests and implementation.',
            'status' => TaskStatus::Todo,
            'deliverables' => [
                ['id' => 'd1', 'type' => 'command', 'command' => 'composer test', 'directory' => '.', 'description' => 'Unit tests pass'],
            ],
        ]));

        return ['group' => $group->id, 'subtask' => $subtask->id];
    };

    $makeContinueGroup = static function (string $label) use ($project, $slug, &$allGroups, $makeCopy): array {
        $group = Task::withoutEvents(static fn (): Task => Task::query()->create([
            'project_id' => $project->id,
            'title' => "Turn cont {$slug} {$label}",
            'brief' => 'Continue implementer thread with answered question.',
            'status' => TaskGroupStatus::Running,
            'orchestration' => 'external',
            'mode' => 'manual',
            'implementer_agent_provider' => 'codex',
            'implementer_agent_model' => 'gpt-5.4',
            'implementer_agent_effort' => 'medium',
        ]));
        $allGroups[] = $group->id;
        $copy = $makeCopy($group, "trc-{$label}-{$slug}");

        $workRow = Task::withoutEvents(static fn (): Task => Task::query()->create([
            'parent_id' => $group->id,
            'position' => 1,
            'type' => 'work',
            'title' => 'Work row',
            'brief' => 'Continue implementer thread with answered question.',
            'status' => TaskStatus::Running,
        ]));
        DB::table('tasks')->where('id', $workRow->id)->update([
            'assistance_requested' => false,
            'pi_restart_resumes' => 0,
            'completion_attempt' => 1,
            'review_attempt' => 1,
            'communication_failures' => 0,
        ]);

        $thread = AgentThread::withoutEvents(static fn (): AgentThread => AgentThread::query()->create([
            'task_group_id' => $group->id,
            'task_id' => $workRow->id,
            'node_id' => 3,
            'role' => 'implementer',
            'driver' => 't3',
            'runtime_key' => 'instance:'.$copy->id,
            'provider_instance' => 'codexMedium',
            'model' => 'gpt-5.4',
            'effort' => 'medium',
            'external_id' => "cont-ext-{$label}-{$slug}",
            'external_id_admission' => 'confirmed',
            'state' => 'asking_for_input',
            'questions' => [[
                'header' => 'Scope',
                'question' => 'Keep public API unchanged?',
                'options' => [['label' => 'Yes', 'description' => 'Keep compatibility']],
                'run_id' => 'run-q-1',
                'request_id' => 'req-q-1',
            ]],
        ]));
        DB::table('tasks')->where('id', $workRow->id)->update([
            'implementer_agent_thread_id' => $thread->id,
        ]);

        return ['group' => $group->id, 'subtask' => $workRow->id, 'thread' => $thread->id];
    };

    $makeReviewerGroup = static function (string $label) use ($project, $slug, &$allGroups, $makeCopy): array {
        $group = Task::withoutEvents(static fn (): Task => Task::query()->create([
            'project_id' => $project->id,
            'title' => "Turn rev {$slug} {$label}",
            'brief' => 'Review checked candidate.',
            'status' => TaskGroupStatus::Running,
            'orchestration' => 'external',
            'mode' => 'manual',
            'reviewer_agent_provider' => 'claude',
            'reviewer_agent_model' => 'claude-opus-5-5',
            'reviewer_agent_effort' => 'high',
        ]));
        $allGroups[] = $group->id;
        $makeCopy($group, "trr-{$label}-{$slug}");

        $subtask = Task::withoutEvents(static fn (): Task => Task::query()->create([
            'parent_id' => $group->id,
            'position' => 1,
            'title' => 'Reviewed subtask',
            'brief' => 'Review deliverable d2.',
            'status' => TaskStatus::Running,
            'deliverables' => [
                ['id' => 'd2', 'type' => 'command', 'command' => 'composer test', 'directory' => '.', 'description' => 'Deliverable passes'],
            ],
        ]));

        $commit = str_repeat('c', 40);
        $tree = str_repeat('d', 40);
        $check = TaskCheck::withoutEvents(static fn (): TaskCheck => TaskCheck::query()->create([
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
                'check_id' => $check->id,
                'base' => str_repeat('1', 40),
                'command' => 'composer test',
            ],
            'result' => [
                'outcome' => 'passed',
                'check_id' => $check->id,
                'commit' => $commit,
                'head' => $commit,
                'tree' => $tree,
                'deliverables' => [['id' => 'd2', 'outcome' => 'passed']],
                'ci' => null,
            ],
            'called_by' => 'gateway',
            'request_id' => "tr-chk-{$label}-{$slug}",
        ]));

        Operation::withoutEvents(static fn (): Operation => Operation::query()->create([
            'kind' => OperationKinds::TasksCopyTurn,
            'target_type' => OperationKinds::TaskGroupTarget,
            'target_id' => $group->id,
            'node_id' => 3,
            'status' => OperationStatus::Succeeded,
            'input' => [
                'subtask' => $subtask->id,
                'role' => 'implementer',
            ],
            'result' => [
                'state' => 'done',
                'ended' => true,
                'reply' => 'Implemented d2 cleanly and ran composer test.',
            ],
            'called_by' => 'gateway',
            'request_id' => "tr-impl-{$label}-{$slug}",
        ]));

        return ['group' => $group->id, 'subtask' => $subtask->id, 'check' => $check->id];
    };

    $legs = [];
    foreach (['php', 'rust'] as $leg) {
        $noCopyGroup = Task::withoutEvents(static fn (): Task => Task::query()->create([
            'project_id' => $project->id,
            'title' => "No copy {$slug} {$leg}",
            'brief' => 'No copy VM refusal.',
            'status' => TaskGroupStatus::Running,
            'orchestration' => 'external',
            'mode' => 'manual',
        ]));
        $allGroups[] = $noCopyGroup->id;
        $noCopySub = Task::withoutEvents(static fn (): Task => Task::query()->create([
            'parent_id' => $noCopyGroup->id,
            'position' => 1,
            'title' => 'No copy child',
            'brief' => 'Should fail with vm_runtime_removed.',
            'status' => TaskStatus::Todo,
        ]));

        $noWorkParent = Task::withoutEvents(static fn (): Task => Task::query()->create([
            'project_id' => $project->id,
            'title' => "No work {$slug} {$leg}",
            'brief' => 'Parent without work row.',
            'status' => TaskGroupStatus::Running,
            'orchestration' => 'external',
            'mode' => 'manual',
        ]));
        $allGroups[] = $noWorkParent->id;

        $legs[$leg] = [
            'impl_new' => $makeImplNewGroup($leg),
            'cont' => $makeContinueGroup($leg),
            'rev' => $makeReviewerGroup($leg),
            'no_copy_subtask' => $noCopySub->id,
            'no_work_parent' => $noWorkParent->id,
        ];
    }

    $switchback = $makeImplNewGroup('switch');

    $ungranted = Node::withoutEvents(static fn (): Node => Node::query()->create([
        'name' => 'tr-ungranted-'.$slug,
        'status' => 'active',
        'platform' => 'linux',
        'wireguard_ip' => '10.45.0.223',
        'public_ssh_host' => '10.45.0.223',
        'user' => 'orbit',
    ]));

    return [
        'slug' => $slug,
        'extension' => $previous,
        'project_id' => $project->id,
        'all_groups' => $allGroups,
        'all_instances' => $allInstances,
        'peers' => [$ungranted->id],
        'ungranted_peer_ip' => '10.45.0.223',
        'unknown_peer_ip' => '10.45.0.224',
        'legs' => $legs,
        'switchback' => $switchback,
    ];
});

echo json_encode($fixture, JSON_THROW_ON_ERROR);
