<?php

declare(strict_types=1);

use App\Domain\Engine\MachineBus;
use App\Domain\Tasks\RustTaskCheck;
use App\Domain\Tasks\TaskExtensionState;
use App\Infrastructure\Engine\GatewayBus;
use App\Infrastructure\Engine\EngineBus;
use App\Infrastructure\Engine\NatsCredentials;
use App\Infrastructure\Engine\RustReceiptPlan;
use App\Infrastructure\Engine\RustEngineWorker;
use App\Jobs\Operations\ReconcileSwampOperations;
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

if ($action === 'reconcile') {
    $app->call([new ReconcileSwampOperations, 'handle']);

    return;
}

if ($action === 'bus') {
    file_put_contents($base.'/worker.seed', GatewayBus::gatewaySeed());
    $config = GatewayBus::config() ?? throw new RuntimeException('Fixture bus configuration unavailable.');
    file_put_contents($base.'/nats.conf', str_replace('/var/lib/nats', $base.'/jetstream', $config));

    return;
}

if ($action === 'capability') {
    $actions = app(MachineBus::class)->nodeActions(210);
    exit(array_diff(['systemd.guest_service.start', 'systemd.guest_service.read', 'systemd.guest_service.stop'], $actions) === [] ? 0 : 1);
}

$fixture = json_decode(file_get_contents($base.'/fixture.json'), true, flags: JSON_THROW_ON_ERROR);
if ($action === 'candidate') {
    $runtime = ['project' => 'orbit-instances', 'name' => 'instance-'.$fixture['instance']];
    $intent = ['phase' => 'baseline', 'command' => 'true', 'setup' => [], 'deliverables' => [], 'check_name' => null,
        'node_id' => 210, 'workspace' => ['runtime' => $runtime, 'branch' => 'task-1', 'snapshot_id' => '4638aea6-2a54-4372-9fd8-751638992a89']];
    if (app(RustTaskCheck::class)->plan($intent) === null) {
        printf("candidate_socket=%s\n", app(RustEngineWorker::class)->supportsLocalPlan('tasks.check.r1') ? 'ready' : 'unavailable');
        $features = app(MachineBus::class)->nodeFeatures(210);
        foreach (['git.worktree.counts_only', 'git.worktree.head_tree', 'git.at_safe_directory', 'git.at_overridden_keys'] as $feature) {
            printf("%s=%s\n", $feature, in_array($feature, $features, true) ? 'present' : 'missing');
        }
        $reads = [
            'runtime' => ['incus.instance.read', [...$runtime, 'timeout_seconds' => 2]],
            'account' => ['account.read', ['user' => 'agent', 'at' => ['instance' => $runtime]]],
            'snapshot' => ['git.worktree.read', ['worktree' => '/srv/workspace', 'at' => ['instance' => $runtime, 'user' => 'agent'],
                'budget_ms' => 3000, 'counts_only' => true, 'head_tree' => true]],
        ];
        $batch = app(RustReceiptPlan::class)->read(210, $reads);
        printf("candidate_batch=%s\n", $batch === null ? 'unavailable' : 'present');
        foreach ($reads as $name => $read) {
            $observed = app(RustReceiptPlan::class)->read(210, [$name => $read]);
            printf("candidate_%s=%s\n", $name, $observed === null ? 'unavailable' : 'present');
            $facts = $observed[$name] ?? [];
            $checked = match ($name) {
                'runtime' => ['running' => ($facts['status'] ?? null) === 'Running',
                    'generation' => is_string($facts['config']['volatile.uuid'] ?? null)],
                'account' => ['uid' => ($facts['uid'] ?? 0) >= 1000, 'gid' => ($facts['gid'] ?? 0) >= 1000],
                'snapshot' => ['branch' => ($facts['branch'] ?? null) === 'task-1', 'root' => ($facts['toplevel'] ?? null) === '/srv/workspace',
                    'head' => ($facts['head'] ?? null) === $fixture['head'], 'tree' => ($facts['head_tree'] ?? null) === $fixture['tree'],
                    'clean' => ($facts['modified'] ?? null) === 0 && ($facts['untracked'] ?? null) === 0],
            };
            foreach ($checked as $fact => $matches) {
                printf("candidate_%s_%s=%s\n", $name, $fact, $matches ? 'matched' : 'mismatch');
            }
        }
        exit(1);
    }

    return;
}
foreach ([
    [209, 'proof-gateway', '10.45.0.1', 'gateway'],
    [210, 'proof-app-dev', '10.45.0.2', 'app-dev'],
    [211, 'proof-caller', '127.0.0.1', null],
] as [$id, $name, $address, $role]) {
    $node = new Node([
        'name' => $name, 'wireguard_ip' => $address, 'public_ssh_host' => $address,
        'status' => 'active', 'platform' => 'linux', 'architecture' => 'x86_64', 'user' => 'orbit',
    ]);
    $node->forceFill([
        'id' => $id,
        'instance_bridge' => $role === 'app-dev' ? '10.253.1.0/24' : null,
        'ssh_host_key_type' => 'ssh-ed25519', 'ssh_host_key' => $fixture['host_key'],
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
    'name' => 'Check proof', 'slug' => 'check-proof', 'repository_url' => 'https://github.com/example/proof.git',
    'default_branch' => 'main', 'task_check' => 'true',
]);
app(TaskExtensionState::class)->enable();
$group = Task::topLevel()->create([
    'project_id' => $project->id, 'title' => 'Check proof', 'brief' => 'Compare a clean baseline.',
    'status' => 'running', 'orchestration' => 'external',
]);
$copy = new Instance([
    'project_id' => $project->id, 'node_id' => 210, 'name' => 'check-proof-copy', 'checkout_path' => '/srv/workspace',
    'branch' => 'task-'.$group->id, 'starting_commit' => $fixture['head'],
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
$task = Task::query()->create(['parent_id' => $group->id, 'position' => 1, 'title' => 'Baseline', 'brief' => 'Check the fixture.', 'status' => 'todo']);
file_put_contents($base.'/task', (string) $task->id);
file_put_contents($base.'/nats.seed', NatsCredentials::newSeed());
