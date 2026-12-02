<?php

declare(strict_types=1);

use App\Domain\Engine\Engine;
use App\Domain\Operations\OperationStatus;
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
if ($phase === 'seed') {
    DB::table('nodes')->where('id', 2)->update(['user' => 'orbit']);
    DB::table('instances')->where('id', 1)->update([
        'first_setup_pending' => true, 'failed_step' => 'setup', 'error_code' => 'instance.setup_step_failed',
    ]);

    return;
}

$operation = Operation::query()->sole();
check($operation->kind === 'instance.run_steps' && $operation->input['steps'] === [], 'empty_setup_admitted');

if ($phase === 'bind') {
    check($owner === 'rust' && $operation->status === OperationStatus::Queued
        && ! isset($operation->state['swamp_run_id']), 'queued_and_unbound');
    // Bind only this fixture's queued PHP admission. The public family stays on PHP.
    $now = (int) (microtime(true) * 1000);
    $operation->forceFill(['state' => [
        'swamp_run_id' => 'engine-'.$operation->id,
        'engine' => [
            'owner' => 'rust', 'local_plan' => 'instance.run_steps.empty_setup',
            'start_pending' => true, 'admitted_ms' => $now,
            'deadline_ms' => $now + 60_000, 'budget_seconds' => 60,
        ],
    ]])->save();

    return;
}

if ($phase === 'deliver') {
    check($owner === 'rust', 'rust_delivery');
    $app->make(Engine::class)->onEvent(trim(file_get_contents($base.'/start-subject')), ['operation' => $operation->id]);

    return;
}

check($phase === 'observe', 'phase');
$terminal = json_decode(file_get_contents($base.'/terminal.json'), true, flags: JSON_THROW_ON_ERROR)['data'];
$instance = DB::table('instances')->where('id', 1)->sole();
$run = $operation->state['swamp_run_id'] ?? '';
$result = $terminal['result'];
ksort($result);
$checks = [
    'public_identity_and_status' => $terminal['id'] === $operation->id && $terminal['kind'] === 'instance.run_steps'
        && $terminal['target_id'] === 1 && $terminal['status'] === 'succeeded',
    'public_result_matches' => $result === ['instance_id' => 1, 'no_op' => true, 'outcome' => 'succeeded'],
    'setup_state_cleared' => (int) $instance->first_setup_pending === 0 && $instance->failed_step === null && $instance->error_code === null,
    'checkout_unchanged' => hash_file('sha256', $base.'/checkout/.env') === trim(file_get_contents($base.'/source.digest')),
    'no_machine_steps' => ! DB::table('operation_engine_steps')->where('operation_id', $operation->id)->exists(),
    'no_member_executed' => ! array_filter($terminal['steps'], fn (array $step): bool => str_starts_with($step['name'], 'Run the setup steps-')),
    'owner_matches' => $owner === 'rust'
        ? $run === 'engine-'.$operation->id && ($operation->state['engine']['finished_ms'] ?? 0) > 0
        : preg_match('/\A[a-f0-9-]{36}\z/', $run) === 1,
];
if ($owner === 'rust') {
    $first = json_decode(file_get_contents($base.'/delivery-1.json'), true, flags: JSON_THROW_ON_ERROR);
    $second = json_decode(file_get_contents($base.'/delivery-2.json'), true, flags: JSON_THROW_ON_ERROR);
    $checks['duplicate_delivery_is_stable'] = $first['data'] === $second['data'];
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
], JSON_THROW_ON_ERROR), "\n";
