<?php

declare(strict_types=1);

use App\Infrastructure\Swamp\SwampScheduleWorkflows;
use App\Infrastructure\Engine\GatewayBus;
use App\Infrastructure\Engine\NatsCredentials;
use App\Infrastructure\Engine\RustReceiptPlan;
use App\Domain\Instances\Deployment\RustRetainedRollback;
use App\Jobs\Operations\ReconcileSwampOperations;
use App\Models\Instance;
use App\Models\InstanceDeployment;
use App\Models\InstanceEnvironmentValue;
use App\Models\Node;
use App\Models\Operation;
use App\Models\Process;
use App\Models\Project;
use App\Models\Route;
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
    fwrite(STDERR, "rollback fixture {$phase}: {$check} at line {$failure->getLine()}\n");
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
    $makeNode = static fn (int $id, string $name, string $ip): Node => Node::withoutEvents(static fn () => Node::query()->forceCreate([
        'id' => $id, 'name' => $name, 'user' => 'orbit', 'status' => 'active', 'wireguard_ip' => $ip,
        'public_ssh_host' => $ip, 'platform' => 'linux', 'architecture' => 'x86_64',
        'ssh_host_key_type' => $type, 'ssh_host_key' => $key, 'ssh_host_fingerprint' => $fingerprint,
    ]));
    $gateway = $makeNode(1, 'fixture-gateway', '10.45.0.1');
    $gateway->roles()->create(['role' => 'gateway', 'status' => 'active']);
    $gateway->roles()->create(['role' => 'swamp', 'status' => 'active']);
    $node = $makeNode($guest['node_id'], 'fixture-app-prod', '10.45.0.3');
    $node->roles()->create(['role' => 'app-prod', 'status' => 'active']);
    $node->accessibleNodes()->attach($node);
    $project = Project::withoutEvents(static fn () => Project::query()->forceCreate([
        'name' => 'Retained release proof', 'slug' => 'retained-release-proof', 'code' => 'RRP', 'type' => 'node-package',
        'repository_url' => 'https://github.com/orbit-proof/retained-release.git', 'repository_identity' => 'github.com/orbit-proof/retained-release',
        'default_branch' => 'main', 'root' => 'public', 'php_version' => '8.5', 'is_laravel' => false, 'source_facts_captured_at' => now(),
    ]));
    $instance = Instance::withoutEvents(static fn () => Instance::query()->forceCreate([
        'id' => $guest['id'], 'project_id' => $project->id, 'node_id' => $node->id, 'name' => 'production',
        'status' => 'active', 'provisioning_step' => 'active', 'branch' => 'main', 'source_is_laravel' => false,
        'root' => '.', 'checkout_path' => '/srv/workspace/current',
        'production_release' => ['live' => $guest['live'], 'old' => $guest['old'], 'artifact' => $guest['live_artifact']],
    ]));
    InstanceEnvironmentValue::query()->create([
        'instance_id' => $instance->id, 'env_key' => 'APP_NAME', 'env_value' => 'Retained release proof',
    ]);
    $route = Route::withoutEvents(static fn () => Route::query()->forceCreate([
        'project_id' => $project->id, 'node_id' => $node->id, 'provenance' => 'explicit',
        'publication' => 'private', 'domain' => $guest['domain'], 'status' => 'pending',
    ]));
    $instance->routes()->attach($route->id, ['position' => 0]);
    $route->update(['status' => 'active']);
    Process::withoutEvents(static fn () => Process::query()->forceCreate([
        'id' => 1, 'owner_type' => Instance::MorphAlias, 'owner_id' => $instance->id,
        'name' => 'worker', 'runtime' => 'systemd', 'working_directory' => $instance->checkout_path,
        'runtime_config' => ['command' => ['/usr/bin/sleep', 'infinity']], 'desired_state' => 'running',
        'restart_policy' => 'always', 'status' => 'active',
    ]));

    return;
}

