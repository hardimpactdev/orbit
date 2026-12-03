<?php

declare(strict_types=1);

use App\Domain\Instances\NodeServiceTargetOperation;
use App\Infrastructure\Engine\GatewayBus;
use App\Infrastructure\Engine\NatsCredentials;
use App\Infrastructure\Engine\RustReceiptPlan;
use App\Jobs\Operations\ReconcileSwampOperations;
use App\Models\Instance;
use App\Models\InstanceRuntime;
use App\Models\Node;
use App\Models\Operation;
use App\Models\Process as OrbitProcess;
use App\Models\Project;
use Illuminate\Contracts\Console\Kernel;
use Illuminate\Support\Facades\DB;

[, $base, $phase] = $argv;
chdir($base.'/source/apps/gateway');
require 'vendor/autoload.php';
$app = require 'bootstrap/app.php';
$app->make(Kernel::class)->bootstrap();
set_exception_handler(static function (Throwable $failure) use ($phase): never {
    fprintf(STDERR, "Fixture %s failed: %s at line %d\n", $phase, $failure::class, $failure->getLine());
    exit(1);
});

function fact(bool $ok, string $check): void
{
    if (! $ok) {
        throw new RuntimeException($check);
    }
}

fact(DB::connection()->getDatabaseName() === $base.'/gateway.sqlite', 'private_database');
$guest = json_decode(file_get_contents($base.'/guest.json'), true, flags: JSON_THROW_ON_ERROR);
$owner = trim(file_get_contents($base.'/owner'));
if ($phase === 'seed') {
    [$type, $key] = explode(' ', trim(file_get_contents($base.'/keys/node-host.pub')));
    $fingerprint = 'SHA256:'.rtrim(base64_encode(hash('sha256', base64_decode($key, true), true)), '=');
    $createNode = static fn (int $id, string $name, string $ip): Node => Node::withoutEvents(static fn () => Node::query()->forceCreate([
        'id' => $id, 'name' => $name, 'user' => 'orbit', 'status' => 'active', 'wireguard_ip' => $ip,
        'public_ssh_host' => $ip, 'platform' => 'linux', 'architecture' => 'x86_64',
        'ssh_host_key_type' => $type, 'ssh_host_key' => $key, 'ssh_host_fingerprint' => $fingerprint,
        'instance_bridge' => $id === 2 ? $guest['bridge'] : null,
    ]));
    $gateway = $createNode(1, 'fixture-gateway', '10.45.0.1');
    $gateway->roles()->create(['role' => 'gateway', 'status' => 'active']);
    $gateway->roles()->create(['role' => 'swamp', 'status' => 'active']);
    $node = $createNode(2, 'fixture-app-dev', '10.45.0.2');
    $node->roles()->create(['role' => 'app-dev', 'status' => 'active']);
    $node->accessibleNodes()->attach($node);
    $project = Project::withoutEvents(static fn () => Project::query()->forceCreate([
        'name' => 'Detach proof', 'slug' => 'detach-proof', 'code' => 'DTP', 'type' => 'node-package',
        'repository_url' => 'https://example.invalid/proof', 'repository_identity' => 'example.invalid/proof',
        'default_branch' => 'main',
    ]));
    $instance = Instance::withoutEvents(static fn () => Instance::query()->forceCreate([
        'id' => $guest['id'], 'project_id' => $project->id, 'node_id' => $node->id, 'name' => 'default',
        'checkout_path' => "/home/orbit/apps/detach-proof/default", 'root' => '.', 'status' => 'active',
        'branch' => 'main', 'source_layout' => 'checkout', 'first_setup_pending' => false,
    ]));
    InstanceRuntime::query()->create([
        'instance_id' => $instance->id, 'node_id' => $node->id,
        'incus_project' => $guest['project'], 'container_name' => $guest['guest'],
        'bridge_address' => $guest['address'], 'runtime_version' => 'proof', 'agent_version' => 'proof', 'power_state' => 'running',
    ]);
    foreach ([32641, 32642] as $port) {
        $process = OrbitProcess::query()->create([
            'owner_type' => Node::class, 'owner_id' => $node->id, 'name' => "fixture-{$port}", 'runtime' => 'docker',
            'runtime_config' => ['image' => 'proof/image', 'ports' => ["0.0.0.0:{$port}:{$port}/tcp"]],
            'restart_policy' => 'unless-stopped', 'desired_state' => 'running', 'status' => 'active',
        ]);
        $target = $instance->nodeServiceTargets()->create([
            'node_id' => $node->id, 'process_id' => $process->id, 'protocol' => 'tcp', 'port' => $port,
            'host_env_key' => "PROOF_HOST_{$port}", 'port_env_key' => "PROOF_PORT_{$port}",
        ]);
        if ($port === 32641) {
            file_put_contents($base.'/target', (string) $target->id);
        }
    }

    return;
}

