<?php

declare(strict_types=1);

use App\Domain\WebSocket\WebSocketAppIssuer;
use App\Domain\WebSocket\WebSocketRegistry;
use App\Models\Node;
use App\Models\Operation;
use App\Models\WebSocketRegistryOperation;
use Illuminate\Foundation\Testing\LazilyRefreshDatabase;
use Illuminate\Support\Facades\DB;
use Illuminate\Support\Facades\Http;
use Illuminate\Support\Str;

uses(LazilyRefreshDatabase::class);

beforeEach(function (): void {
    $gateway = Node::withoutEvents(fn (): Node => Node::query()->create([
        'name' => 'rotate-gateway', 'status' => 'active', 'platform' => 'linux', 'architecture' => 'x86_64',
        'wireguard_ip' => '10.44.0.54', 'public_ssh_host' => '10.44.0.54', 'user' => 'orbit',
    ]));
    $gateway->roles()->create(['role' => 'gateway', 'status' => 'active']);
    $this->gateway = $gateway;
    $this->withServerVariables(['REMOTE_ADDR' => $gateway->wireguard_ip]);
    config(['orbit.rust_families' => 'websocket', 'orbit.rust_socket' => '/fixture/websocket.sock']);
    config()->set('orbit.rust_engine_socket', '/fixture/engine.sock');
});

it('uses stock rotation admission after switching the family back to PHP', function (): void {
    config(['orbit.rust_families' => '']);
    Http::fake();
    app(WebSocketAppIssuer::class)->issue('unkeyed');
    app(WebSocketAppIssuer::class)->issue('gateway');
    app(WebSocketAppIssuer::class)->issue('version-two');

    $this->postJson('/api/v1/websocket-apps/gateway/rotate', [], ['Idempotency-Key' => 'reserved'])
        ->assertConflict()->assertJsonPath('error.code', 'websocket.app_reserved');
    $this->postJson('/api/v1/websocket-apps/unkeyed/rotate')->assertAccepted();
    config()->set('operation_versions', ['websocket.app_rotate' => ['current' => 2]]);
    $this->postJson('/api/v1/websocket-apps/version-two/rotate', [], ['Idempotency-Key' => 'v2'])->assertAccepted();
    expect(Operation::query()->orderBy('id')->pluck('operation_version')->all())->toBe([1, 2]);
    Http::assertNothingSent();
});

it('preserves the registry key conflict for an attached app after switchback', function (): void {
    config(['orbit.rust_families' => '']);
    Http::fake();
    $app = app(WebSocketAppIssuer::class)->issue('attached');
    $projectId = DB::table('projects')->insertGetId([
        'name' => 'Fixture', 'slug' => 'rotate-fixture', 'repository_url' => 'https://fixture.invalid/repo',
        'repository_identity' => 'fixture/repo', 'code' => 'FIX',
    ]);
    $instanceId = DB::table('instances')->insertGetId([
        'project_id' => $projectId, 'node_id' => $this->gateway->id, 'name' => 'fixture', 'checkout_path' => '/fixture',
    ]);
    DB::table('websocket_app_targets')->insert(['websocket_app_id' => $app->id, 'instance_id' => $instanceId]);
    WebSocketRegistryOperation::query()->create([
        'id' => (string) Str::uuid(), 'actor_node_id' => $this->gateway->id, 'idempotency_key' => 'attached-key',
        'kind' => 'destroy', 'app_name' => 'elsewhere', ...app(WebSocketRegistry::class)->version(), 'result' => [],
    ]);

    $this->postJson('/api/v1/websocket-apps/attached/rotate', [], ['Idempotency-Key' => 'attached-key'])
        ->assertConflict()->assertJsonPath('error.code', 'websocket.idempotency_conflict');
    Http::assertNothingSent();
    expect($app->fresh()->credential_generation)->toBe(1);
});
