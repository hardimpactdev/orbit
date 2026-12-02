<?php

declare(strict_types=1);

use App\Actions\Operations\ExpireOperationAction;
use App\Domain\Engine\Engine;
use App\Domain\Engine\MachineBus;
use App\Domain\Engine\NodeReadBus;
use App\Domain\Nodes\RustWorkerKnownHosts;
use App\Infrastructure\Swamp\PendingSshHostKey;
use App\Infrastructure\Swamp\SwampCommandStep;
use App\Jobs\Operations\ReconcileSwampOperations;
use App\Jobs\Operations\StartAdmittedSwampRun;
use App\Models\Node;
use App\Models\Operation;
use App\Models\OperationEngineStep;
use Illuminate\Support\Facades\Artisan;
use Illuminate\Support\Facades\Bus;
use Illuminate\Support\Facades\DB;
use Illuminate\Support\Facades\Http;

beforeEach(function (): void {
    $database = tempnam(sys_get_temp_dir(), 'first-pin-db-');
    $this->scopeFile = tempnam(sys_get_temp_dir(), 'first-pin-scope-');
    config(['database.connections.sqlite.database' => $database, 'orbit.rust_engine_socket' => '/test/engine.sock']);
    DB::purge('sqlite');
    $this->beforeApplicationDestroyed(function () use ($database): void {
        DB::purge('sqlite');
        unlink($database);
        unlink($this->scopeFile);
    });
    expect(Artisan::call('migrate', ['--force' => true]))->toBe(0);

    $newNode = static fn (string $name, string $address, array $pin = []): Node => Node::withoutEvents(fn (): Node => Node::query()->create([
        'name' => $name, 'platform' => 'linux', 'status' => 'active', 'wireguard_ip' => $address,
        'public_ssh_host' => $address, 'user' => 'orbit', ...$pin,
    ]));
    $this->workerNode = $newNode('worker', '10.44.0.10', ['ssh_host_key_type' => 'ssh-ed25519', 'ssh_host_key' => 'worker-public',
        'ssh_host_fingerprint' => 'SHA256:worker']);
    $this->workerNode->forceFill(['agent_secret_hash' => str_repeat('a', 64)])->saveQuietly();
    $this->workerNode->roles()->create(['role' => 'gateway', 'status' => 'active']);
    $swamp = $this->workerNode->roles()->create(['role' => 'swamp', 'status' => 'active']);
    $host = $this->workerNode->roles()->create(['role' => 'app-dev', 'status' => 'active']);
    $this->pinNode = $newNode('pin', '10.44.0.2');
    $this->pendingNode = $newNode('pending', '10.44.0.11', ['ssh_host_key_type' => 'ssh-ed25519', 'ssh_host_key' => 'pending-public']);
    $bytes = pack('N', 11).'ssh-ed25519'.pack('N', 32).str_repeat('p', 32);
    $this->pin = ['host' => $this->pinNode->wireguard_ip, 'type' => 'ssh-ed25519', 'value' => base64_encode($bytes)];
    $this->fingerprint = 'SHA256:'.rtrim(base64_encode(hash('sha256', $bytes, binary: true)), '=');
    $this->url = "/api/v1/nodes/{$this->pinNode->id}/ssh-host-key";
    $this->withServerVariables(['REMOTE_ADDR' => $this->workerNode->wireguard_ip]);
    $public = str_repeat('r', 32);
    $this->scope = [
        'scope' => RustWorkerKnownHosts::Plan, 'pin_node_id' => $this->pinNode->id, 'caller_node_id' => $this->workerNode->id,
        'worker_id' => $this->workerNode->id, 'worker_ip' => $this->workerNode->wireguard_ip, 'worker_fingerprint' => 'SHA256:worker',
        'swamp_role_id' => $swamp->id, 'host_role_id' => $host->id, 'writer_watermark' => 0, 'expires_ms' => Engine::nowMs() + 120_000,
        'path' => '/home/orbit/.ssh/known_hosts', 'account' => 'orbit', 'group' => 'orbit', 'uid' => 1001, 'gid' => 1002,
        'file_identity_verified' => true, 'native_writers_settled' => true, 'exclusive_worker_and_repo' => true,
        'previous_digest' => hash('sha256', "previous\n"), 'signer_sha256' => hash('sha256', $public),
    ];
    file_put_contents($this->scopeFile, json_encode($this->scope, JSON_THROW_ON_ERROR));
    config(['orbit.rust_worker_known_hosts' => ['pin_node_id' => $this->pinNode->id, 'caller_node_id' => $this->workerNode->id,
        'scope_file' => $this->scopeFile], 'orbit.executor.public_keys' => [base64_encode($public)]]);

    $store = stat($database);
    $this->worker = ['receipt_plans' => [RustWorkerKnownHosts::Plan], 'signer_sha256' => $this->scope['signer_sha256'],
        'store' => ['device' => $store['dev'], 'inode' => $store['ino']]];
    $this->reads = $this->mock(NodeReadBus::class);
    Bus::fake();
});

