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
        $operations = DB::table('operations')->where('kind', 'tasks.sync')->whereIn('target_id', $fixture['groups'])->pluck('id');
        DB::table('rust_firewall_starts')->whereIn('operation_id', $operations)->delete();
        DB::table('operations')->whereIn('id', $operations)->delete();
        DB::table('tasks')->where('project_id', $fixture['project'])->update(['taskable_type' => null, 'taskable_id' => null]);
        $copies = DB::table('instances')->where('project_id', $fixture['project'])->pluck('id');
        DB::table('instance_runtimes')->whereIn('instance_id', $copies)->delete();
        DB::table('instances')->whereIn('id', $copies)->delete();
        DB::table('tasks')->where('project_id', $fixture['project'])->delete();
        DB::table('projects')->where('id', $fixture['project'])->delete();
        DB::table('nodes')->whereIn('id', $fixture['peers'])->delete();
    });
    if (! $fixture['extension']) {
        app(TaskExtensionState::class)->disable();
    }

    return;
}

$fixture = DB::transaction(static function () use ($argv): array {
    $node = Node::query()->findOrFail(3);
    $extension = app(TaskExtensionState::class);
    $previous = $extension->enabled();
    $extension->enable();
    $project = Project::query()->create([
        'name' => $argv[1], 'slug' => $argv[1], 'repository_url' => 'https://github.com/hardimpactdev/orbit.git',
        'default_branch' => 'main', 'root' => 'public',
    ]);
    $groups = [];
    foreach (['php', 'rust', 'empty'] as $leg) {
        $group = Task::withoutEvents(fn () => Task::query()->create([
            'project_id' => $project->id, 'title' => 'Sync admission '.$leg, 'brief' => 'Disposable fixture.',
            'status' => TaskGroupStatus::Running, 'orchestration' => 'external',
        ]));
        $groups[$leg] = $group->id;
        if ($leg === 'empty') {
            continue;
        }
        $copy = Instance::withoutEvents(fn () => Instance::query()->create([
            'project_id' => $project->id, 'node_id' => $node->id, 'name' => 'task-'.$group->id,
            'checkout_path' => '/var/lib/incus/rootfs/sync-proof-'.$group->id.'/srv/workspace', 'status' => InstanceState::Active,
            'branch' => 'task-'.$group->id, 'task_workspace_owner_id' => $group->id, 'starting_commit' => str_repeat('a', 40),
        ]));
        InstanceRuntime::withoutEvents(fn () => InstanceRuntime::query()->create([
            'instance_id' => $copy->id, 'node_id' => $node->id, 'power_state' => 'running',
            'runtime_version' => 'proof', 'agent_version' => 'proof', 'incus_project' => 'orbit-instances',
            'container_name' => 'sync-proof-'.$copy->id, 'bridge_address' => '10.253.240.'.($leg === 'php' ? '4' : '5'),
        ]));
        $group->updateQuietly(['taskable_type' => $copy->getMorphClass(), 'taskable_id' => $copy->id]);
    }
    $peers = [];
    foreach (['127.0.0.2' => 'failed', '127.0.0.3' => 'active'] as $address => $status) {
        $peer = Node::withoutEvents(fn () => Node::query()->create([
            'name' => $argv[1].'-'.$status, 'status' => $status, 'platform' => 'linux',
            'wireguard_ip' => $address, 'public_ssh_host' => $address, 'user' => 'orbit',
        ]));
        $peers[] = $peer->id;
    }

    return ['groups' => $groups, 'project' => $project->id, 'extension' => $previous, 'peers' => $peers];
});
echo json_encode($fixture, JSON_THROW_ON_ERROR);
