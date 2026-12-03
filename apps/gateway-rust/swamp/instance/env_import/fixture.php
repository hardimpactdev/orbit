<?php

declare(strict_types=1);

use App\Domain\Engine\MachineBus;
use App\Infrastructure\Engine\NatsCredentials;
use App\Jobs\Operations\ReconcileSwampOperations;
use App\Models\InstanceEnvironmentValue;
use App\Models\Operation;
use Illuminate\Contracts\Console\Kernel;
use Illuminate\Support\Facades\DB;

[$script, $base, $phase] = $argv;
chdir($base.'/source/apps/gateway');
require 'vendor/autoload.php';
$app = require 'bootstrap/app.php';
$app->make(Kernel::class)->bootstrap();

function requireFact(bool $condition, string $check): void
{
    if (! $condition) {
        fwrite(STDERR, "fixture-check: {$check}\n");
        throw new RuntimeException($check);
    }
}

requireFact(config('database.default') === 'sqlite' && config('database.connections.sqlite.database') === $base.'/gateway.sqlite', 'private_database');
[, $owner] = file($base.'/case', FILE_IGNORE_NEW_LINES);
$sealed = $owner === 'rust' && ! is_file($base.'/native-plan');
if ($phase === 'bus-keys') {
    requireFact($owner === 'rust', 'rust_bus');
    $account = NatsCredentials::newSeed();
    $user = NatsCredentials::userSeed($account, 'gateway');
    $public = NatsCredentials::publicKey($user);
    $relay = NatsCredentials::publicKey(NatsCredentials::userSeed($account, 'gateway-relay'));
    $keys = sodium_crypto_sign_keypair();
    file_put_contents($base.'/keys/nats-account', $account);
    file_put_contents($base.'/keys/nats-worker', $user);
    file_put_contents($base.'/keys/executor', base64_encode(sodium_crypto_sign_secretkey($keys)));
    file_put_contents($base.'/keys/executor.pub', base64_encode(sodium_crypto_sign_publickey($keys))."\n");
    file_put_contents($base.'/nats.conf', <<<CONF
        listen: 127.0.0.1:4222
        jetstream: { store_dir: "{$base}/jetstream" }
        authorization: {
          users: [{nkey: "{$public}"}, {nkey: "{$relay}"}, {user: "fixture-executor", password: "unused"}]
        }
        no_auth_user: "fixture-executor"
        CONF);
    return;
}

if ($phase === 'capabilities') {
    $bus = app(MachineBus::class);
    for ($try = 0; $try < 60; $try++) {
        if (in_array('file.read_sealed_guard', $bus->nodeFeatures(2), true)
            && array_diff(['account.read', 'file.read'], $bus->nodeActions(2)) === []) {
            return;
        }
        usleep(250_000);
    }
    throw new RuntimeException('worker_capability_missing');
}

$old = trim(file_get_contents($base.'/keys/preexisting'));
if ($phase === 'seed') {
    [$hostType, $hostKey] = explode(' ', trim(file_get_contents($base.'/keys/host.pub')));
    DB::table('nodes')->insert([
        ['id' => 1, 'name' => 'proof-gateway', 'status' => 'active', 'public_ssh_host' => 'localhost', 'wireguard_ip' => '127.0.0.1', 'ssh_host_key_type' => null, 'ssh_host_key' => null],
        ['id' => 2, 'name' => 'proof-target', 'status' => 'active', 'public_ssh_host' => 'localhost', 'wireguard_ip' => '127.0.0.2', 'ssh_host_key_type' => $hostType, 'ssh_host_key' => $hostKey],
    ]);
    if ($owner === 'rust') {
        DB::table('nodes')->where('id', 2)->update(['user' => 'orbit']);
    }
    if ($owner === 'rust') {
        DB::table('nodes')->insert([
            ['id' => 3, 'name' => 'proof-inactive', 'status' => 'failed', 'public_ssh_host' => 'localhost', 'wireguard_ip' => '127.0.0.3'],
            ['id' => 4, 'name' => 'proof-no-access', 'status' => 'active', 'public_ssh_host' => 'localhost', 'wireguard_ip' => '127.0.0.4'],
        ]);
    }
    DB::table('node_roles')->insert([
        ['node_id' => 1, 'role' => 'gateway', 'status' => 'active'],
        ['node_id' => 1, 'role' => 'swamp', 'status' => 'active'],
        ['node_id' => 2, 'role' => 'app-dev', 'status' => 'active'],
    ]);
    DB::table('projects')->insert(['id' => 1, 'name' => 'Proof project', 'slug' => 'proof-project', 'code' => 'MIG', 'repository_url' => 'https://example.invalid/proof', 'repository_identity' => 'example.invalid/proof']);
    DB::table('instances')->insert(['id' => 1, 'project_id' => 1, 'node_id' => 2, 'name' => 'proof-instance',
        'checkout_path' => $base.'/checkout', 'branch' => 'main', 'source_is_laravel' => false, 'status' => 'active', 'provisioning_step' => 'active']);
    InstanceEnvironmentValue::query()->create(['instance_id' => 1, 'env_key' => 'PROOF_EXISTING', 'env_value' => $old]);
    if (is_file($base.'/native-plan')) {
        InstanceEnvironmentValue::query()->create(['instance_id' => 1, 'env_key' => 'PROOF_IMPORTED', 'env_value' => $old]);
    }
    touch($base.'/seeded');
    return;
}