it('binds exact stock bytes and both steps in the pin writer and publishes after the outer commit', function (): void {
    Http::fake(['*/engine/local-plans' => Http::response($this->worker)]);
    $this->reads->shouldReceive('capabilities')->once()->with($this->workerNode->id,
        Mockery::on(fn (float $deadline): bool => $deadline <= hrtime(true) / 1e9 + 1))->andReturn([
            'actions' => ['file.ensure', 'file.read'], 'features' => [],
        ]);
    $start = null;
    $this->mock(MachineBus::class)->shouldReceive('publishStart')->once()->andReturnUsing(function (int $id) use (&$start): void {
        expect(DB::transactionLevel())->toBe(0);
        $start = $id;
    });
    $operation = DB::transaction(function () use (&$start): Operation {
        app(PendingSshHostKey::class)->during($this->pendingNode->id, fn () => $this->postJson($this->url, $this->pin))
            ->assertOk()->assertJsonPath('data.id', $this->pinNode->id)->assertJsonPath('data.ssh_host_fingerprint', $this->fingerprint);
        expect($start)->toBeNull()->and($this->pinNode->refresh()->ssh_host_key)->toBe($this->pin['value']);

        return Operation::query()->where('kind', RustWorkerKnownHosts::Kind)->sole();
    });
    $bytes = "10.44.0.10 ssh-ed25519 worker-public\n10.44.0.2 ssh-ed25519 {$this->pin['value']}\n";
    expect($start)->toBe($operation->id)->and($operation->operation_version)->toBe(1)
        ->and($operation->node_id)->toBe($this->workerNode->id)->and($operation->target_id)->toBe($this->workerNode->id)
        ->and($operation->input['intent'])->toBe([
            'control_node_id' => $this->workerNode->id, 'known_hosts_content' => $bytes, 'digest' => hash('sha256', $bytes),
        ])
        ->and($operation->triggered_by)->toBe('node-pins')->and($operation->request_id)->toBeNull()
        ->and($operation->idempotency_key)->toBeNull()->and($operation->state['engine']['owner'])->toBe('rust')
        ->and($operation->state['engine']['start_pending'])->toBeTrue()
        ->and($operation->state['engine']['deadline_ms'])->toBe($this->scope['expires_ms'])
        ->and(Engine::requiresReceipt($operation))->toBeTrue()->and($operation->lock_key)->toBe(Engine::fenceKey($operation))
        ->and($operation->state)->not->toHaveKey('swamp_start');
    expect(OperationEngineStep::query()->where('operation_id', $operation->id)->orderBy('id')->get()->map(
        fn (OperationEngineStep $step): array => [$step->name, $step->action, $step->target, $step->after, $step->success],
    )->all())->toBe([
        ['write-known-hosts', 'file.ensure', (string) $this->workerNode->id, [], 'applied'],
        ['verify-known-hosts', 'file.read', (string) $this->workerNode->id, ['write-known-hosts'], 'output'],
    ]);
    Bus::assertNotDispatched(StartAdmittedSwampRun::class);

    unlink($this->scopeFile);
    touch($this->scopeFile);
    $this->postJson($this->url, $this->pin)->assertOk()->assertJsonPath('data.ssh_host_fingerprint', $this->fingerprint);
    expect(Operation::query()->where('kind', RustWorkerKnownHosts::Kind)->count())->toBe(1);
    Http::assertSentCount(1);
});

