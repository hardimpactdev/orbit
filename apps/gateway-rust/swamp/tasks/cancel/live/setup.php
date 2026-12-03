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
use App\Models\Operation;
use App\Models\Process;
use App\Models\Task;
use Illuminate\Contracts\Console\Kernel;
use Illuminate\Support\Facades\DB;
use Illuminate\Support\Str;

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

if ($argv[1] === 'attach-route-ids') {
    // No DB write; helper unused.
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
        'name' => 'pg-'.$slug,
        'owner_type' => $node->getMorphClass(),
        'owner_id' => $node->id,
        'runtime' => 'docker',
        'runtime_config' => ['image' => 'postgres:18'],
        'desired_state' => 'running',
        'status' => 'active',
    ]));

    $dbServer = DatabaseServer::withoutEvents(static fn (): DatabaseServer => DatabaseServer::query()->create([
        'slug' => $slug.'-pg',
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
    $ips = ['php' => '10.253.1.241', 'rust' => '10.253.1.242'];

    foreach (['php', 'rust'] as $leg) {
        // 1. Subtask cancel group: two subtasks so we can test queued & running PHP/Rust ops + HTTP & MCP
        $subGroup = Task::withoutEvents(static fn (): Task => Task::query()->create([
            'project_id' => $project, 'title' => "Cancel subtask {$slug} {$leg}", 'brief' => 'Subtask cancel fixture.',
            'status' => TaskGroupStatus::Running, 'orchestration' => 'external',
        ]));
        $allGroups[] = $subGroup->id;
        $subQueuedPhp = Task::withoutEvents(static fn (): Task => $subGroup->tasks()->create([
            'position' => 1, 'title' => 'Subtask queued php', 'brief' => 'Slice 1',
            'status' => TaskStatus::Running,
            'deliverables' => [['id' => 'd1', 'type' => 'review', 'description' => 'Check 1']],
        ]));
        $subQueuedRust = Task::withoutEvents(static fn (): Task => $subGroup->tasks()->create([
            'position' => 2, 'title' => 'Subtask queued rust', 'brief' => 'Slice 2',
            'status' => TaskStatus::Running,
            'deliverables' => [['id' => 'd2', 'type' => 'review', 'description' => 'Check 2']],
        ]));
        $subOpPhp = Operation::withoutEvents(static fn (): Operation => Operation::query()->create([
            'kind' => 'tasks.check', 'target_type' => 'task_group', 'target_id' => $subGroup->id,
            'node_id' => 1, 'status' => 'queued', 'attempts' => 0,
            'input' => ['subtask' => $subQueuedPhp->id, 'phase' => 'baseline'],
            'state' => [], 'triggered_by' => 'gateway',
        ]));
        $nowMs = (int) (microtime(true) * 1000);
        $deadlineMs = $nowMs + 600_000;
        $subOpRust = Operation::withoutEvents(static fn (): Operation => Operation::query()->create([
            'kind' => 'tasks.pr_ready', 'target_type' => 'task_group', 'target_id' => $subGroup->id,
            'node_id' => 1, 'status' => 'queued', 'attempts' => 0,
            'lock_key' => 'task_group:'.$subGroup->id,
            'input' => [
                'group_id' => $subGroup->id, 'subtask' => $subQueuedRust->id,
                'repository' => 'hardimpactdev/orbit', 'pr_number' => 3,
                'head_sha' => str_repeat('a', 40), 'mode' => 'automatic',
            ],
            'state' => [], 'triggered_by' => 'gateway',
        ]));
        $subOpRust->updateQuietly([
            'state' => [
                'swamp_run_id' => 'engine-'.$subOpRust->id,
                'engine' => [
                    'owner' => 'rust', 'local_plan' => 'tasks.pr_ready.r1',
                    'start_pending' => true, 'base_ref' => 'main',
                    'budget_seconds' => 600, 'deadline_ms' => $deadlineMs,
                ],
            ],
        ]);

        // 2. Group without a copy: exercises queued PHP op, queued Rust op, running PHP op, running Rust op
        $emptyGroup = Task::withoutEvents(static fn (): Task => Task::query()->create([
            'project_id' => $project, 'title' => "Cancel empty {$slug} {$leg}", 'brief' => 'No-copy cancel fixture.',
            'status' => TaskGroupStatus::Todo, 'orchestration' => 'external',
        ]));
        $allGroups[] = $emptyGroup->id;
        $emptyChild = Task::withoutEvents(static fn (): Task => $emptyGroup->tasks()->create([
            'position' => 1, 'title' => 'Empty child', 'brief' => 'Slice', 'status' => TaskStatus::Running,
        ]));
        // Also create separate groups to test running PHP-owned and running Rust-owned ops without blocking the empty settle
        $busyPhpGroup = Task::withoutEvents(static fn (): Task => Task::query()->create([
            'project_id' => $project, 'title' => "Cancel busy php {$slug} {$leg}", 'brief' => 'Running PHP op fixture.',
            'status' => TaskGroupStatus::Running, 'orchestration' => 'external',
        ]));
        $allGroups[] = $busyPhpGroup->id;
        $busyPhpOp = Operation::withoutEvents(static fn (): Operation => Operation::query()->create([
            'kind' => 'tasks.sync', 'target_type' => 'task_group', 'target_id' => $busyPhpGroup->id,
            'node_id' => 3, 'status' => 'running', 'attempts' => 1,
            'input' => ['group_id' => $busyPhpGroup->id],
            'state' => ['swamp_start' => ['workflow' => 'operation-task-sync-copy'], 'swamp_run_id' => (string) Str::uuid()],
            'triggered_by' => 'gateway', 'started_at' => now(),
        ]));

        $busyRustGroup = Task::withoutEvents(static fn (): Task => Task::query()->create([
            'project_id' => $project, 'title' => "Cancel busy rust {$slug} {$leg}", 'brief' => 'Running Rust op fixture.',
            'status' => TaskGroupStatus::Running, 'orchestration' => 'external',
        ]));
        $allGroups[] = $busyRustGroup->id;
        $busyRustInstance = 900_000 + $busyRustGroup->id;
        $busyRustOp = Operation::withoutEvents(static fn (): Operation => Operation::query()->create([
            'kind' => 'tasks.sync', 'target_type' => 'task_group', 'target_id' => $busyRustGroup->id,
            'node_id' => 3, 'status' => 'running', 'attempts' => 1,
            'lock_key' => 'instance:'.$busyRustInstance,
            'input' => ['group_id' => $busyRustGroup->id, 'instance_id' => $busyRustInstance],
            'state' => [], 'triggered_by' => 'gateway', 'started_at' => now(),
        ]));
        $busyRustOp->updateQuietly([
            'state' => [
                'swamp_run_id' => 'engine-'.$busyRustOp->id,
                'engine' => [
                    'owner' => 'rust', 'plan' => 'tasks.sync.signed-v1',
                    'deadline_ms' => $deadlineMs,
                ],
            ],
        ]);
        DB::table('operation_engine_steps')->insert([
            'operation_id' => $busyRustOp->id,
            'name' => 'fetch',
            'node_id' => 3,
            'action' => 'git.fetch',
            'target' => 'instance',
            'after' => '[]',
            'status' => 'sent',
            'sends' => 1,
            'budget_ms' => 600_000,
            'resend_ms' => 600_000,
            'first_sent_ms' => $nowMs,
            'resend_at_ms' => $deadlineMs,
            'first_order_expires_ms' => $deadlineMs,
            'created_at' => now(),
            'updated_at' => now(),
        ]);

        // Queued PHP-owned op on emptyGroup, and a second empty group with queued Rust-owned op
        $emptyQueuedPhpOp = Operation::withoutEvents(static fn (): Operation => Operation::query()->create([
            'kind' => 'tasks.sync', 'target_type' => 'task_group', 'target_id' => $emptyGroup->id,
            'node_id' => 3, 'status' => 'queued', 'attempts' => 0,
            'input' => ['group_id' => $emptyGroup->id], 'state' => [], 'triggered_by' => 'gateway',
        ]));
        $emptyRustOpGroup = Task::withoutEvents(static fn (): Task => Task::query()->create([
            'project_id' => $project, 'title' => "Cancel empty rust-op {$slug} {$leg}", 'brief' => 'Queued Rust op fixture.',
            'status' => TaskGroupStatus::Todo, 'orchestration' => 'external',
        ]));
        $allGroups[] = $emptyRustOpGroup->id;
        $emptyQueuedRustOp = Operation::withoutEvents(static fn (): Operation => Operation::query()->create([
            'kind' => 'tasks.pr_ready', 'target_type' => 'task_group', 'target_id' => $emptyRustOpGroup->id,
            'node_id' => 1, 'status' => 'queued', 'attempts' => 0,
            'lock_key' => 'task_group:'.$emptyRustOpGroup->id,
            'input' => [
                'group_id' => $emptyRustOpGroup->id,
                'repository' => 'hardimpactdev/orbit', 'pr_number' => 4,
                'head_sha' => str_repeat('b', 40), 'mode' => 'automatic',
            ],
            'state' => [], 'triggered_by' => 'gateway',
        ]));
        $emptyQueuedRustOp->updateQuietly([
            'state' => [
                'swamp_run_id' => 'engine-'.$emptyQueuedRustOp->id,
                'engine' => [
                    'owner' => 'rust', 'local_plan' => 'tasks.pr_ready.r1',
                    'start_pending' => true, 'base_ref' => 'main',
                    'budget_seconds' => 600, 'deadline_ms' => $deadlineMs,
                ],
            ],
        ]);

        // 3. Live copy with Route and managed PostgreSQL database
        $liveGroup = Task::withoutEvents(static fn (): Task => Task::query()->create([
            'project_id' => $project, 'title' => "Cancel live {$slug} {$leg}", 'brief' => 'Live copy cancel fixture.',
            'status' => TaskGroupStatus::Running, 'orchestration' => 'external',
        ]));
        $allGroups[] = $liveGroup->id;
        $copy = Instance::withoutEvents(static fn (): Instance => Instance::query()->create([
            'project_id' => $project,
            'node_id' => $node->id,
            'name' => 'task-'.$liveGroup->id,
            'checkout_path' => '/var/lib/incus/storage-pools/orbit-instances/containers/orbit-instances_instance-0/rootfs/srv/workspace',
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

        $dbName = 'tc_'.$leg.'_'.$copy->id;
        $dbUser = 'tcu_'.$leg.'_'.$copy->id;
        $connection = DatabaseConnection::withoutEvents(static fn (): DatabaseConnection => DatabaseConnection::query()->create([
            'slug' => $slug.'-'.$leg.'-db',
            'driver' => 'pgsql',
            'database_server_id' => $dbServer->id,
            'owner_instance_id' => $copy->id,
            'node_id' => $node->id,
            'host' => $node->wireguard_ip,
            'port' => 5432,
            'database' => $dbName,
            'username' => $dbUser,
        ]));

        // A stopped container whose checkout failed before any Route or database was published.
        $failedGroup = Task::withoutEvents(static fn (): Task => Task::query()->create([
            'project_id' => $project, 'title' => "Failed checkout {$slug} {$leg}", 'brief' => 'Interrupted create.',
            'status' => TaskGroupStatus::Reserved, 'orchestration' => 'external',
        ]));
        $failed = $copy->replicate();
        $failed->forceFill([
            'name' => 'task-'.$failedGroup->id,
            'status' => InstanceState::CheckoutPrepared,
            'checkout_path' => "/tmp/{$slug}-{$leg}-checkout",
            'starting_commit' => null,
            'failed_step' => 'register',
            'error_code' => 'instance.register_failed',
            'task_workspace_owner_id' => $failedGroup->id,
        ])->saveQuietly();
        $failedName = 'instance-'.$failed->id;
        $failed->updateQuietly(['checkout_path' => "/var/lib/incus/storage-pools/orbit-instances/containers/orbit-instances_{$failedName}/rootfs/srv/workspace"]);
        $runtime = $copy->runtime()->sole()->replicate();
        $runtime->forceFill([
            'instance_id' => $failed->id,
            'container_name' => $failedName,
            'bridge_address' => $leg === 'php' ? '10.253.1.243' : '10.253.1.244',
            'power_state' => 'stopped',
        ])->saveQuietly();
        $failedGroup->updateQuietly(['taskable_type' => $failed->getMorphClass(), 'taskable_id' => $failed->id]);
        $allGroups[] = $failedGroup->id;
        $allInstances[] = $failed->id;

        $legs[$leg] = [
            'sub_group' => $subGroup->id,
            'sub_php' => $subQueuedPhp->id,
            'sub_rust' => $subQueuedRust->id,
            'sub_op_php' => $subOpPhp->id,
            'sub_op_rust' => $subOpRust->id,
            'empty_group' => $emptyGroup->id,
            'empty_child' => $emptyChild->id,
            'empty_op_php' => $emptyQueuedPhpOp->id,
            'empty_rust_op_group' => $emptyRustOpGroup->id,
            'empty_op_rust' => $emptyQueuedRustOp->id,
            'busy_php_group' => $busyPhpGroup->id,
            'busy_php_op' => $busyPhpOp->id,
            'busy_rust_group' => $busyRustGroup->id,
            'busy_rust_op' => $busyRustOp->id,
            'failed_group' => $failedGroup->id,
            'failed_instance' => $failed->id,
            'failed_container' => $failedName,
            'live_group' => $liveGroup->id,
            'live_instance' => $copy->id,
            'live_container' => $cname,
            'live_ip' => $ips[$leg],
            'live_domain' => "{$slug}-{$leg}.nested-dev",
            'db_connection' => $connection->id,
            'db_name' => $dbName,
            'db_user' => $dbUser,
        ];
    }

    // Extra group for outage + switchback
    $switchbackGroup = Task::withoutEvents(static fn (): Task => Task::query()->create([
        'project_id' => $project, 'title' => "Cancel switchback {$slug}", 'brief' => 'Outage/switchback fixture.',
        'status' => TaskGroupStatus::Todo, 'orchestration' => 'external',
    ]));
    $allGroups[] = $switchbackGroup->id;

    $peers = [];
    foreach (['10.45.0.246' => 'failed', '10.45.0.247' => 'active'] as $address => $status) {
        $peer = Node::withoutEvents(static fn (): Node => Node::query()->create([
            'name' => $slug.'-'.$status, 'status' => $status, 'platform' => 'linux',
            'wireguard_ip' => $address, 'public_ssh_host' => $address, 'user' => 'orbit',
        ]));
        $peers[] = $peer->id;
    }

    return [
        'slug' => $slug,
        'extension' => $previous,
        'db_process_id' => $process->id,
        'db_container' => "orbit-process-{$process->id}-pg-{$slug}",
        'db_server_id' => $dbServer->id,
        'legs' => $legs,
        'switchback_group' => $switchbackGroup->id,
        'all_groups' => $allGroups,
        'all_instances' => $allInstances,
        'route_ids' => [],
        'peers' => $peers,
    ];
});

echo json_encode($fixture, JSON_THROW_ON_ERROR);
