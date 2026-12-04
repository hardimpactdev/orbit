<?php

declare(strict_types=1);

use App\Domain\Instances\InstanceState;
use App\Domain\Tasks\TaskExtensionState;
use App\Domain\Tasks\TaskGroupStatus;
use App\Models\Instance;
use App\Models\InstanceRuntime;
use App\Models\Node;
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
        $instanceIds = $fixture['all_instances'] ?? [];
        if ($groupIds !== []) {
            $ops = DB::table('operations')->where('target_type', 'task_group')->whereIn('target_id', $groupIds)->pluck('id');
            if ($ops->isNotEmpty()) {
                DB::table('rust_firewall_starts')->whereIn('operation_id', $ops)->delete();
                DB::table('operation_engine_steps')->whereIn('operation_id', $ops)->delete();
                DB::table('operation_idempotency_aliases')->whereIn('operation_id', $ops)->delete();
                DB::table('operations')->whereIn('id', $ops)->delete();
            }
            DB::table('tasks')->whereIn('id', $groupIds)->update(['taskable_type' => null, 'taskable_id' => null]);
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
        if (array_key_exists('prev_node_settings', $fixture)) {
            DB::table('nodes')->where('id', 3)->update([
                'settings' => $fixture['prev_node_settings'],
                'instance_bridge' => $fixture['prev_node_bridge'],
            ]);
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
    $prevSettings = DB::table('nodes')->where('id', 3)->value('settings');
    $prevBridge = DB::table('nodes')->where('id', 3)->value('instance_bridge');
    $settings = is_string($prevSettings) ? (json_decode($prevSettings, true) ?? []) : [];
    $settings['nested_fleet'] = true;
    DB::table('nodes')->where('id', 3)->update([
        'settings' => json_encode($settings, JSON_THROW_ON_ERROR),
        'instance_bridge' => $prevBridge ?: '10.253.1.0/24',
    ]);

    $project = Project::withoutEvents(static fn (): Project => Project::query()->create([
        'name' => 'Proof Verify '.$slug,
        'slug' => 'pv-'.$slug,
        'code' => 'PVX',
        'type' => 'laravel-app',
        'repository_url' => 'https://github.com/hardimpactdev/orbit',
        'default_branch' => 'main',
        'nested_fleet' => true,
    ]));

    $allGroups = [];
    $allInstances = [];
    $legs = [];
    $ips = ['php' => '10.253.1.231', 'rust' => '10.253.1.232', 'switch' => '10.253.1.233'];
    $ports = ['php' => 3971, 'rust' => 3972, 'switch' => 3973];

    foreach (['php', 'rust'] as $leg) {
        $group = Task::withoutEvents(static fn (): Task => Task::query()->create([
            'project_id' => $project->id,
            'title' => "Proof verify {$slug} {$leg}",
            'brief' => 'Proof verify fixture.',
            'status' => TaskGroupStatus::Running,
            'orchestration' => 'external',
            'mode' => 'manual',
        ]));
        $copy = Instance::withoutEvents(static fn (): Instance => Instance::query()->create([
            'project_id' => $project->id,
            'node_id' => $node->id,
            'name' => "pv-{$leg}-{$slug}",
            'status' => InstanceState::Active,
            'checkout_path' => "/srv/pv-{$leg}-{$slug}",
            'branch' => 'task-'.$group->id,
            'task_workspace_owner_id' => $group->id,
        ]));
        InstanceRuntime::withoutEvents(static fn (): InstanceRuntime => InstanceRuntime::query()->create([
            'instance_id' => $copy->id,
            'node_id' => $node->id,
            'incus_project' => 'orbit-instances-nested',
            'container_name' => "instance-{$copy->id}",
            'bridge_address' => $ips[$leg],
            'runtime_version' => 'aac700e50d8e',
            'agent_version' => 'ad9752f02fc3',
            'power_state' => 'running',
            't3_port' => $ports[$leg],
            'container_server' => 'conn',
            'idmap_size' => 101_000_000,
        ]));
        DB::table('tasks')->where('id', $group->id)->update([
            'taskable_type' => Instance::class,
            'taskable_id' => $copy->id,
        ]);

        $noCopy = Task::withoutEvents(static fn (): Task => Task::query()->create([
            'project_id' => $project->id,
            'title' => "Proof verify nocopy {$slug} {$leg}",
            'brief' => 'No copy refusal fixture.',
            'status' => TaskGroupStatus::Running,
            'orchestration' => 'external',
            'mode' => 'manual',
        ]));

        $wrongProject = Task::withoutEvents(static fn (): Task => Task::query()->create([
            'project_id' => 2, // webtest (nested_fleet = false)
            'title' => "Proof verify wrongproj {$slug} {$leg}",
            'brief' => 'Wrong project refusal fixture.',
            'status' => TaskGroupStatus::Running,
            'orchestration' => 'external',
            'mode' => 'manual',
        ]));
        $wrongCopy = Instance::withoutEvents(static fn (): Instance => Instance::query()->create([
            'project_id' => 2,
            'node_id' => $node->id,
            'name' => "pvw-{$leg}-{$slug}",
            'status' => InstanceState::Active,
            'checkout_path' => "/srv/pvw-{$leg}-{$slug}",
            'branch' => 'task-'.$wrongProject->id,
            'task_workspace_owner_id' => $wrongProject->id,
        ]));
        InstanceRuntime::withoutEvents(static fn (): InstanceRuntime => InstanceRuntime::query()->create([
            'instance_id' => $wrongCopy->id,
            'node_id' => $node->id,
            'incus_project' => 'orbit-instances',
            'container_name' => "instance-{$wrongCopy->id}",
            'bridge_address' => $leg === 'php' ? '10.253.1.234' : '10.253.1.235',
            'runtime_version' => 'aac700e50d8e',
            'agent_version' => 'ad9752f02fc3',
            'power_state' => 'running',
        ]));
        DB::table('tasks')->where('id', $wrongProject->id)->update([
            'taskable_type' => Instance::class,
            'taskable_id' => $wrongCopy->id,
        ]);

        $allGroups = [...$allGroups, $group->id, $noCopy->id, $wrongProject->id];
        $allInstances = [...$allInstances, $copy->id, $wrongCopy->id];
        $legs[$leg] = [
            'group' => $group->id,
            'no_copy_group' => $noCopy->id,
            'wrong_project_group' => $wrongProject->id,
        ];
    }

    // Switchback group
    $switchGroup = Task::withoutEvents(static fn (): Task => Task::query()->create([
        'project_id' => $project->id,
        'title' => "Proof verify switch {$slug}",
        'brief' => 'Outage/switchback fixture.',
        'status' => TaskGroupStatus::Running,
        'orchestration' => 'external',
        'mode' => 'manual',
    ]));
    $switchCopy = Instance::withoutEvents(static fn (): Instance => Instance::query()->create([
        'project_id' => $project->id,
        'node_id' => $node->id,
        'name' => "pvs-{$slug}",
        'status' => InstanceState::Active,
        'checkout_path' => "/srv/pvs-{$slug}",
        'branch' => 'task-'.$switchGroup->id,
        'task_workspace_owner_id' => $switchGroup->id,
    ]));
    InstanceRuntime::withoutEvents(static fn (): InstanceRuntime => InstanceRuntime::query()->create([
        'instance_id' => $switchCopy->id,
        'node_id' => $node->id,
        'incus_project' => 'orbit-instances-nested',
        'container_name' => "instance-{$switchCopy->id}",
        'bridge_address' => $ips['switch'],
        'runtime_version' => 'aac700e50d8e',
        'agent_version' => 'ad9752f02fc3',
        'power_state' => 'running',
        't3_port' => $ports['switch'],
        'container_server' => 'conn',
        'idmap_size' => 101_000_000,
    ]));
    DB::table('tasks')->where('id', $switchGroup->id)->update([
        'taskable_type' => Instance::class,
        'taskable_id' => $switchCopy->id,
    ]);
    $allGroups[] = $switchGroup->id;
    $allInstances[] = $switchCopy->id;

    $ungranted = Node::withoutEvents(static fn (): Node => Node::query()->create([
        'name' => 'pv-ungranted-'.$slug,
        'status' => 'active',
        'platform' => 'linux',
        'wireguard_ip' => '10.45.0.219',
        'public_ssh_host' => '10.45.0.219',
        'user' => 'orbit',
    ]));

    return [
        'slug' => $slug,
        'extension' => $previous,
        'project_id' => $project->id,
        'prev_node_settings' => $prevSettings,
        'prev_node_bridge' => $prevBridge,
        'legs' => $legs,
        'switchback_group' => $switchGroup->id,
        'ungranted_peer_ip' => '10.45.0.219',
        'unknown_peer_ip' => '10.45.0.220',
        'peers' => [$ungranted->id],
        'all_groups' => $allGroups,
        'all_instances' => $allInstances,
    ];
});

echo json_encode($fixture, JSON_THROW_ON_ERROR);