it('refuses the selected pin before changing it when the scope or current writer is ineligible', function (string $guard): void {
    $worker = $this->worker;
    match ($guard) {
        'private file identity' => file_put_contents($this->scopeFile, json_encode([...$this->scope, 'file_identity_verified' => false], JSON_THROW_ON_ERROR)),
        'open Node Add' => Operation::query()->create(['kind' => 'node.add', 'target_type' => 'node', 'target_id' => $this->pinNode->id,
            'node_id' => $this->workerNode->id, 'input' => [], 'status' => 'running']),
        'writer after inspection' => Operation::query()->create(['kind' => 'node.add', 'target_type' => 'node', 'target_id' => $this->pinNode->id,
            'node_id' => $this->workerNode->id, 'input' => [], 'status' => 'succeeded']),
        'wrong store' => $worker['store']['inode']++,
        'wrong signer' => $worker['signer_sha256'] = str_repeat('0', 64),
        'other version' => config(['operation_versions' => [RustWorkerKnownHosts::Kind => ['current' => 2]]]),
        'no read capability' => $this->reads->shouldReceive('capabilities')->once()->andReturn(['actions' => ['file.ensure'], 'features' => []]),
        default => throw new LogicException('Unknown eligibility guard'),
    };
    Http::fake(['*/engine/local-plans' => Http::response($worker)]);
    $this->mock(MachineBus::class)->shouldNotReceive('publishStart');
    $this->postJson($this->url, $this->pin)->assertConflict()->assertJsonPath('error.code', 'node.worker_known_hosts_ineligible');
    expect($this->pinNode->refresh()->ssh_host_key)->toBeNull()
        ->and(Operation::query()->where('kind', RustWorkerKnownHosts::Kind)->exists())->toBeFalse();
    Bus::assertNotDispatched(StartAdmittedSwampRun::class);
})->with(['private file identity', 'open Node Add', 'writer after inspection', 'wrong store', 'wrong signer', 'other version', 'no read capability']);

it('rolls back the pin and bound work together and leaves other callbacks on Swamp', function (): void {
    Http::fake(['*/engine/local-plans' => Http::response($this->worker)]);
    $this->reads->shouldReceive('capabilities')->once()->andReturn(['actions' => ['file.ensure', 'file.read'], 'features' => []]);
    $this->mock(MachineBus::class)->shouldNotReceive('publishStart');
    DB::beginTransaction();
    try {
        $this->postJson($this->url, $this->pin)->assertOk();
        $this->assertDatabaseCount('operation_engine_steps', 2);
    } finally {
        DB::rollBack();
    }
    expect($this->pinNode->refresh()->ssh_host_key)->toBeNull();
    $this->assertDatabaseCount('operations', 0);
    $this->assertDatabaseCount('operation_engine_steps', 0);

    $this->pendingNode->update(['wireguard_ip' => '10.44.0.12']);
    $operation = Operation::query()->where('kind', RustWorkerKnownHosts::Kind)->sole();
    expect($operation->state['swamp_start']['workflow'])->toBe('operation-node-worker-known-hosts')
        ->and(Engine::owns($operation))->toBeFalse();
    Bus::assertDispatched(StartAdmittedSwampRun::class);
    Http::assertSentCount(1);
});

it('reconciles a lost start through the saved owner after selection is withdrawn', function (): void {
    Http::fake(['*/engine/local-plans' => Http::response($this->worker)]);
    $this->reads->shouldReceive('capabilities')->once()->andReturn(['actions' => ['file.ensure', 'file.read'], 'features' => []]);
    $bus = $this->mock(MachineBus::class);
    $bus->shouldReceive('publishStart')->once()->andThrow(new RuntimeException('test lost start'));
    $this->postJson($this->url, $this->pin)->assertOk();
    $operation = Operation::query()->where('kind', RustWorkerKnownHosts::Kind)->sole();
    config(['orbit.rust_worker_known_hosts.pin_node_id' => 0]);
    $bus->shouldReceive('nudge')->once()->with($operation->id, Mockery::pattern('/^nudge-\d+$/'));
    (new ReconcileSwampOperations)->settleOne($operation->id, app(SwampCommandStep::class), app(ExpireOperationAction::class));
    expect($operation->refresh()->state['engine']['start_pending'])->toBeTrue()->and($operation->lock_key)->not->toBeNull();
    Bus::assertNotDispatched(StartAdmittedSwampRun::class);
});
