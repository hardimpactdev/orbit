<?php

declare(strict_types=1);

use App\Domain\Engine\EngineKinds;
use App\Domain\Engine\MachineBus;
use App\Domain\Tasks\TaskSyncIntent;
use App\Models\Operation;
use App\Domain\GitHub\GitHubAppCredentials;
use App\Domain\GitHub\GitHubAppStore;
use App\Domain\Tasks\TaskExtensionState;
use App\Infrastructure\Engine\GatewayBus;
use App\Infrastructure\Engine\NatsCredentials;
use App\Models\Instance;
use App\Models\Node;
use App\Models\NodeAccess;
use App\Models\Project;
use App\Models\Task;
use Illuminate\Contracts\Console\Kernel;

require 'vendor/autoload.php';
$app = require 'bootstrap/app.php';
$app->make(Kernel::class)->bootstrap();
[$script, $action, $base] = $argv;

if ($action === 'bus') {
    file_put_contents($base.'/worker.seed', GatewayBus::gatewaySeed());
    $config = GatewayBus::config() ?? throw new RuntimeException('Fixture bus configuration unavailable.');
    file_put_contents($base.'/nats.conf', str_replace('/var/lib/nats', $base.'/jetstream', $config));

    return;
}

if ($action === 'capability') {
    $id = (int) file_get_contents($base.'/node');
    $actions = app(MachineBus::class)->nodeActions($id);
    if ($actions === []) {
        exit(1);
    }
    $group = Task::topLevel()->sole();
    $operation = new Operation([
        'kind' => 'tasks.sync', 'target_type' => 'task_group', 'target_id' => $group->id, 'node_id' => $id,
        'input' => app(TaskSyncIntent::class)->capture($group),
    ]);
    $features = app(MachineBus::class)->nodeFeatures($id);
    foreach (app(EngineKinds::class)->definition('tasks.sync')->steps($operation) as $step) {
        if ($step->node <= 0) {
            continue;
        }
        foreach (array_diff($step->features, $features) as $feature) {
            fwrite(STDERR, 'Missing feature: '.$feature.PHP_EOL);
        }
        if (! in_array($step->action, $actions, true)) {
            fwrite(STDERR, 'Missing action: '.$step->action.PHP_EOL);
        }
    }
    exit(0);
}

$fixture = json_decode(file_get_contents($base.'/fixture.json'), true, flags: JSON_THROW_ON_ERROR);
foreach ([
    [209, 'proof-gateway', $fixture['gateway_ip'], 'gateway'],
    [210, 'proof-app-dev', $fixture['node_ip'], 'app-dev'],
    [211, 'proof-caller', '127.0.0.1', null],
] as [$id, $name, $address, $role]) {
    $node = new Node([
        'name' => $name, 'wireguard_ip' => $address, 'public_ssh_host' => $address,
        'status' => 'active', 'platform' => 'linux', 'architecture' => 'x86_64', 'user' => 'orbit',
    ]);
    $node->forceFill([
        'id' => $id,
        'instance_bridge' => $role === 'app-dev' ? '10.253.1.0/24' : null,
        'ssh_host_key_type' => 'ssh-ed25519',
        'ssh_host_key' => $fixture['public_key'],
    ]);
    Node::withoutEvents(fn () => $node->save());
    foreach ($role === 'gateway' ? ['gateway', 'swamp', 'vpn'] : array_filter([$role]) as $assigned) {
        $node->roles()->create(['role' => $assigned, 'status' => 'active']);
    }
}

foreach ([209, 210] as $serving) {
    NodeAccess::query()->create(['consumer_node_id' => 211, 'serving_node_id' => $serving]);
}

$project = Project::query()->create([
    'name' => 'Sync proof', 'slug' => 'sync-proof', 'repository_url' => 'https://github.com/nckrtl/launch.git',
    'default_branch' => 'main', 'source_access' => 'github_app',
]);
app(TaskExtensionState::class)->enable();
$group = Task::topLevel()->create([
    'project_id' => $project->id, 'title' => 'Sync proof', 'brief' => 'Compare ordinary sync on an existing external copy.',
    'status' => 'running', 'orchestration' => 'external',
]);
$copy = new Instance([
    'project_id' => $project->id, 'node_id' => 210, 'name' => 'sync-proof-copy', 'checkout_path' => '/srv/workspace',
    'branch' => 'task-'.$group->id, 'starting_commit' => $fixture['old'],
    'status' => 'active', 'task_workspace_owner_id' => $group->id,
]);
$copy->id = $fixture['instance'];
Instance::withoutEvents(fn () => $copy->save());
$copy->runtime()->create([
    'node_id' => 210, 'incus_project' => 'orbit-instances', 'container_name' => 'instance-'.$copy->id,
    'bridge_address' => '10.253.1.10', 'runtime_version' => 'proof', 'agent_version' => 'proof', 'power_state' => 'running',
]);
$group->taskable()->associate($copy);
$group->save();
app(GitHubAppStore::class)->put(new GitHubAppCredentials(4242, 'proof', 'proof', 'example', 'organization',
    'https://github.com/apps/proof', file_get_contents(dirname($base).'/forge.key')));
file_put_contents($base.'/nats.seed', NatsCredentials::newSeed());
