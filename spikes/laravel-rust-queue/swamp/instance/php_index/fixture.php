<?php

declare(strict_types=1);

use App\Models\Operation;
use Illuminate\Contracts\Console\Kernel;
use Illuminate\Support\Facades\DB;

[, $base, $phase] = $argv;
chdir($base.'/source/apps/gateway');
require 'vendor/autoload.php';
$app = require 'bootstrap/app.php';
$app->make(Kernel::class)->bootstrap();

function requireIndexFact(bool $passed, string $check): void
{
    if (! $passed) {
        fwrite(STDERR, "fixture-check: {$check}\n");
        throw new RuntimeException($check);
    }
}

requireIndexFact(config('database.default') === 'sqlite' && config('database.connections.sqlite.database') === $base.'/gateway.sqlite', 'private_database');
$id = (int) file_get_contents($base.'/index-instance');
$commit = trim(file_get_contents($base.'/index-seed'));
requireIndexFact($id >= 1600000000 && preg_match('/\A[a-f0-9]{40}\z/', $commit) === 1, 'fixture_identity');
$owner = file($base.'/case', FILE_IGNORE_NEW_LINES)[1] ?? '';
if ($phase === 'capabilities') {
    app(\App\Infrastructure\Engine\EngineBus::class)->ensureNode(2);
    $bus = app(\App\Domain\Engine\MachineBus::class);
    for ($try = 0; $try < 80; $try++) {
        if (in_array('phpactor.index.ensure', $bus->nodeActions(2), true)
            && in_array('git.worktree.index_flags', $bus->nodeFeatures(2), true)) {
            touch($base.'/index-capabilities-ready');

            return;
        }
        usleep(250_000);
    }
    throw new RuntimeException('worker_capability_missing');
}

if ($phase === 'ownership') {
    $accepted = json_decode(file_get_contents($base.'/accepted.json'), true, flags: JSON_THROW_ON_ERROR);
    $operation = Operation::query()->findOrFail($accepted['operation']);
    if ($owner === 'rust' && data_get($operation->state, 'engine.owner') !== 'rust') {
        fwrite(STDERR, "fixture-check: stock_owner\n");
        exit(1);
    }

    return;
}

if ($phase === 'seed') {
    DB::table('nodes')->where('id', 2)->update(['user' => 'root', 'instance_bridge' => '10.211.43.0/24']);
    DB::table('projects')->where('id', 1)->update(['type' => 'laravel-app', 'php_version' => '8.5', 'default_branch' => 'main', 'root' => 'public']);
    DB::table('instances')->insert(['id' => $id, 'project_id' => 1, 'node_id' => 2, 'name' => 'default', 'checkout_path' => '/srv/workspace',
        'branch' => 'main', 'source_is_laravel' => true, 'status' => 'active', 'provisioning_step' => 'active', 'selected_php_version' => '8.5']);
    DB::table('instance_runtimes')->insert(['instance_id' => $id, 'node_id' => 2, 'incus_project' => 'orbit-instances',
        'container_name' => 'instance-'.$id, 'bridge_address' => '10.211.43.2', 'runtime_version' => 'fixture', 'agent_version' => 'fixture',
        'power_state' => 'running', 'seed_commit' => $commit, 'seed_taken_at' => now()->subMinutes(5)]);

    return;
}

requireIndexFact($phase === 'observe', 'phase');
$accepted = json_decode(file_get_contents($base.'/accepted.json'), true, flags: JSON_THROW_ON_ERROR);
$operation = Operation::query()->findOrFail($accepted['operation']);
$result = $operation->result;
$runtime = DB::table('instance_runtimes')->where('instance_id', $id)->sole();
$run = $operation->state['swamp_run_id'] ?? '';
$checks = [
    'stock_owner' => $owner === 'rust'
        ? $run === 'engine-'.$operation->id && data_get($operation->state, 'engine.owner') === 'rust'
        : preg_match('/\A[a-f0-9-]{36}\z/', $run) === 1,
    'stock_terminal_status' => $operation->kind === 'instance.php_index' && $operation->target_id === $id && $operation->status->value === 'succeeded',
    'exact_seed_commit' => $operation->input['seed_commit'] === $commit && $runtime->seed_commit === $commit,
    'seed_record_updated' => strtotime($runtime->seed_taken_at) >= $operation->created_at->getTimestamp(),
    'seed_digest_projected' => ($result['seed_agent_digest'] ?? null) === $runtime->seed_agent_digest,
    'index_seed_promoted' => ($operation->result['seed_promoted'] ?? null) === true && ! isset($operation->result['php_index_skipped']),
    'guest_checks' => getenv('PROOF_INDEX_GUEST_CHECKS') === '1',
];
foreach ($checks as $check => $passed) {
    requireIndexFact($passed, $check);
}
echo json_encode([
    'operation_id' => $operation->id, 'product_run_id' => $run,
    'result' => $result,
    'executor_steps' => $owner === 'rust' ? DB::table('operation_engine_steps')->where('operation_id', $operation->id)
        ->get(['name', 'action', 'status', 'sends'])->all() : [],
    'accepted_to_terminal_ms' => (int) file_get_contents($base.'/terminal.ms') - (int) file_get_contents($base.'/accepted.ms'),
    'checks' => $checks,
], JSON_THROW_ON_ERROR), "\n";
