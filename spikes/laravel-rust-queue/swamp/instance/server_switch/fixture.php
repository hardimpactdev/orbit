<?php

declare(strict_types=1);

use App\Domain\Instances\ContainerServer;
use App\Domain\Instances\InstanceContainer;
use App\Domain\Instances\InstanceServerSwitch;
use App\Infrastructure\Engine\GatewayBus;
use App\Infrastructure\Engine\NatsCredentials;
use App\Infrastructure\Engine\RustReceiptPlan;
use App\Jobs\Operations\ReconcileSwampOperations;
use App\Models\Instance;
use App\Models\InstanceRuntime;
use App\Models\Node;
use App\Models\Operation;
use App\Models\Project;
use Illuminate\Contracts\Console\Kernel;
use Illuminate\Support\Facades\DB;

[, $base, $phase] = $argv;
chdir($base.'/source/apps/gateway');
require 'vendor/autoload.php';
$app = require 'bootstrap/app.php';
$app->make(Kernel::class)->bootstrap();
set_exception_handler(static function (Throwable $failure) use ($phase): never {
    $message = $failure->getMessage();
    $check = preg_match('/\A[a-z_]+\z/', $message) === 1 ? $message : 'fixture_exception';
    fwrite(STDERR, "switch fixture {$phase}: {$check}\n");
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
        'name' => 'Server switch proof', 'slug' => 'server-switch-proof', 'code' => 'SSP', 'type' => 'node-package',
        'repository_url' => 'https://example.invalid/proof', 'repository_identity' => 'example.invalid/proof',
        'default_branch' => 'main',
    ]));
    $instance = Instance::withoutEvents(static fn () => Instance::query()->forceCreate([
        'id' => $guest['id'], 'project_id' => $project->id, 'node_id' => $node->id, 'name' => 'switch-proof',
        'checkout_path' => "/srv/workspace", 'root' => '.', 'status' => 'active',
        'branch' => 'main', 'source_layout' => 'checkout', 'first_setup_pending' => false,
    ]));
    InstanceRuntime::query()->create([
        'instance_id' => $instance->id, 'node_id' => $node->id,
        'incus_project' => $guest['project'], 'container_name' => $guest['guest'],
        'bridge_address' => $guest['address'], 't3_port' => 3800, 'container_server' => 't3', 'runtime_version' => 'proof', 'agent_version' => 'proof', 'power_state' => 'running',
    ]);

    return;
}

if ($phase === 'check-fixture') {
    $instance = Instance::query()->findOrFail($guest['id']);
    $runtime = $instance->runtime()->first();
    fact($runtime instanceof InstanceRuntime && $runtime->container_server?->value === 't3', 'fixture_has_running_t3');
    fact($runtime->container_name === $guest['guest'] && $runtime->t3_port === 3800, 'fixture_runtime_identity');
    ContainerServer::Conn->assertPinned(app(InstanceContainer::class)->folders());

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
    fact(app(RustReceiptPlan::class)->available(InstanceServerSwitch::Kind, 2, [
        'account.read', 'file.ensure', 'http.probe', 'incus.instance.read', 'program.version.read',
        'systemd.manager.ensure', 'systemd.unit.read', 'systemd.unit.restart',
    ], [
        'file.ensure.guest_stopped', 'http.probe.at', 'http.probe.body', 'systemd.manager.ensure_force_at',
        'systemd.unit.read_guest_processes', 'systemd.unit.restart_guest_members',
    ]), 'switch_capabilities');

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
fact($data['kind'] === InstanceServerSwitch::Kind && $data['status'] === 'succeeded' && $data['id'] === $operation->id, 'operation_terminal');
fact($result['switch'] === 'switched' && $result['container_server'] === 'conn' && $result['server_version'] === $guest['version'], 'public_result');
fact($operation->lock_key === null, 'fence_released');
fact(DB::table('instance_runtimes')->where('instance_id', $guest['id'])->value('container_server') === 'conn', 'runtime_server');
$evidence = [
    'operation_id' => $operation->id,
    'product_run_id' => $run,
    'http_status' => 202,
    'result' => $result,
    'elapsed_ms' => (int) file_get_contents($base.'/terminal.ms') - (int) file_get_contents($base.'/accepted.ms'),
    'image_fingerprint' => $guest['image'],
    'checks' => ['owner_verified' => true, 'terminal_projection' => true, 'runtime_server' => true, 'fence_released' => true],
];
if ($owner === 'rust') {
    $steps = DB::table('operation_engine_steps')->where('operation_id', $operation->id)->get()->keyBy('name');
    foreach (['server-processes', 'server-account', 'server-version', 'switch-drop-in', 'reload-server-manager', 'restart-server'] as $name) {
        fact($steps->get($name)?->status === 'done' && $steps->get($name)?->node_id === 2, 'expected_step');
    }
    fact($steps->contains(static fn ($row): bool => str_starts_with($row->name, 'descriptor-') && $row->status === 'done'), 'descriptor_read');
    $evidence['orders'] = $steps->filter(static fn ($row): bool => $row->first_order_expires_ms !== null)->count();
    $evidence['reads'] = $steps->filter(static fn ($row): bool => $row->first_order_expires_ms === null)->count();
}
echo json_encode($evidence, JSON_THROW_ON_ERROR), "\n";
