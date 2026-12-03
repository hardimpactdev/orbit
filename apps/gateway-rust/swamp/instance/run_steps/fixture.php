<?php

declare(strict_types=1);

use App\Infrastructure\Engine\NatsCredentials;
use App\Models\Operation;
use Illuminate\Contracts\Console\Kernel;
use Illuminate\Support\Facades\DB;

[$script, $base, $phase] = $argv;
chdir($base.'/source/apps/gateway');
require 'vendor/autoload.php';
$app = require 'bootstrap/app.php';
$app->make(Kernel::class)->bootstrap();

function check(bool $condition, string $message): void
{
    if (! $condition) {
        fwrite(STDERR, "fixture-check: {$message}\n");
        exit(1);
    }
}

check(config('database.default') === 'sqlite' && config('database.connections.sqlite.database') === $base.'/gateway.sqlite', 'private_database');
[, $owner] = file($base.'/case', FILE_IGNORE_NEW_LINES);
$native = is_file($base.'/native-plan');
if ($phase === 'seed') {
    DB::table('nodes')->where('id', 2)->update(['user' => 'orbit']);
    DB::table('instances')->where('id', 1)->update([
        'first_setup_pending' => true, 'failed_step' => 'setup', 'error_code' => 'instance.setup_step_failed',
    ]);

    if ($native) {
        DB::table('project_lifecycle_steps')->insert([
            'project_id' => 1, 'phase' => 'setup', 'position' => 1, 'name' => 'proof',
            'command' => 'printf setup-proof > setup-proof.txt', 'timeout_seconds' => 30,
        ]);
    }

    return;
}

if ($phase === 'bus-keys') {
    $seed = NatsCredentials::newSeed();
    $worker = NatsCredentials::userSeed($seed, 'gateway');
    $relay = NatsCredentials::userSeed($seed, 'gateway-relay');
    file_put_contents($base.'/keys/nats-account', $seed);
    file_put_contents($base.'/keys/nats-worker', $worker);
    $users = implode(', ', array_map(static fn (string $key): string => '{ nkey: '.NatsCredentials::publicKey($key).' }', [$worker, $relay]));
    file_put_contents($base.'/nats.conf', "host: 127.0.0.1\nport: 4222\njetstream { store_dir: {$base}/jetstream }\nauthorization { users: [{$users}] }\n");

    return;
}

$operation = Operation::query()->sole();
check($operation->kind === 'instance.run_steps' && count($operation->input['steps']) === ($native ? 1 : 0), 'setup_steps_admitted');

check($phase === 'observe', 'phase');
$terminal = json_decode(file_get_contents($base.'/terminal.json'), true, flags: JSON_THROW_ON_ERROR)['data'];
$instance = DB::table('instances')->where('id', 1)->sole();
$run = $operation->state['swamp_run_id'] ?? '';
$result = $terminal['result'];
ksort($result);
$checks = [
    'public_identity_and_status' => $terminal['id'] === $operation->id && $terminal['kind'] === 'instance.run_steps'
        && $terminal['target_id'] === 1 && $terminal['status'] === 'succeeded',
    'public_result_matches' => $result === ['instance_id' => 1, 'no_op' => ! $native, 'outcome' => 'succeeded'],
    'setup_state_cleared' => (int) $instance->first_setup_pending === 0 && $instance->failed_step === null && $instance->error_code === null,
    'checkout_unchanged' => hash_file('sha256', $base.'/checkout/.env') === trim(file_get_contents($base.'/source.digest')),
    'no_machine_steps' => ! DB::table('operation_engine_steps')->where('operation_id', $operation->id)->exists(),
    'setup_steps_match' => $native
        ? is_file($base.'/checkout/setup-proof.txt') && file_get_contents($base.'/checkout/setup-proof.txt') === 'setup-proof'
        : ! array_filter($terminal['steps'], fn (array $step): bool => str_starts_with($step['name'], 'Run the setup steps-')),
    'owner_matches' => $owner === 'rust' && ! $native
        ? $run === 'engine-'.$operation->id && ($operation->state['engine']['finished_ms'] ?? 0) > 0
        : preg_match('/\A[a-f0-9-]{36}\z/', $run) === 1,
];
require $base.'/public-checks.php';
if ($owner === 'rust') {
    $checks += publicInstanceChecks($base, $operation, 'instance.run_steps', 'setup', 'http.404');
    $checks['owner_bound_at_public_admission'] = $native
        ? ! isset($operation->state['engine'])
        : ($operation->state['engine']['owner'] ?? null) === 'rust'
            && ($operation->state['engine']['local_plan'] ?? null) === 'instance.run_steps.empty_setup';
}
foreach ($checks as $name => $passed) {
    check($passed, $name);
}
echo json_encode([
    'operation_id' => $operation->id,
    'product_run_id' => $run,
    'http_status' => 202,
    'result' => $terminal['result'],
    'accepted_to_terminal_ms' => (int) file_get_contents($base.'/terminal.ms') - (int) file_get_contents($base.'/accepted.ms'),
    'checks' => $checks,
    ...(is_file($base.'/reverb-runtime') ? ['reverb' => instanceReverbProof($base, $operation)] : []),
], JSON_THROW_ON_ERROR), "\n";
