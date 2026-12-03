<?php

declare(strict_types=1);

use App\Domain\Engine\MachineBus;
use App\Domain\Engine\NodeReadBus;
use App\Infrastructure\Engine\EngineBus;
use App\Infrastructure\Engine\RustReceiptPlan;
use App\Infrastructure\Engine\RustReceiptSettlement;
use App\Jobs\Operations\StartAdmittedSwampRun;
use App\Models\Cluster;
use App\Models\Node;
use App\Models\NodeRole;
use App\Models\Operation;
use Basis\Nats\Client;
use Basis\Nats\Message\Payload;
use Illuminate\Foundation\Testing\LazilyRefreshDatabase;
use Illuminate\Support\Facades\DB;
use Illuminate\Support\Facades\File;
use Illuminate\Support\Facades\Http;
use Illuminate\Support\Facades\Queue;
use Tests\Support\SwampNodeFixture;
use Tests\Support\TestOrbitHome;

uses(LazilyRefreshDatabase::class);

beforeEach(function (): void {
    $database = TestOrbitHome::scratch('cluster-router.sqlite');
    File::ensureDirectoryExists(dirname($database));
    touch($database);
    config([
        'orbit.rust_engine_socket' => '/test/engine.sock',
        'orbit.rust_receipt_plans' => ['cluster.router_set'],
        'orbit.executor.signing_key' => base64_encode(sodium_crypto_sign_secretkey(sodium_crypto_sign_keypair())),
        'swamp.ssh_public_key' => 'ssh-ed25519 '.base64_encode(pack('N', 11).'ssh-ed25519'.pack('N', 32).str_repeat('k', 32)).' control',
    ]);
    DB::connection()->setDatabaseName($database);
    $store = stat($database);
    Http::fake(['*/engine/local-plans' => Http::response([
        'plans' => ['cluster.router_set.r2'],
        'store' => ['device' => $store['dev'], 'inode' => $store['ino']],
    ])]);
    Queue::fake();
    $control = SwampNodeFixture::ensure();
    $this->cluster = Cluster::query()->create(['name' => 'fixture-cluster']);
    $this->router = Node::withoutEvents(fn (): Node => Node::query()->create([
        'name' => 'candidate', 'status' => 'active', 'platform' => 'linux', 'architecture' => 'x86_64',
        'cluster_id' => $this->cluster->id, 'wireguard_ip' => '10.44.0.17', 'public_ssh_host' => '192.0.2.17', 'user' => 'orbit',
        'ssh_host_fingerprint' => 'SHA256:test', 'ssh_host_key_type' => 'ssh-ed25519', 'ssh_host_key' => 'test-key',
    ]));
    $control->accessibleNodes()->attach($this->router);
    $this->withServerVariables(['REMOTE_ADDR' => $control->wireguard_ip]);
    $this->endpoint = "/api/v1/clusters/{$this->cluster->id}/router/{$this->router->id}";
    $this->keys = ['Idempotency-Key' => 'first-router'];
});

function routerSetExecutor(bool $allSources, bool $usablePackages = true): void
{
    $actions = ['account.read', 'file.read', 'apt.index_refresh', 'apt.candidates_install', 'package.read', 'file.download.ensure', 'ufw.rule.list'];
    $client = Mockery::mock(Client::class);
    $client->shouldReceive('dispatch')->andReturn(new Payload(json_encode([
        'actions' => $actions, 'node_targets' => $actions,
        'features' => $allSources ? ['file.read_content', 'apt.index_refresh_all_sources'] : ['file.read_content'],
    ], JSON_THROW_ON_ERROR)));
    app()->instance(EngineBus::class, new EngineBus(static fn (): Client => $client));

    $reads = test()->mock(NodeReadBus::class);
    $expectation = $reads->shouldReceive('readAll');
    if (! $allSources) {
        $expectation->never();

        return;
    }
    $expectation->once()->andReturnUsing(static function (int $node, array $orders) use ($usablePackages): array {
        $values = [
            ['content' => ['base64' => base64_encode("ID=ubuntu\nVERSION_CODENAME=resolute\n")]],
            ['present' => true, 'coordinate' => $usablePackages ? '99.0' : '1.0', 'held' => false],
            ['present' => true, 'coordinate' => '99.0', 'held' => false],
        ];

        return array_map(static fn ($order, $value, $action): array => [
            'status' => 'output', 'action' => $action, 'target' => (string) $node, 'operation' => $order->operation,
            'stdout' => json_encode($value, JSON_THROW_ON_ERROR),
        ], $orders, $values, ['file.read', 'package.read', 'package.read']);
    });
}