if ($phase === 'websocket') {
    $node = App\Models\Node::query()->create([
        'id' => 5, 'name' => 'proof-reverb', 'status' => 'active', 'public_ssh_host' => 'localhost', 'wireguard_ip' => '127.0.0.9',
    ]);
    $node->roles()->firstOrCreate(['role' => App\Domain\Nodes\RoleName::WebSocket], ['status' => 'active']);
    App\Models\DatabaseConnection::query()->create([
        'slug' => 'fixture-reverb-valkey', 'driver' => 'redis', 'node_id' => $node->id, 'host' => '127.0.0.9', 'port' => 16379,
    ]);
    $manager = app(App\Infrastructure\WebSocket\NativeWebSocketCredentialManager::class);
    $manager->ensure($node);
    $version = app(App\Domain\WebSocket\WebSocketRegistry::class)->version();
    App\Models\WebSocketRuntime::query()->where('node_id', $node->id)->firstOrFail()->update([
        'state' => 'serving', 'boot_id' => (string) Illuminate\Support\Str::uuid(), 'reported_at' => now(),
        'epoch' => $version['epoch'], 'applied_revision' => max(1, $version['revision']),
    ]);
    app(App\Infrastructure\WebSocket\WebSocketDnsTarget::class)->markServing($node->id);
    $tenant = $manager->current();
    requireFact($tenant !== null, 'websocket_tenant_available');
    file_put_contents($base.'/keys/reverb-tenant', json_encode(
        ['id' => $tenant->appId, 'key' => $tenant->appKey, 'secret' => $tenant->appSecret],
        JSON_THROW_ON_ERROR,
    ));
    return;
}

if ($phase === 'settle') {
    $app->call([new ReconcileSwampOperations, 'handle']);
    return;
}

requireFact($phase === 'observe', 'phase');
$terminal = file_get_contents($base.'/terminal.json');
$data = json_decode($terminal, true, flags: JSON_THROW_ON_ERROR)['data'];
$operation = Operation::query()->sole();
$run = $operation->state['swamp_run_id'] ?? '';
requireFact($sealed ? $run === 'engine-'.$operation->id
    : preg_match('/\A[a-f0-9-]{36}\z/', $run) === 1, 'product_run');
requireFact($data['id'] === $operation->id && $data['kind'] === 'instance.env_import' && $data['status'] === 'succeeded' && $data['target_id'] === 1, 'terminal_identity');
$checkout = $base.'/checkout/.env';
$imported = trim(explode('=', file_get_contents($checkout), 2)[1]);
$rows = InstanceEnvironmentValue::query()->where('instance_id', 1)->get()->keyBy('env_key');
$privateVault = $base.'/source/swamp/.swamp/secrets/local_encryption/orbit-control-inputs';
$checks = [
    'public_result_matches' => $data['result'] === ['instance_id' => 1, 'operation' => 'import', 'changed' => true, 'key_count' => 2],
    'vault_copy_absent' => ($sealed || is_file($privateVault.'/.key'))
        && glob($privateVault.'/*.enc') === [],

    'owned_regular_file' => is_file($checkout) && ! is_link($checkout) && fileowner($checkout) === posix_geteuid(),
    'file_digest_unchanged' => hash_file('sha256', $checkout) === trim(file_get_contents($base.'/source.digest')),
    'stored_value_encrypted' => $rows['PROOF_IMPORTED']->env_value === $imported && ! str_contains($rows['PROOF_IMPORTED']->getRawOriginal('env_value'), $imported),
    'existing_value_preserved' => $rows->count() === 2 && $rows['PROOF_EXISTING']->env_value === $old,
    'public_results_value_free' => ! str_contains($terminal.file_get_contents($base.'/accepted.json'), $imported) && ! str_contains($terminal, $old),
    'staging_absent' => glob('/tmp/orbit-env-import-'.$run.'*') === [],
];
require $base.'/public-checks.php';
if ($owner === 'rust') {
    $replay = json_decode(file_get_contents($base.'/replay.json'), true, flags: JSON_THROW_ON_ERROR)['data'];
    $checks += publicInstanceChecks($base, $operation, 'instance.env_import', 'environment/import', 'validation.failed');
    $checks['idempotent_replay'] = $replay['id'] === $operation->id;
    if (! $sealed) {
        $checks['native_operation_froze_replace'] = $operation->input['replace'] === true && ! isset($operation->state['engine']);
    }
}
if ($sealed) {
    $outcome = $operation->state['engine']['instance_outcome'] ?? [];
    $checks['owner_bound_at_public_admission'] = ($operation->state['engine']['owner'] ?? null) === 'rust'
        && ($operation->state['engine']['instance_plan'] ?? null) === 'instance.env_import.host';
    $checks['guarded_read_confirmed'] = ($outcome['read_orders'] ?? null) === 2
        && ($outcome['sha256'] ?? null) === hash_file('sha256', $checkout);
    $checks['sealed_ranges_removed'] = ! array_key_exists('sealed_ranges', $outcome);
}
foreach ($checks as $check => $passed) {
    requireFact($passed, $check);
}
echo json_encode([
    'operation_id' => $operation->id,
    'product_run_id' => $run,
    'http_status' => 202,
    'public_result' => $data['result'],
    ...($sealed ? ['point_reads' => $outcome['read_orders']] : []),
    'accepted_to_terminal_ms' => (int) file_get_contents($base.'/terminal.ms') - (int) file_get_contents($base.'/accepted.ms'),
    'checks' => $checks,
    ...(is_file($base.'/reverb-runtime') ? ['reverb' => instanceReverbProof($base, $operation)] : []),
], JSON_THROW_ON_ERROR), "\n";
