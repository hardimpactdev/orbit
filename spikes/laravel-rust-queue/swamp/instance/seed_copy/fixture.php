<?php

declare(strict_types=1);

use App\Domain\Operations\OperationStatus;
use App\Domain\Proof\ProofSeeds;
use App\Jobs\Operations\ReconcileSwampOperations;
use App\Models\Operation;
use App\Models\ProofSeed;
use Illuminate\Contracts\Console\Kernel;
use Illuminate\Support\Facades\DB;

[$script, $base, $phase, $fixture] = $argv;
if (preg_match('/\Ap1-[a-f0-9]{16}\z/', $fixture) !== 1 || $base !== "/home/orbit/mig-seed-copy-$fixture") {
    throw new RuntimeException('Invalid fixture path');
}
chdir("$base/source/apps/gateway");
require 'vendor/autoload.php';
$app = require 'bootstrap/app.php';
$app->make(Kernel::class)->bootstrap();
set_exception_handler(static function (Throwable $failure): never {
    fprintf(STDERR, "Fixture %s at line %d\n", $failure::class, $failure->getLine());
    exit(1);
});

function requireFact(bool $condition, string $check): void
{
    if (! $condition) {
        fwrite(STDERR, "fixture-check: $check\n");
        throw new RuntimeException($check);
    }
}

requireFact(config('database.default') === 'sqlite' && DB::connection()->getDatabaseName() === "$base/gateway.sqlite", 'private_database');
$hex = substr($fixture, 3);
$commit = $hex.$hex.'01234567';
$targetId = 1000000000 + (int) hexdec(substr($hex, 0, 7));
$source = "seed-copy-$fixture";
$kind = ProofSeeds::Kind;

switch ($phase) {
    case 'seed':
        requireFact(! DB::table('nodes')->exists() && ! DB::table('instances')->exists(), 'empty_fixture');
        DB::table('nodes')->insert([
            'id' => 1,
            'name' => 'proof-gateway',
            'status' => 'active',
            'wireguard_ip' => '127.0.0.1',
            'public_ssh_host' => '127.0.0.1',
        ]);
        foreach ([2 => ['dev', '10.45.0.2'], $targetId => ['prod', '10.45.0.3']] as $id => [$leg, $address]) {
            [$hostType, $hostKey] = explode(' ', trim(file_get_contents("$base/keys/$leg-host.pub")), 3);
            DB::table('nodes')->insert([
                'id' => $id,
                'name' => 'proof-'.$leg,
                'status' => 'active',
                'wireguard_ip' => $address,
                'public_ssh_host' => $address,
                'ssh_host_key_type' => $hostType,
                'ssh_host_key' => $hostKey,
                'ssh_host_fingerprint' => 'SHA256:'.rtrim(base64_encode(hash('sha256', base64_decode($hostKey, true), true)), '='),
                'user' => 'orbit',
                'settings' => json_encode(['ci' => ['places' => 1]], JSON_THROW_ON_ERROR),
                'seed_sender_id' => $leg === 'prod' ? 2 : null,
                'instance_bridge' => $leg === 'dev' ? '10.253.1.0/24' : '10.253.2.0/24',
            ]);
        }
        DB::table('node_roles')->insert([
            ['node_id' => 1, 'role' => 'gateway', 'status' => 'active'],
            ['node_id' => 1, 'role' => 'swamp', 'status' => 'active'],
            ['node_id' => 2, 'role' => 'app-dev', 'status' => 'active'],
            ['node_id' => $targetId, 'role' => 'ci-runner', 'status' => 'active'],
        ]);
        DB::table('projects')->insert([
            'id' => config('proof.project'),
            'name' => 'Seed fixture',
            'slug' => 'seed-fixture',
            'code' => 'SED',
            'repository_url' => 'https://example.invalid/proof-seed',
            'repository_identity' => 'example.invalid/proof-seed',
        ]);
        DB::table('instances')->insert([
            'id' => 1,
            'node_id' => 2,
            'project_id' => config('proof.project'),
            'name' => 'default',
            'branch' => 'main',
            'checkout_path' => "/home/orbit/apps/$source",
            'status' => 'active',
            'provisioning_step' => 'active',
        ]);
        DB::table('instance_runtimes')->insert([
            'instance_id' => 1,
            'node_id' => 2,
            'incus_project' => 'orbit-instances-nested',
            'container_name' => $source,
            'bridge_address' => '10.253.1.2',
            'runtime_version' => 'fixture',
            'agent_version' => 'fixture',
            'power_state' => 'stopped',
            'seed_commit' => $commit,
            'seed_taken_at' => now(),
            'inner_volume' => "$source-inner",
        ]);
        requireFact(app(ProofSeeds::class)->source()?->instance_id === 1, 'seed_source');
        requireFact(array_map(static fn ($node) => $node->id, app(ProofSeeds::class)->targets()) === [$targetId], 'seed_target');
        break;

    case 'admit':
        requireFact(app(ProofSeeds::class)->source()?->instance_id === 1, 'admission_seed_source');
        requireFact(array_map(static fn ($node) => $node->id, app(ProofSeeds::class)->targets()) === [$targetId], 'admission_seed_target');
        $operation = app(ProofSeeds::class)->admit('node_converge', node: $targetId);
        requireFact($operation !== null, 'operation_created');
        requireFact($operation->kind === $kind && $operation->input['targets'] === [$targetId], 'admitted_target');
        echo $operation->id, "\n";
        break;

    case 'settle':
        $app->call([new ReconcileSwampOperations, 'handle']);
        break;

    case 'observe':
        $operation = Operation::query()->where('kind', $kind)->sole();
        $seed = ProofSeed::query()->sole();
        $public = json_decode(file_get_contents("$base/terminal.json"), true, flags: JSON_THROW_ON_ERROR)['data'];
        $owner = trim(file_get_contents("$base/owner"));
        $run = $operation->state['swamp_run_id'] ?? '';
        requireFact($public['id'] === $operation->id && $public['kind'] === $kind && $public['target_id'] === 1
            && $public['status'] === 'succeeded' && $public['result'] === $operation->result, 'public_projection');
        requireFact($owner === 'rust' ? $run === 'engine-'.$operation->id
            : preg_match('/\A[a-f0-9-]{36}\z/', $run) === 1, 'operation_worker');
        requireFact($operation->status->value === 'succeeded', 'operation_succeeded');
        requireFact($operation->result === ['holder' => ProofSeeds::Holder, 'passed' => [$targetId], 'failed' => []], 'result_projection');
        requireFact($seed->operation_id === $operation->id && $seed->node_id === $targetId && $seed->commit === $commit
            && $seed->holder === ProofSeeds::Holder && $seed->taken_at->toIso8601String() === $operation->input['taken_at'], 'seed_projection');
        requireFact(! Operation::query()->where('lock_key', ProofSeeds::holdKey(1))->whereIn('status', OperationStatus::openValues())->exists(), 'seed_hold_released');
        echo json_encode(['operation_id' => $operation->id, 'operation_succeeded' => true, 'seed_projected' => true, 'seed_hold_released' => true], JSON_THROW_ON_ERROR), "\n";
        break;

    default:
        throw new RuntimeException('Unknown fixture phase');
}
