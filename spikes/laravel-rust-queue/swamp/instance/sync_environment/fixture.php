<?php

declare(strict_types=1);

use App\Domain\NodeFacts\NodeFactKind;
use App\Infrastructure\AgentView\CacheAgentStateView;
use App\Infrastructure\Swamp\SwampScheduleWorkflows;
use App\Models\Instance;
use App\Models\InstanceEnvironmentValue;
use App\Models\NodeFact;
use App\Models\Operation;
use Illuminate\Contracts\Console\Kernel;
use Illuminate\Support\Facades\DB;

[, $base, $phase] = $argv;
chdir($base.'/source/apps/gateway');
require 'vendor/autoload.php';
$app = require 'bootstrap/app.php';
$app->make(Kernel::class)->bootstrap();

function requireSyncFact(bool $passed, string $check): void
{
    if (! $passed) {
        fwrite(STDERR, "fixture-check: {$check}\n");
        throw new RuntimeException($check);
    }
}

requireSyncFact(config('database.default') === 'sqlite' && config('database.connections.sqlite.database') === $base.'/gateway.sqlite', 'private_database');
$env = $base.'/checkout/.env';
$group = posix_getgrnam('orbit-env');
requireSyncFact(is_array($group), 'existing_environment_group');
$value = trim(file_get_contents($base.'/keys/preexisting'));
$expected = hash('sha256', "PROOF_IMPORTED=\"{$value}\"\n");

if ($phase === 'seed') {
    $host = explode(' ', trim(file_get_contents($base.'/keys/host.pub')))[1];
    DB::table('nodes')->where('id', 2)->update([
        'user' => 'orbit',
        'platform' => 'linux',
        'ssh_host_fingerprint' => 'SHA256:'.rtrim(base64_encode(hash('sha256', base64_decode($host, true), true)), '='),
    ]);
    InstanceEnvironmentValue::query()->where('instance_id', 1)->delete();
    InstanceEnvironmentValue::query()->create(['instance_id' => 1, 'env_key' => 'PROOF_IMPORTED', 'env_value' => $value]);
    NodeFact::query()->create([
        'node_id' => 2,
        'kind' => NodeFactKind::EnvKeys,
        'subject' => $env,
        'digest' => hash('sha256', 'PROOF_IMPORTED'),
        'data' => ['kind' => 'regular', 'keys' => ['PROOF_IMPORTED'], 'testing_tracked' => false],
        'observed_at' => now(),
        'received_at' => now(),
    ]);
    requireSyncFact(hash_file('sha256', $env) !== $expected, 'change_required');

    return;
}

if ($phase === 'presence') {
    $view = app(CacheAgentStateView::class);
    $view->putSubscriber(true, true, 1);
    $view->putNode(2, [], null, 1, CacheAgentStateView::now(), null);

    return;
}

requireSyncFact($phase === 'observe', 'phase');
$operation = Operation::query()->sole();
$terminalJson = file_get_contents($base.'/terminal.json');
$terminal = json_decode($terminalJson, true, flags: JSON_THROW_ON_ERROR)['data'];
$result = $terminal['result'];
$plan = $operation->input['direct_environment'];
$instance = Instance::query()->findOrFail(1);
$run = $operation->state['swamp_run_id'] ?? '';
$vault = $base.'/source/swamp/.swamp/secrets/local_encryption/orbit-control-inputs';
app(SwampScheduleWorkflows::class)->deleteSecret('orbit-control-inputs', 'instance-environment-'.$operation->id);
$checks = [
    'public_identity_and_status' => $terminal['id'] === $operation->id && $terminal['kind'] === 'instance.sync_environment'
        && $terminal['target_id'] === 1 && $terminal['status'] === 'succeeded',
    'stock_owner' => preg_match('/\A[a-f0-9-]{36}\z/', $run) === 1,
    'exact_render' => $plan['sha256'] === $expected && hash_file('sha256', $env) === $expected,
    'owned_regular_file' => is_file($env) && ! is_link($env) && fileowner($env) === posix_geteuid()
        && filegroup($env) === $group['gid'] && (fileperms($env) & 0777) === 0640,
    'fixture_vault_copy_removed' => is_file($vault.'/.key') && glob($vault.'/*.enc') === [],
    'no_testing_file' => ! file_exists($base.'/checkout/.env.testing') && $result['testing_status'] === null && $result['test_database'] === null,
    'changed_file' => $result['changed'] === true && $result['environment_changed'] === true,
    'development_without_refresh' => $result['runtime_refresh'] === 'skipped_development' && $result['restarted_process_ids'] === [],
    'key_only_projection' => $result['keys'] === ['PROOF_IMPORTED'] && $result['key_count'] === 1
        && $instance->environment_owned_keys === ['PROOF_IMPORTED']
        && ! str_contains($terminalJson.file_get_contents($base.'/accepted.json'), $value),
];
foreach ($checks as $check => $passed) {
    requireSyncFact($passed, $check);
}
echo json_encode([
    'operation_id' => $operation->id,
    'product_run_id' => $run,
    'http_status' => 202,
    'result' => $result,
    'accepted_to_terminal_ms' => (int) file_get_contents($base.'/terminal.ms') - (int) file_get_contents($base.'/accepted.ms'),
    'checks' => $checks,
], JSON_THROW_ON_ERROR), "\n";