it('keeps Router preparation on PHP outside the selected executor and package scope', function (bool $allSources): void {
    routerSetExecutor($allSources, usablePackages: false);
    $id = $this->putJson($this->endpoint, [], $this->keys)->assertAccepted()->json('data.id');
    expect(RustReceiptPlan::owns(Operation::query()->findOrFail($id)))->toBeFalse();
    Queue::assertPushed(StartAdmittedSwampRun::class);
})->with([false, true]);

it('binds one Router worker, holds the Node through settlement and replays the terminal result', function (bool $succeeded): void {
    routerSetExecutor(true);
    $this->mock(MachineBus::class)->shouldReceive('publishStart')->once();
    $id = $this->putJson($this->endpoint, [], $this->keys)->assertAccepted()->json('data.id');
    $operation = Operation::query()->findOrFail($id);
    expect(RustReceiptPlan::owns($operation))->toBeTrue()
        ->and($operation->lock_key)->toBe('cluster_router:'.$this->cluster->id)
        ->and(data_get($operation->state, 'engine.receipt_plan.steps.refresh-apt.input'))->toBe(['source_list' => null])
        ->and(data_get($operation->state, 'engine.receipt_plan.steps.install-prerequisites.action'))->toBe('apt.candidates_install')
        ->and(DB::table('route_publication_holds')->where('operation_id', $id)->value('node_id'))->toBe($this->router->id);
    Queue::assertNotPushed(StartAdmittedSwampRun::class);
    $this->putJson($this->endpoint, [], ['Idempotency-Key' => 'competing-router'])
        ->assertConflict()->assertJsonPath('error.code', 'cluster.router_transition_conflict');
    $this->putJson($this->endpoint, [], $this->keys)->assertAccepted()->assertJsonPath('data.id', $id);

    $state = $operation->state;
    $now = now()->getTimestampMs();
    $state['engine'] = [...$state['engine'], 'started_ms' => $now - 1000, 'finished_ms' => $now, 'receipt_outcome' => [
        'status' => $succeeded ? 'succeeded' : 'failed', 'published' => true,
        'failed_step' => $succeeded ? null : 'install-prerequisites',
    ]];
    $operation->update(['status' => 'running', 'state' => $state]);
    $settlement = app(RustReceiptSettlement::class);
    $settlement->apply($id);
    $sequence = $operation->refresh()->sequence;
    $settlement->apply($id);
    expect($operation->refresh()->sequence)->toBe($sequence)
        ->and($operation->lock_key)->toBeNull()
        ->and($operation->error_code)->toBe($succeeded ? null : 'cluster.router_prepare_failed')
        ->and(NodeRole::query()->where('node_id', $this->router->id)->sole()->status->value)->toBe($succeeded ? 'active' : 'failed')
        ->and(DB::table('route_publication_holds')->where('operation_id', $id)->exists())->toBeFalse()
        ->and(Operation::query()->where('kind', 'cluster.router_set')->count())->toBe(1);
    $this->putJson($this->endpoint, [], $this->keys)->assertAccepted()->assertJsonPath('data.id', $id)
        ->assertJsonPath('data.status', $succeeded ? 'succeeded' : 'failed');
})->with([true, false]);

it('rolls back the Router intent when another run owns the publication hold', function (): void {
    routerSetExecutor(true);
    DB::table('route_publication_holds')->insert(['node_id' => $this->router->id, 'operation_id' => 999999, 'created_at' => now()]);
    $this->putJson($this->endpoint, [], $this->keys)
        ->assertConflict()->assertJsonPath('error.code', 'cluster.router_transition_conflict');
    expect(Operation::query()->where('kind', 'cluster.router_set')->count())->toBe(0)
        ->and(NodeRole::query()->where('node_id', $this->router->id)->count())->toBe(0)
        ->and(DB::table('route_publication_holds')->value('operation_id'))->toBe(999999);
});
