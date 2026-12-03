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
    touch($base.'/seeded');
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
requireFact($owner === 'rust' ? $run === 'engine-'.$operation->id
    : preg_match('/\A[a-f0-9-]{36}\z/', $run) === 1, 'product_run');
requireFact($data['id'] === $operation->id && $data['kind'] === 'instance.env_import' && $data['status'] === 'succeeded' && $data['target_id'] === 1, 'terminal_identity');
$checkout = $base.'/checkout/.env';
$imported = trim(explode('=', file_get_contents($checkout), 2)[1]);
$rows = InstanceEnvironmentValue::query()->where('instance_id', 1)->get()->keyBy('env_key');
$privateVault = $base.'/source/swamp/.swamp/secrets/local_encryption/orbit-control-inputs';
$checks = [
    'public_result_matches' => $data['result'] === ['instance_id' => 1, 'operation' => 'import', 'changed' => true, 'key_count' => 2],
    'vault_copy_absent' => ($owner === 'rust' || is_file($privateVault.'/.key'))
        && glob($privateVault.'/*.enc') === [],

    'owned_regular_file' => is_file($checkout) && ! is_link($checkout) && fileowner($checkout) === posix_geteuid(),
    'file_digest_unchanged' => hash_file('sha256', $checkout) === trim(file_get_contents($base.'/source.digest')),
    'stored_value_encrypted' => $rows['PROOF_IMPORTED']->env_value === $imported && ! str_contains($rows['PROOF_IMPORTED']->getRawOriginal('env_value'), $imported),
    'existing_value_preserved' => $rows->count() === 2 && $rows['PROOF_EXISTING']->env_value === $old,
    'public_results_value_free' => ! str_contains($terminal.file_get_contents($base.'/accepted.json'), $imported) && ! str_contains($terminal, $old),
    'staging_absent' => glob('/tmp/orbit-env-import-'.$run.'*') === [],
];
if ($owner === 'rust') {
    $replay = json_decode(file_get_contents($base.'/replay.json'), true, flags: JSON_THROW_ON_ERROR)['data'];
    $accepted = json_decode(file_get_contents($base.'/accepted.json'), true, flags: JSON_THROW_ON_ERROR);
    $rpc = json_decode(file_get_contents($base.'/mcp-replay.json'), true, flags: JSON_THROW_ON_ERROR);
    $mcp = json_decode($rpc['result']['content'][0]['text'], true, flags: JSON_THROW_ON_ERROR);
    $checks['mcp_replays_same_operation'] = ($mcp['poll']['tool'] ?? null) === 'operation-show'
        && ($mcp['operation']['id'] ?? null) === $operation->id
        && ($mcp['operation']['kind'] ?? null) === 'instance.env_import';
    $requests = [$accepted['meta']['request_id'], $mcp['meta']['request_id']];
    foreach (['unknown', 'inactive', 'no-access', 'invalid', 'outage', 'rollback'] as $name) {
        $response = json_decode(file_get_contents($base.'/'.$name.'.json'), true, flags: JSON_THROW_ON_ERROR);
        $headers = file_get_contents($base.'/'.$name.'.headers');
        requireFact(preg_match('/^X-Orbit-Request-Id: ([-a-z0-9]+)\r?$/im', $headers, $matches) === 1, 'request_id_'.$name);
        $requests[] = $matches[1];
        if ($name === 'rollback') {
            $checks['php_switchback_replays_same_operation'] = $response['data']['id'] === $operation->id;
        } else {
            $code = match ($name) {
                'unknown', 'inactive' => 'peer.identity_unknown',
                'no-access' => 'node_access.required',
                'invalid' => 'validation.failed',
                'outage' => 'instance.gateway_unavailable',
            };
            $checks[str_replace('-', '_', $name).'_error'] = $response['error']['code'] === $code;
        }
    }
    $checks['one_activity_per_request'] = count(array_unique($requests)) === count($requests)
        && array_all($requests, static fn (string $id): bool => DB::table('activity_log')->where('request_id', $id)->count() === 1);
    $checks['rust_served_http_and_mcp'] = substr_count(
        file_get_contents($base.'/instance.log'),
        'family-ingress ["POST","/api/v1/instances/1/environment/import","127.0.0.1",202]',
    ) === 3;
    $outcome = $operation->state['engine']['instance_outcome'] ?? [];
    $checks['idempotent_replay'] = $replay['id'] === $operation->id;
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
    ...($owner === 'rust' ? ['point_reads' => $outcome['read_orders']] : []),
    'accepted_to_terminal_ms' => (int) file_get_contents($base.'/terminal.ms') - (int) file_get_contents($base.'/accepted.ms'),
    'checks' => $checks,
], JSON_THROW_ON_ERROR), "\n";
