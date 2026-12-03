<?php

declare(strict_types=1);

use App\Domain\Instances\InstanceState;
use App\Domain\Shared\LifecycleStatus;
use App\Domain\Tasks\TaskExtensionState;
use App\Domain\Tasks\TaskGroupStatus;
use App\Domain\Tasks\TaskStatus;
use App\Models\DatabaseConnection;
use App\Models\DatabaseServer;
use App\Models\Instance;
use App\Models\InstanceRuntime;
use App\Models\Node;
use App\Models\Process;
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
        $routeIds = $fixture['route_ids'] ?? [];
        $operations = DB::table('operations')
            ->where(static function ($query) use ($groupIds, $instanceIds, $routeIds): void {
                if ($groupIds !== []) {
                    $query->orWhere(static fn ($q) => $q->where('target_type', 'task_group')->whereIn('target_id', $groupIds));
                }
                if ($instanceIds !== []) {
                    $query->orWhere(static fn ($q) => $q->where('target_type', 'instance')->whereIn('target_id', $instanceIds));
                }
                if ($routeIds !== []) {
                    $query->orWhere(static fn ($q) => $q->where('target_type', 'route')->whereIn('target_id', $routeIds));
                }
            })
            ->pluck('id');
        if ($operations->isNotEmpty()) {
            DB::table('rust_firewall_starts')->whereIn('operation_id', $operations)->delete();
            DB::table('route_withdrawal_holds')->whereIn('operation_id', $operations)->delete();
            DB::table('route_publication_holds')->whereIn('operation_id', $operations)->delete();
            DB::table('operation_engine_steps')->whereIn('operation_id', $operations)->delete();
            DB::table('operation_idempotency_aliases')->whereIn('operation_id', $operations)->delete();
            DB::table('operations')->whereIn('id', $operations)->delete();
        }
        if ($instanceIds !== []) {
            DB::table('database_execution_intents')->where('target_type', 'instance')->whereIn('target_id', $instanceIds)->delete();
            DB::table('database_connection_targets')->whereIn('instance_id', $instanceIds)->delete();
            DB::table('database_connections')->whereIn('owner_instance_id', $instanceIds)->delete();
            DB::table('instance_runtimes')->whereIn('instance_id', $instanceIds)->delete();
            DB::table('instances')->whereIn('id', $instanceIds)->delete();
            DB::table('route_targets')->whereIn('instance_id', $instanceIds)->delete();
        }
        if ($routeIds !== []) {
            DB::table('route_targets')->whereIn('route_id', $routeIds)->delete();
            DB::table('routes')->whereIn('id', $routeIds)->delete();
        }
        if ($groupIds !== []) {
            $childIds = DB::table('tasks')->whereIn('parent_id', $groupIds)->pluck('id')->all();
            if ($childIds !== []) {
                DB::table('task_checks')->whereIn('task_id', $childIds)->delete();
            }
            DB::table('tasks')->whereIn('id', $groupIds)->update(['taskable_type' => null, 'taskable_id' => null]);
            DB::table('task_questions')->whereIn('task_id', $groupIds)->delete();
            DB::table('task_comments')->whereIn('task_group_id', $groupIds)->delete();
            DB::table('tasks')->whereIn('parent_id', $groupIds)->delete();
            DB::table('tasks')->whereIn('id', $groupIds)->delete();
        }
        if (isset($fixture['db_server_id'])) {
            DB::table('database_connections')->where('database_server_id', $fixture['db_server_id'])->delete();
            DB::table('database_servers')->where('id', $fixture['db_server_id'])->delete();
        }
        if (isset($fixture['db_process_id'])) {
            DB::table('processes')->where('id', $fixture['db_process_id'])->delete();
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
$password = trim(stream_get_contents(STDIN));

$fixture = DB::transaction(static function () use ($slug, $password): array {
    $node = Node::query()->findOrFail(3);
    $project = 2; // webtest
    $seedCommit = 'f32d7019cbd0ab0c378b3154c551d0c60c553ebc';

    $extension = app(TaskExtensionState::class);
    $previous = $extension->enabled();
    $extension->enable();

    $process = Process::withoutEvents(static fn (): Process => Process::query()->create([
        'name' => 'pg-cmp-'.$slug,
        'owner_type' => $node->getMorphClass(),
        'owner_id' => $node->id,
        'runtime' => 'docker',
        'runtime_config' => ['image' => 'postgres:18'],
        'desired_state' => 'running',
        'status' => 'active',
    ]));

    $dbServer = DatabaseServer::withoutEvents(static fn (): DatabaseServer => DatabaseServer::query()->create([
        'slug' => $slug.'-cmp-pg',
        'driver' => 'pgsql',
        'node_id' => $node->id,
        'process_id' => $process->id,
        'tag' => '18',
        'port' => 5432,
        'default_open' => false,
        'root_password' => $password,
        'status' => LifecycleStatus::Active,
    ]));

    $allGroups = [];
    $allInstances = [];
    $legs = [];
    $ips = ['php' => '10.253.1.221', 'rust' => '10.253.1.222'];

    foreach (['php', 'rust'] as $leg) {
        // 1. Todo group + child subtask (for status refusal and wrong-level refusal).
        $todoGroup = Task::withoutEvents(static fn (): Task => Task::query()->create([
            'project_id' => $project,
            'title' => "Complete todo {$slug} {$leg}",
            'brief' => 'Todo group for refusal checks.',
            'status' => TaskGroupStatus::Todo,
            'orchestration' => 'external',
            'mode' => 'manual',
        ]));
        $allGroups[] = $todoGroup->id;
        $childTask = Task::withoutEvents(static fn (): Task => $todoGroup->tasks()->create([
            'position' => 1,
            'title' => 'Subtask for level check',
            'brief' => 'Child slice.',
            'status' => TaskStatus::Todo,
            'deliverables' => [['id' => 'd1', 'type' => 'review', 'description' => 'Check 1']],
        ]));

        // 2. Settling group without a copy, with open work + running check + removal_failure assistance.
        $emptyGroup = Task::withoutEvents(static fn (): Task => Task::query()->create([
            'project_id' => $project,
            'title' => "Complete empty {$slug} {$leg}",
            'brief' => 'No-copy settling fixture.',
            'status' => TaskGroupStatus::Settling,
            'orchestration' => 'external',
            'mode' => 'manual',
        ]));
        DB::table('tasks')->where('id', $emptyGroup->id)->update([
            'assistance_requested' => true,
            'assistance_kind' => 'removal_failure',
            'assistance_reason' => 'Workspace removal failed: earlier attempt',
        ]);
        $allGroups[] = $emptyGroup->id;
        $workTask = Task::withoutEvents(static fn (): Task => $emptyGroup->tasks()->create([
            'position' => 1,
            'title' => 'Work item',
            'brief' => 'No-subtask work row.',
            'status' => TaskStatus::Running,
            'type' => 'work',
            'deliverables' => [['id' => 'w1', 'type' => 'review', 'description' => 'Work check']],
        ]));
        TaskCheck::withoutEvents(static fn (): TaskCheck => TaskCheck::query()->create([
            'task_id' => $workTask->id,
            'kind' => 'handoff',
            'status' => 'running',
            'pid' => 0,
            'process_started' => '',
            'head_before' => $seedCommit,
            'tree_before' => $seedCommit,
            'started_at' => now()->subMinute(),
        ]));

        $completed = Task::withoutEvents(static fn (): Task => Task::query()->create([
            'project_id' => $project,
            'title' => "Complete retry {$slug} {$leg}",
            'brief' => 'Already completed with no copy or removal failure.',
            'status' => TaskGroupStatus::Completed,
            'settled_at' => now()->subMinute(),
            'orchestration' => 'external',
            'mode' => 'manual',
            'review_mode' => 'manual',
        ]));
        $allGroups[] = $completed->id;

        // 3. Settling group with a live copy, published Route, and managed PostgreSQL database.
        $liveGroup = Task::withoutEvents(static fn (): Task => Task::query()->create([
            'project_id' => $project,
            'title' => "Complete live {$slug} {$leg}",
            'brief' => 'Live copy complete fixture.',
            'status' => TaskGroupStatus::Settling,
            'orchestration' => 'external',
            'mode' => 'manual',
        ]));
        $allGroups[] = $liveGroup->id;
        $copy = Instance::withoutEvents(static fn (): Instance => Instance::query()->create([
            'project_id' => $project,
            'node_id' => $node->id,
            'name' => 'task-cmp-'.$liveGroup->id,
            'checkout_path' => "/var/lib/incus/storage-pools/orbit-instances/containers/orbit-instances_cmp-{$leg}-{$slug}/rootfs/srv/workspace",
            'branch' => '13.x',
            'starting_commit' => $seedCommit,
            'status' => InstanceState::Active,
            'php_version' => '8.5',
            'source_layout' => 'checkout',
            'task_workspace_owner_id' => $liveGroup->id,
        ]));
        $cname = 'instance-'.$copy->id;
        $copy->updateQuietly([
            'checkout_path' => "/var/lib/incus/storage-pools/orbit-instances/containers/orbit-instances_{$cname}/rootfs/srv/workspace",
        ]);
        $allInstances[] = $copy->id;
        InstanceRuntime::withoutEvents(static fn (): InstanceRuntime => InstanceRuntime::query()->create([
            'instance_id' => $copy->id,
            'node_id' => $node->id,
            'incus_project' => 'orbit-instances',
            'container_name' => $cname,
            'bridge_address' => $ips[$leg],
            'runtime_version' => 'aac700e50d8e',
            'agent_version' => 'ad9752f02fc3',
            'power_state' => 'running',
            'clone_source_instance_id' => 2,
        ]));
        $liveGroup->updateQuietly(['taskable_type' => $copy->getMorphClass(), 'taskable_id' => $copy->id]);

        $dbName = 'tcmp_'.$leg.'_'.$copy->id;
        $dbUser = 'tcmpu_'.$leg.'_'.$copy->id;
        DatabaseConnection::withoutEvents(static fn (): DatabaseConnection => DatabaseConnection::query()->create([
            'slug' => $slug.'-cmp-'.$leg.'-db',
            'driver' => 'pgsql',
            'database_server_id' => $dbServer->id,
            'owner_instance_id' => $copy->id,
            'node_id' => $node->id,
            'host' => $node->wireguard_ip,
            'port' => 5432,
            'database' => $dbName,
            'username' => $dbUser,
        ]));

        $legs[$leg] = [
            'completed_group' => $completed->id,
            'todo_group' => $todoGroup->id,
            'child_task' => $childTask->id,
            'empty_group' => $emptyGroup->id,
            'work_task' => $workTask->id,
            'live_group' => $liveGroup->id,
            'live_instance' => $copy->id,
            'live_container' => $cname,
            'live_ip' => $ips[$leg],
            'live_domain' => "cmp-{$leg}-{$slug}.nested-dev",
            'db_name' => $dbName,
            'db_user' => $dbUser,
        ];
    }

    // Outage & switchback group (settling, no copy)
    $switchGroup = Task::withoutEvents(static fn (): Task => Task::query()->create([
        'project_id' => $project,
        'title' => "Complete switchback {$slug}",
        'brief' => 'Outage and switchback fixture.',
        'status' => TaskGroupStatus::Settling,
        'orchestration' => 'external',
        'mode' => 'manual',
    ]));
    $allGroups[] = $switchGroup->id;

    $ungranted = Node::withoutEvents(static fn (): Node => Node::query()->create([
        'name' => 'cmp-ungranted-'.$slug,
        'status' => 'active',
        'platform' => 'linux',
        'wireguard_ip' => '10.45.0.215',
        'public_ssh_host' => '10.45.0.215',
        'user' => 'orbit',
    ]));

    return [
        'slug' => $slug,
        'extension' => $previous,
        'db_process_id' => $process->id,
        'db_process_name' => $process->name,
        'db_container' => "orbit-process-{$process->id}-{$process->name}",
        'db_server_id' => $dbServer->id,
        'db_password' => $password,
        'legs' => $legs,
        'switchback_group' => $switchGroup->id,
        'ungranted_peer_ip' => '10.45.0.215',
        'unknown_peer_ip' => '10.45.0.216',
        'peers' => [$ungranted->id],
        'all_groups' => $allGroups,
        'all_instances' => $allInstances,
        'route_ids' => [],
    ];
});

echo json_encode($fixture, JSON_THROW_ON_ERROR);
