<?php

declare(strict_types=1);

use App\Domain\Analytics\AnalyticsStatsKeyStore;
use App\Domain\Certificates\LeafCertificateSigner;
use App\Domain\Engine\MachineBus;
use App\Domain\Routes\RouteEngineFlow;
use App\Domain\Settings\SettingRepository;
use App\Domain\Settings\SettingScope;
use App\Domain\Settings\SettingScopeType;
use App\Domain\Settings\SettingValueProtection;
use App\Infrastructure\Engine\EngineBus;
use App\Models\Cluster;
use App\Models\Instance;
use App\Models\Node;
use App\Models\Operation;
use App\Models\Project;
use App\Models\Route;
use Basis\Nats\Client;
use Basis\Nats\Message\Payload;
use Illuminate\Foundation\Testing\LazilyRefreshDatabase;
use Illuminate\Support\Facades\DB;
use Illuminate\Support\Facades\Http;
use Illuminate\Support\Facades\Queue;
use Tests\Support\MigratedDatabaseCopy;

uses(LazilyRefreshDatabase::class);

it('admits a valid default private tracking host with both Rust fences through HTTP', function (): void {
    $database = tempnam(sys_get_temp_dir(), 'orbit-gateway-analytics-enable-');
    if ($database === false) {
        throw new RuntimeException('Could not create the Analytics fixture database.');
    }
    MigratedDatabaseCopy::write($database);
    config(['database.connections.sqlite.database' => $database, 'orbit.rust_engine_socket' => '/test/engine.sock',
        'orbit.rust_receipt_plans' => ['analytics.enable']]);
    DB::purge('sqlite');
    $this->beforeApplicationDestroyed(static function () use ($database): void {
        DB::purge('sqlite');
        unlink($database);
    });
    Queue::fake();
    $cluster = Cluster::query()->create(['name' => 'analytics-proof', 'tld' => 'fixture.test']);
    $node = Node::withoutEvents(fn (): Node => Node::query()->create([
        'name' => 'gateway', 'wireguard_ip' => '10.44.0.1', 'public_ssh_host' => '10.44.0.1', 'platform' => 'linux',
        'status' => 'active', 'user' => 'orbit', 'architecture' => 'x86_64', 'ssh_host_fingerprint' => 'SHA256:test',
        'ssh_host_key_type' => 'ssh-ed25519', 'ssh_host_key' => 'test-key', 'cluster_id' => $cluster->id,
    ]));
    foreach (['gateway', 'swamp', 'app-dev', 'analytics'] as $role) {
        $node->roles()->create(['role' => $role, 'status' => 'active']);
    }
    $node->roles()->create(['role' => 'router', 'status' => 'active', 'cluster_id' => $cluster->id]);
    $project = Project::query()->create(['name' => 'Analytics', 'slug' => 'analytics', 'type' => 'generic',
        'repository_url' => 'https://example.invalid/fixture.git', 'default_branch' => 'main', 'root' => 'public']);
    $instance = Instance::query()->create(['project_id' => $project->id, 'node_id' => $node->id, 'name' => 'shop',
        'checkout_path' => '/apps/fixture/shop', 'status' => 'source_resolved', 'source_is_laravel' => false]);
    $route = Route::query()->create(['project_id' => $project->id, 'cluster_id' => $cluster->id, 'domain' => 'shop.fixture.test',
        'kind' => 'app', 'provenance' => 'explicit', 'publication' => 'private', 'status' => 'pending']);
    $route->targets()->create(['instance_id' => $instance->id, 'position' => 0]);
    $route->update(['status' => 'active', 'sites_published' => true]);
    $instance->update(['status' => 'active']);
    $this->mock(LeafCertificateSigner::class)->shouldReceive('rootCertificate')->andReturn('fixture-ca');
    $this->mock(MachineBus::class)->shouldReceive('publishStart')->once();
    $store = stat($database);
    if ($store === false) {
        throw new RuntimeException('Could not identify the Analytics fixture database.');
    }
    Http::fake(['*/engine/local-plans' => Http::response(['plans' => ['analytics.enable.r1'],
        'store' => ['device' => $store['dev'], 'inode' => $store['ino']]])]);
    app()->instance(EngineBus::class, new EngineBus(static fn (): Client => new class extends Client
    {
        public function ping(): bool
        {
            return true;
        }

        public function dispatch(string $name, mixed $payload, ?float $timeout = null): mixed
        {
            $actions = ['account.read', 'file.read', 'file.ensure', 'tls.ensure_csr', 'ca.trust.ensure', 'config.apply'];

            return new Payload(json_encode(['actions' => $actions, 'node_targets' => $actions,
                'features' => [RouteEngineFlow::CsrFeature, 'config.caddy_staged_publication']], JSON_THROW_ON_ERROR));
        }
    }));

    $url = '/api/v1/instances/'.$instance->id.'/analytics';
    $headers = ['Idempotency-Key' => 'analytics-enable-private'];
    $this->withServerVariables(['REMOTE_ADDR' => $node->wireguard_ip])->postJson($url, [], $headers)
        ->assertConflict()->assertJsonPath('error.code', 'analytics.credentials_missing');
    expect(Operation::query()->count())->toBe(0)
        ->and(DB::table('route_publication_holds')->count())->toBe(0)
        ->and(Route::query()->where('domain', 'analytics.shop.fixture.test')->exists())->toBeFalse();
    $settings = app(SettingRepository::class);
    $scope = new SettingScope(SettingScopeType::Gateway);
    $settings->put($scope, 'analytics.management_email', 'proof@example.invalid');
    $settings->put($scope, 'analytics.management_password', 'fixture-only', SettingValueProtection::Secret);
    app(AnalyticsStatsKeyStore::class)->put('fixture-only');
    $response = $this->postJson($url, [], $headers);
    $response->assertAccepted();
    $id = $response->json('data.id');
    $operation = Operation::query()->findOrFail($id);
    expect($operation->lock_key)->toBe('instance_analytics:'.$instance->id)
        ->and($operation->state['engine']['owner'])->toBe('rust')
        ->and($operation->input['hosts'])->toBe(['analytics.shop.fixture.test'])
        ->and($operation->input)->not->toHaveKey('execution_secrets')
        ->and(DB::table('route_publication_holds')->where('operation_id', $id)->value('node_id'))->toBe($node->id);
    $this->postJson($url, [], $headers)->assertAccepted()->assertJsonPath('data.id', $id);
});
