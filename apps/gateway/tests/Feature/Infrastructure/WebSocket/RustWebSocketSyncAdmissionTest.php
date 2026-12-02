<?php

declare(strict_types=1);

use App\Domain\Operations\OperationRequestFingerprint;
use App\Http\Requests\Operations\StartsOperation;
use App\Models\Node;
use App\Models\Operation;
use App\Models\WebSocketRegistryOperation;
use Illuminate\Foundation\Testing\LazilyRefreshDatabase;
use Illuminate\Http\Client\Request;
use Illuminate\Support\Facades\Http;
use Illuminate\Support\Str;

uses(LazilyRefreshDatabase::class);

beforeEach(function (): void {
    $gateway = Node::withoutEvents(fn (): Node => Node::query()->create([
        'name' => 'sync-gateway', 'status' => 'active', 'platform' => 'linux', 'architecture' => 'x86_64',
        'wireguard_ip' => '10.44.0.51', 'public_ssh_host' => '10.44.0.51', 'user' => 'orbit',
    ]));
    $gateway->roles()->create(['role' => 'gateway', 'status' => 'active']);
    $this->gateway = $gateway;
    config()->set('orbit.rust_websocket_sync_socket', '/fixture/sync.sock');
    config()->set('orbit.rust_engine_socket', '/fixture/engine.sock');
});

it('passes only the authenticated Sync identity and keeps the PHP HTTP envelope', function (): void {
    $requestId = (string) Str::uuid();
    $fingerprint = app(OperationRequestFingerprint::class)->make(
        $this->gateway, 'websocket:sync', [], '{"actor_node_id":99}', new StartsOperation('websocket.sync', bindCaller: true),
    );
    Http::fake(['http://127.0.0.1/api/v1/websocket-sync' => function (Request $request) use ($requestId, $fingerprint) {
        expect($request->header('X-Orbit-Ingress-Peer'))->toBe([$this->gateway->wireguard_ip])
            ->and($request->header('X-Orbit-Request-Id'))->toBe([$requestId])
            ->and($request->header('X-Orbit-Ingress-Fingerprint'))->toBe([$fingerprint])
            ->and($request->header('Idempotency-Key'))->toBe(['sync-key'])
            ->and($request->data())->toBe([
                'actor_node_id' => $this->gateway->id, 'registry_key' => 'sync-key',
                'operation_version' => 1, 'version_deprecated' => false,
            ]);

        return Http::response(['data' => ['id' => 41, 'kind' => 'websocket.sync', 'status' => 'queued']], 202);
    }]);

    $this->withServerVariables(['REMOTE_ADDR' => $this->gateway->wireguard_ip])
        ->postJson('/api/v1/websocket-sync', ['actor_node_id' => 99], [
            'Idempotency-Key' => 'sync-key', 'X-Orbit-Request-Id' => $requestId,
            'X-Orbit-Ingress-Peer' => '10.44.0.99', 'X-Orbit-Ingress-Fingerprint' => str_repeat('f', 64),
        ])->assertAccepted()->assertHeader('X-Orbit-Request-Id', $requestId)->assertExactJson([
            'data' => ['id' => 41, 'kind' => 'websocket.sync', 'status' => 'queued'],
            'meta' => ['request_id' => $requestId],
        ]);
    Http::assertSentCount(1);
    expect(Operation::query()->count())->toBe(0)->and(WebSocketRegistryOperation::query()->count())->toBe(0);
});

it('checks the ordinary peer and generic replay before selecting Rust', function (): void {
    Http::fake();
    config()->set('orbit.rust_websocket_sync_socket', '');
    $key = ['Idempotency-Key' => 'stock-sync'];
    $operation = $this->withServerVariables(['REMOTE_ADDR' => $this->gateway->wireguard_ip])
        ->postJson('/api/v1/websocket-sync', [], $key)->assertAccepted()->json('data.id');

    config()->set('orbit.rust_websocket_sync_socket', '/fixture/sync.sock');
    $this->postJson('/api/v1/websocket-sync', [], $key)->assertAccepted()->assertJsonPath('data.id', $operation);
    $this->postJson('/api/v1/websocket-sync', ['different' => true], $key)
        ->assertConflict()->assertJsonPath('error.code', 'operation.idempotency_conflict');
    $this->withServerVariables(['REMOTE_ADDR' => '10.44.0.99'])
        ->postJson('/api/v1/websocket-sync', [], $key)->assertForbidden()->assertJsonPath('error.code', 'peer.identity_unknown');

    Http::assertNothingSent();
    expect(Operation::query()->count())->toBe(1)->and(WebSocketRegistryOperation::query()->count())->toBe(1);
});

it('preserves registry refusals and leaves failed private transport with its selected owner', function (): void {
    Http::fakeSequence('http://127.0.0.1/api/v1/websocket-sync')
        ->push(['error' => ['code' => 'websocket.idempotency_conflict']], 409)
        ->pushFailedConnection();

    $this->withServerVariables(['REMOTE_ADDR' => $this->gateway->wireguard_ip])
        ->postJson('/api/v1/websocket-sync', [], ['Idempotency-Key' => 'registry-key'])
        ->assertConflict()->assertJsonPath('error.code', 'websocket.idempotency_conflict');
    $this->postJson('/api/v1/websocket-sync')->assertServiceUnavailable()->assertJsonPath('error.code', 'websocket.gateway_unavailable');
    expect(Operation::query()->count())->toBe(0)->and(WebSocketRegistryOperation::query()->count())->toBe(0);
});