if ($phase === 'check-fixture') {
    $instance = Instance::query()->findOrFail($guest['id']);
    fact($instance->placedOnAppProd() && $instance->production_release['live'] === $guest['live'], 'retained_fixture');

    return;
}

if ($phase === 'settle') {
    $app->call([new ReconcileSwampOperations, 'handle']);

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
    fact(app(RustRetainedRollback::class)->available($guest['node_id']), 'rollback_capabilities');

    return;
}

if ($phase === 'cleanup') {
    $operation = Operation::query()->first();
    if ($owner === 'php' && $operation !== null) {
        app(SwampScheduleWorkflows::class)->deleteSecret('orbit-control-inputs', 'production-release-operation-'.$operation->id);
    }

    return;
}

fact($phase === 'observe', 'phase');
$operation = Operation::query()->sole();
$data = json_decode(file_get_contents($base.'/terminal.json'), true, flags: JSON_THROW_ON_ERROR)['data'];
$run = $operation->state['swamp_run_id'] ?? '';
fact($owner === 'rust' ? RustReceiptPlan::owns($operation) && $run === 'engine-'.$operation->id
    : preg_match('/\A[a-f0-9-]{36}\z/', $run) === 1, 'worker_owner');
$result = $data['result'];
fact($data['kind'] === 'instance.rollback' && $data['status'] === 'succeeded' && $data['id'] === $operation->id, 'operation_terminal');
fact($result['commit'] === $guest['old'] && $result['selected_release'] === substr($guest['old'], 0, 12), 'public_result');
fact($operation->lock_key === null, 'fence_released');
$history = InstanceDeployment::query()->findOrFail($result['deployment_id']);
fact($history->instance_id === $guest['id'] && $history->commit === $guest['old'] && $history->status === 'succeeded', 'rollback_history');
$instance = Instance::query()->findOrFail($guest['id']);
fact($instance->production_release['live'] === $guest['old'] && $instance->production_release['old'] === $guest['live'], 'release_projection');
$evidence = [
    'operation_id' => $operation->id, 'product_run_id' => $run, 'http_status' => 202,
    'elapsed_ms' => (int) file_get_contents($base.'/terminal.ms') - (int) file_get_contents($base.'/accepted.ms'),
    'result' => ['commit' => $result['commit'], 'selected_release' => $result['selected_release']],
    'checks' => ['owner_verified' => true, 'terminal_projection' => true, 'rollback_history' => true, 'fence_released' => true],
];
if ($owner === 'rust') {
    $steps = DB::table('operation_engine_steps')->where('operation_id', $operation->id)->get();
    $orders = $steps->whereNotNull('first_order_expires_ms');
    $reads = $steps->whereNull('first_order_expires_ms')->whereNotNull('first_sent_ms');
    fact($orders->isNotEmpty() && $reads->isNotEmpty()
        && $steps->every(fn ($step) => $step->status === 'done' && $step->node_id === $guest['node_id']), 'signed_steps');
    $orderMilestones = ['publish-release', 'stop-live-worker-0', 'start-retained-worker-0', 'inventory-published', 'park-previous-release'];
    $readMilestones = [
        'retained-php-extensions', 'retained-public-probe-0', 'drain-send-queue-0',
        'final-inventory', 'final-selector', 'final-selected-guest', 'final-upstream',
    ];
    fact(collect($orderMilestones)->diff($orders->pluck('name'))->isEmpty(), 'signed_release_order_milestones');
    fact(collect($readMilestones)->diff($reads->pluck('name'))->isEmpty(), 'signed_release_read_milestones');
    $evidence['orders'] = $orders->count();
    $evidence['reads'] = $reads->count();
    $evidence['signed_release_order_milestones'] = $orderMilestones;
    $evidence['signed_release_read_milestones'] = $readMilestones;
}
echo json_encode($evidence, JSON_THROW_ON_ERROR);