if ($phase === 'keys') {
    $signing = sodium_crypto_sign_keypair();
    file_put_contents($base.'/keys/nats', NatsCredentials::newSeed());
    file_put_contents($base.'/keys/signing', base64_encode(sodium_crypto_sign_secretkey($signing)));
    file_put_contents($base.'/keys/executor.pub', base64_encode(sodium_crypto_sign_publickey($signing))."\n");

    return;
}
if ($phase === 'nats') {
    $config = GatewayBus::config() ?? throw new RuntimeException('fixture_nats');
    file_put_contents($base.'/nats.conf', str_replace('/var/lib/nats', $base.'/jetstream', $config));
    file_put_contents($base.'/keys/worker', GatewayBus::gatewaySeed());

    return;
}
if ($phase === 'capabilities') {
    fact(app(RustReceiptPlan::class)->available(NodeServiceTargetOperation::Kind, 2,
        NodeServiceTargetOperation::RustActions, NodeServiceTargetOperation::RustFeatures), 'detach_capabilities');

    return;
}
if ($phase === 'settle') {
    $app->call([new ReconcileSwampOperations, 'handle']);

    return;
}

fact($phase === 'observe', 'phase');
$operation = Operation::query()->sole();
$data = json_decode(file_get_contents($base.'/terminal.json'), true, flags: JSON_THROW_ON_ERROR)['data'];
$run = $operation->state['swamp_run_id'] ?? '';
fact($owner === 'rust' ? RustReceiptPlan::owns($operation) && $run === 'engine-'.$operation->id
    : preg_match('/\A[a-f0-9-]{36}\z/', $run) === 1, 'worker_owner');
$result = $data['result'];
fact($data['kind'] === NodeServiceTargetOperation::Kind && $data['status'] === 'succeeded' && $data['id'] === $operation->id, 'operation_terminal');
fact($result['detached'] === true && $result['instance_id'] === $guest['id']
    && $result['node_services']['status'] === 'applied' && $result['node_services']['ports'] === [32642], 'result_scope');
fact(Instance::query()->findOrFail($guest['id'])->nodeServiceTargets()->pluck('port')->all() === [32642], 'retained_attachment');
$evidence = [
    'operation_id' => $operation->id,
    'product_run_id' => $run,
    'http_status' => 202,
    'result' => $result,
    'elapsed_ms' => (int) file_get_contents($base.'/terminal.ms') - (int) file_get_contents($base.'/accepted.ms'),
    'checks' => ['owner_verified' => true, 'terminal_projection' => true, 'retained_attachment' => true],
];
if ($owner === 'rust') {
    $steps = DB::table('operation_engine_steps')->where('operation_id', $operation->id)->get()->keyBy('name');
    fact($steps->isNotEmpty() && $steps->every(static fn ($row): bool => $row->node_id === 2 && $row->status === 'done'), 'signed_receipts');
    foreach (['update-acl', 'stop-orbit-node-service-32641.socket', 'update-orbit-node-service-32641.socket', 'reload-manager', 'verify-listeners-32641'] as $name) {
        fact($steps->has($name), 'expected_step');
    }
    $evidence['orders'] = $steps->count();
}
echo json_encode($evidence, JSON_THROW_ON_ERROR), "\n";
