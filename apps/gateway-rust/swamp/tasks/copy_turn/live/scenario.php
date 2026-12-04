<?php

declare(strict_types=1);

use App\Domain\Engine\MachineBus;
use App\Models\AgentThread;
use App\Domain\Tasks\TaskExtensionState;
use App\Infrastructure\Engine\GatewayBus;
use App\Infrastructure\Engine\EngineBus;
use App\Infrastructure\Engine\NatsCredentials;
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
set_exception_handler(static function (Throwable $failure): never {
    fwrite(STDERR, get_class($failure).' at line '.$failure->getLine()."\n");
    if ($failure instanceof PDOException && preg_match('/(?:NOT NULL|UNIQUE) constraint failed: [a-z_.]+/', $failure->errorInfo[2] ?? '', $matches)) {
        fwrite(STDERR, $matches[0]."\n");
    }
    exit(1);
});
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
    exit(array_diff(['guest.thread.send', 'guest.thread.read', 'guest.thread.run.stop'], $actions) === [] ? 0 : 1);
}

$fixture = json_decode(file_get_contents($base.'/fixture.json'), true, flags: JSON_THROW_ON_ERROR);
if ($fixture['mode'] === 'timeout') {
    // Exercise the real 60-second minimum through both workers without waiting an hour.
    Illuminate\Support\Facades\DB::unprepared(<<<'SQL'
        CREATE TRIGGER proof_copy_turn_bound AFTER INSERT ON operations
        WHEN NEW.kind = 'tasks.copy_turn'
        BEGIN
            UPDATE operations SET input = json_set(input, '$.turn.seconds', 60) WHERE id = NEW.id;
        END
        SQL);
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
    'name' => 'Turn proof', 'slug' => 'turn-proof', 'repository_url' => 'https://github.com/example/proof.git',
    'default_branch' => 'main', 'task_check' => 'true',
]);
app(TaskExtensionState::class)->enable();
$group = Task::topLevel()->create([
    'project_id' => $project->id, 'title' => 'Turn proof', 'brief' => 'Compare one continuation.',
    'status' => 'running', 'orchestration' => 'external',
]);
$copy = new Instance([
    'project_id' => $project->id, 'node_id' => 210, 'name' => 'turn-proof-copy', 'checkout_path' => '/srv/workspace',
    'branch' => 'task-'.$group->id, 'starting_commit' => $fixture['head'],
    'status' => 'active', 'task_workspace_owner_id' => $group->id,
]);
$copy->id = $fixture['instance'];
Instance::withoutEvents(fn () => $copy->save());
$copy->runtime()->create([
    'node_id' => 210, 'container_server' => 'conn', 't3_port' => 3901, 'incus_project' => 'orbit-instances', 'container_name' => 'instance-'.$copy->id,
    'bridge_address' => '10.253.1.10', 'runtime_version' => 'proof', 'agent_version' => 'proof', 'power_state' => 'running',
]);
$group->taskable()->associate($copy);
$group->save();
$task = Task::query()->create(['parent_id' => $group->id, 'position' => 1, 'title' => 'Baseline', 'brief' => 'Check the fixture.', 'status' => 'todo']);
$thread = AgentThread::query()->create([
    'task_group_id' => $group->id, 'task_id' => $task->id, 'node_id' => 210,
    'driver' => 't3', 'runtime_key' => 'instance:'.$copy->id, 'external_id' => $fixture['thread'],
    'external_id_admission' => 'confirmed', 'role' => 'implementer', 'model' => 'gpt-5.2',
    'effort' => 'medium', 'provider_instance' => 'codexMedium', 'state' => 'done',
]);
$task->update(['implementer_agent_thread_id' => $thread->id]);
file_put_contents($base.'/task', (string) $task->id);
file_put_contents($base.'/nats.seed', NatsCredentials::newSeed());
