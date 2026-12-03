<?php

declare(strict_types=1);

use App\Actions\Instances\UpdateInstanceEnvironmentAction;
use App\Domain\Instances\Environment\ContainerConnectionEnvironment;
use App\Domain\Instances\InstanceContainer;
use App\Infrastructure\Swamp\SwampScheduleWorkflows;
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
        'instance_bridge' => $id === 2 ? '10.253.1.0/24' : null,
    ]));
    $gateway = $createNode(1, 'fixture-gateway', '10.45.0.1');
    $gateway->roles()->create(['role' => 'gateway', 'status' => 'active']);
    $gateway->roles()->create(['role' => 'swamp', 'status' => 'active']);
    $node = $createNode(2, 'fixture-app-dev', '10.45.0.2');
    $node->roles()->create(['role' => 'app-dev', 'status' => 'active']);
    $node->accessibleNodes()->attach($node);
    $project = Project::withoutEvents(static fn () => Project::query()->forceCreate([
        'name' => 'Connection proof', 'slug' => 'connection-proof', 'code' => 'CEP', 'type' => 'laravel-app',
        'php_version' => '8.5', 'root' => 'public',
        'repository_url' => 'https://example.invalid/proof', 'repository_identity' => 'example.invalid/proof',
        'default_branch' => 'main',
    ]));
    $instance = Instance::withoutEvents(static fn () => Instance::query()->forceCreate([
        'id' => $guest['id'], 'project_id' => $project->id, 'node_id' => $node->id, 'name' => 'default',
        'checkout_path' => '/home/orbit/apps/connection-proof/default', 'root' => '.', 'status' => 'active',
        'branch' => 'main', 'source_layout' => 'checkout', 'first_setup_pending' => false,
        'provisioning_step' => 'active', 'source_is_laravel' => false,
    ]));
    InstanceRuntime::query()->create([
        'instance_id' => $instance->id, 'node_id' => $node->id,
        'incus_project' => $guest['project'], 'container_name' => $guest['guest'],
        'bridge_address' => '10.253.1.240', 'runtime_version' => 'proof', 'agent_version' => 'proof', 'power_state' => 'running',
    ]);
    $value = trim(file_get_contents($base.'/keys/env-value'));
    app(UpdateInstanceEnvironmentAction::class)->execute($instance, 'PROOF_CONNECTION', $value);
    fact($instance->refresh()->environment_pending_keys === ['PROOF_CONNECTION'], 'pending_key');
    $intent = app(InstanceContainer::class)->intent($instance, $instance->runtime()->sole());
    fact($intent['web_config'] !== null && $intent['php'] === '/opt/orbit-runtime/current/php/8.5/bin/php'
        && ! isset($intent['proxy_environment']), 'scope');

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
    fact(app(RustReceiptPlan::class)->available(ContainerConnectionEnvironment::Kind, 2,
        ['account.read', 'incus.acl.read', 'incus.acl.ensure', 'incus.bridge_endpoint.ensure', 'ufw.rule.list',
            'ufw.ensure_rule', 'file.line.ensure', 'dotenv.ensure', 'systemd.unit.read', 'systemd.unit.ensure', 'laravel.config.clear'],
        ['incus.acl.ensure_etag', 'ufw.ensure_rule_tuple', 'ufw.ensure_rule_fenced', 'file.line.ensure_at',
            'dotenv.ensure_guest_report', 'systemd.unit.read_effective', 'systemd.unit.ensure_try_restart_at']), 'connection_capabilities');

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
fact($data['kind'] === ContainerConnectionEnvironment::Kind && $data['status'] === 'succeeded' && $data['id'] === $operation->id, 'operation_terminal');
fact($result['environment']['status'] === 'changed' && $result['environment']['written'] === ['PROOF_CONNECTION']
    && $result['environment']['added'] === [] && $result['environment']['kept'] === [] && $result['environment']['unchanged'] === []
    && $result['network'] === ['egress_added' => 0, 'firewall' => 0] && $result['restarted'] === ['orbit-frankenphp.service'], 'result_scope');
$instance = Instance::query()->findOrFail($guest['id']);
fact($instance->environment_owned_keys === ['PROOF_CONNECTION'] && $instance->environment_pending_keys === null, 'key_ownership');
$value = trim(file_get_contents($base.'/keys/env-value'));
fact(! str_contains(file_get_contents($base.'/terminal.json').file_get_contents($base.'/accepted.json')
    .json_encode($operation->input, JSON_THROW_ON_ERROR), $value), 'value_private');
if ($owner === 'php') {
    app(SwampScheduleWorkflows::class)->deleteSecret('orbit-control-inputs', 'instance-environment-'.$operation->id);
}
fact(glob($base.'/source/swamp/.swamp/secrets/local_encryption/orbit-control-inputs/*.enc') === [], 'vault_staging_absent');
$evidence = [
    'operation_id' => $operation->id,
    'product_run_id' => $run,
    'http_status' => 202,
    'result' => $result,
    'elapsed_ms' => (int) file_get_contents($base.'/terminal.ms') - (int) file_get_contents($base.'/accepted.ms'),
    'checks' => ['owner_verified' => true, 'terminal_projection' => true, 'key_ownership' => true, 'private_values' => true, 'vault_staging_absent' => true],
];
if ($owner === 'rust') {
    $steps = DB::table('operation_engine_steps')->where('operation_id', $operation->id)->get()->keyBy('name');
    fact($steps->isNotEmpty() && $steps->every(static fn ($row): bool => $row->node_id === 2 && $row->status === 'done'), 'signed_receipts');
    foreach (['edit-environment', 'environment-clear-cache', 'environment-restart-0'] as $name) {
        fact($steps->has($name), 'expected_step');
    }
    fact(! str_contains(json_encode($steps, JSON_THROW_ON_ERROR), $value), 'private_receipts');
    $evidence['orders'] = $steps->count();
}
echo json_encode($evidence, JSON_THROW_ON_ERROR), "\n";
