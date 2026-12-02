<?php

declare(strict_types=1);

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
        throw new RuntimeException($check);
    }
}

requireFact(config('database.default') === 'sqlite' && config('database.connections.sqlite.database') === $base.'/gateway.sqlite', 'private_database');
$old = trim(file_get_contents($base.'/keys/preexisting'));
if ($phase === 'seed') {
    [$hostType, $hostKey] = explode(' ', trim(file_get_contents($base.'/keys/host.pub')));
    DB::table('nodes')->insert([
        ['id' => 1, 'name' => 'proof-gateway', 'status' => 'active', 'public_ssh_host' => 'localhost', 'wireguard_ip' => '127.0.0.1', 'ssh_host_key_type' => null, 'ssh_host_key' => null],
        ['id' => 2, 'name' => 'proof-target', 'status' => 'active', 'public_ssh_host' => 'localhost', 'wireguard_ip' => '127.0.0.2', 'ssh_host_key_type' => $hostType, 'ssh_host_key' => $hostKey],
    ]);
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
requireFact(preg_match('/\A[a-f0-9-]{36}\z/', $run) === 1, 'product_swamp_run');
requireFact($data['id'] === $operation->id && $data['kind'] === 'instance.env_import' && $data['status'] === 'succeeded' && $data['target_id'] === 1, 'terminal_identity');
$checkout = $base.'/checkout/.env';
$imported = trim(explode('=', file_get_contents($checkout), 2)[1]);
$rows = InstanceEnvironmentValue::query()->where('instance_id', 1)->get()->keyBy('env_key');
$privateVault = $base.'/source/swamp/.swamp/secrets/local_encryption/orbit-control-inputs';
$checks = [
    'public_result_matches' => $data['result'] === ['instance_id' => 1, 'operation' => 'import', 'changed' => true, 'key_count' => 2],
    'vault_copy_removed' => is_file($privateVault.'/.key') && glob($privateVault.'/*.enc') === [],

    'owned_regular_file' => is_file($checkout) && ! is_link($checkout) && fileowner($checkout) === posix_geteuid(),
    'file_digest_unchanged' => hash_file('sha256', $checkout) === trim(file_get_contents($base.'/source.digest')),
    'stored_value_encrypted' => $rows['PROOF_IMPORTED']->env_value === $imported && ! str_contains($rows['PROOF_IMPORTED']->getRawOriginal('env_value'), $imported),
    'existing_value_preserved' => $rows->count() === 2 && $rows['PROOF_EXISTING']->env_value === $old,
    'public_results_value_free' => ! str_contains($terminal.file_get_contents($base.'/accepted.json'), $imported) && ! str_contains($terminal, $old),
    'staging_absent' => glob('/tmp/orbit-env-import-'.$run.'*') === [],
];
foreach ($checks as $check => $passed) {
    requireFact($passed, $check);
}
echo json_encode([
    'operation_id' => $operation->id,
    'product_run_id' => $run,
    'http_status' => 202,
    'accepted_to_terminal_ms' => (int) file_get_contents($base.'/terminal.ms') - (int) file_get_contents($base.'/accepted.ms'),
    'checks' => $checks,
], JSON_THROW_ON_ERROR), "\n";
