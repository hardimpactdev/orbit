<?php

declare(strict_types=1);

use App\Domain\Instances\InstanceRuntimePowerState;
use App\Domain\Nodes\RoleName;
use App\Domain\WebSocket\WebSocketRegistry;
use App\Infrastructure\Engine\GatewayBus;
use App\Infrastructure\Engine\NatsCredentials;
use App\Infrastructure\WebSocket\NativeWebSocketCredentialManager;
use App\Infrastructure\WebSocket\WebSocketDnsTarget;
use App\Jobs\Operations\ReconcileSwampOperations;
use App\Models\DatabaseConnection;
use App\Models\Instance;
use App\Models\InstanceRuntime;
use App\Models\Node;
use App\Models\Project;
use App\Models\Route;
use App\Models\WebSocketRuntime;
use Illuminate\Contracts\Console\Kernel;
use Illuminate\Support\Str;

require 'vendor/autoload.php';
$app = require 'bootstrap/app.php';
$app->make(Kernel::class)->bootstrap();

[$script, $mode, $dir, $id] = $argv;
if ($mode === 'schedule-ready') {
    if (! app(App\Infrastructure\Engine\RustEngineWorker::class)->supportsLocalPlan('schedule.container.r1')) {
        fwrite(STDERR, "Schedule fixture worker plan unavailable\n");
        exit(1);
    }
    if (! app(App\Infrastructure\Engine\EngineBus::class)->supportsNodePlan(2, ['incus.instance.read', 'file.ensure', 'systemd.unit.ensure'], ['systemd.unit.ensure_at'])) {
        fwrite(STDERR, "Schedule fixture executor report unavailable\n");
        exit(1);
    }
    exit;
}
if ($mode === 'reconcile-native') {
    $app->call([new ReconcileSwampOperations, 'handle']);
    exit;
}
if ($mode === 'nats-seed') {
    file_put_contents("$dir/nats-seed", NatsCredentials::newSeed());
    exit;
}
if ($mode === 'nats-config') {
    $config = GatewayBus::config() ?? throw new RuntimeException('Private bus configuration unavailable.');
    file_put_contents("$dir/nats.conf", str_replace('/var/lib/nats', "$dir/jetstream", $config));
    file_put_contents("$dir/nats-worker", GatewayBus::gatewaySeed());
    exit;
}
if ($mode === 'keys') {
    $power = sodium_crypto_sign_keypair();
    file_put_contents("$dir/signing", base64_encode(sodium_crypto_sign_secretkey($power)));
    file_put_contents("$dir/public", base64_encode(sodium_crypto_sign_publickey($power))."\n");
    exit;
}
if ($mode === 'websocket') {
    DatabaseConnection::query()->create(['slug' => 'power-valkey', 'driver' => 'redis', 'node_id' => 1,
        'host' => '127.0.0.1', 'port' => 16379]);
    $node = Node::query()->findOrFail(1);
    $node->roles()->firstOrCreate(['role' => RoleName::WebSocket], ['status' => 'active']);
    app(NativeWebSocketCredentialManager::class)->ensure($node);
    $version = app(WebSocketRegistry::class)->version();
    WebSocketRuntime::query()->where('node_id', 1)->firstOrFail()->update([
        'state' => 'serving', 'boot_id' => (string) Str::uuid(), 'reported_at' => now(),
        'epoch' => $version['epoch'], 'applied_revision' => max(1, $version['revision']),
    ]);
    app(WebSocketDnsTarget::class)->markServing(1);
    $credential = app(NativeWebSocketCredentialManager::class)->current();
    if ($credential === null) {
        throw new RuntimeException('The fixture Gateway did not resolve its local WebSocket tenant.');
    }
    file_put_contents("$dir/websocket.json", json_encode(['id' => $credential->appId, 'key' => $credential->appKey, 'secret' => $credential->appSecret], JSON_THROW_ON_ERROR));
    exit;
}

$hostKey = explode(' ', trim(file_get_contents($dir."/host.pub")), 3)[1];
$fingerprint = 'SHA256:'.rtrim(base64_encode(hash('sha256', base64_decode($hostKey, true), true)), '=');
$stopped = is_file("$dir/address");
$bridge = $stopped ? trim(file_get_contents("$dir/address")) : '10.253.99.2';
$node = static fn (int $id, string $address): Node => Node::withoutEvents(static fn (): Node => Node::query()->forceCreate([
    'id' => $id, 'name' => $id === 1 ? 'sleep-gateway' : 'sleep-app-dev',
    'status' => 'active', 'platform' => 'linux', 'architecture' => 'x86_64',
    'wireguard_ip' => $address, 'public_ssh_host' => $address, 'user' => $stopped && $id === 2 ? 'root' : 'orbit',
    'ssh_host_key_type' => 'ssh-ed25519', 'ssh_host_key' => $hostKey, 'ssh_host_fingerprint' => $fingerprint,
    'instance_bridge' => $id === 2 ? ($stopped ? '10.253.1.0/24' : '10.253.99.0/24') : null,
    'settings' => ['apps' => ['path' => '/home/orbit/apps']],
]));
$gateway = $node(1, '127.0.0.1');
$gateway->roles()->create(['role' => RoleName::Gateway, 'status' => 'active']);
$native = is_dir($dir.'/native');
if ($native || $stopped) {
    $gateway->roles()->create(['role' => RoleName::Swamp, 'status' => 'active']);
}
$node(2, '127.0.0.2')->roles()->create(['role' => RoleName::AppDev, 'status' => 'active']);
$project = Project::withoutEvents(static fn (): Project => Project::query()->forceCreate([
    'name' => 'Sleep fixture', 'slug' => 'sleep-fixture', 'code' => 'SLP',
    'type' => $native ? 'node-package' : 'laravel-app', 'php_version' => $native ? null : '8.5',
    'repository_url' => $native ? 'https://127.0.0.1:18443/source.git' : 'https://github.com/orbit-fixture/sleep.git',
    'default_branch' => 'main', 'root' => '.', 'source_facts_captured_at' => now(),
]));
$instance = Instance::query()->forceCreate(['id' => (int) $id, 'node_id' => 2, 'project_id' => $project->id, 'name' => $native ? 'default' : 'power-proof',
    'checkout_path' => $native ? '/srv/workspace' : "/home/orbit/$id", 'root' => '.', 'status' => 'active', 'provisioning_step' => 'active', 'first_setup_pending' => false]);
InstanceRuntime::query()->create(['instance_id' => $instance->id, 'node_id' => 2, 'incus_project' => 'orbit-instances',
    'container_name' => "instance-$id", 'bridge_address' => $bridge, 't3_port' => null,
    'runtime_version' => 'fixture', 'agent_version' => 'fixture', 'power_state' => InstanceRuntimePowerState::Running]);
if ($native) {
    require $dir.'/native/native-fixture.php';
    exit;
}
$route = Route::query()->create(['kind' => 'app', 'project_id' => $project->id, 'node_id' => 2, 'provenance' => 'explicit',
    'publication' => 'private', 'domain' => 'power-fixture.test', 'status' => 'pending']);
$route->targets()->create(['instance_id' => $instance->id, 'position' => 0]);
$route->update(['status' => 'active', 'sites_published' => true]);
