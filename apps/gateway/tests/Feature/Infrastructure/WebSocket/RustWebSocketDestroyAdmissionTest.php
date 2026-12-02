<?php

declare(strict_types=1);

use App\Domain\Operations\OperationRequestFingerprint;
use App\Domain\WebSocket\WebSocketAppIssuer;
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
        'name' => 'destroy-gateway', 'status' => 'active', 'platform' => 'linux', 'architecture' => 'x86_64',
        'wireguard_ip' => '10.44.0.52', 'public_ssh_host' => '10.44.0.52', 'user' => 'orbit',
    ]));
    $gateway->roles()->create(['role' => 'gateway', 'status' => 'active']);
    $this->gateway = $gateway;
    $this->withServerVariables(['REMOTE_ADDR' => $gateway->wireguard_ip]);
    config()->set('orbit.rust_websocket_destroy_socket', '/fixture/websocket.sock');
    config()->set('orbit.rust_engine_socket', '/fixture/engine.sock');
});

function rustDestroyReceipt(int $actorId): array
{
    return ['id' => 41, 'kind' => 'websocket.app_destroy', 'target_type' => 'websocket_revision', 'target_id' => 3,
        'status' => 'queued', 'sequence' => 1,
        'input' => ['registry_operation_id' => (string) Str::uuid(), 'epoch' => (string) Str::uuid(), 'revision' => 3,
            'app' => ['id' => 11, 'name' => 'target', 'app_id' => 'id', 'key' => 'key', 'instance_ids' => []],
            'caller_node_id' => $actorId]];
}

it('hands off the matched keyed DELETE and serves the PHP envelope', function (): void {
    $requestId = (string) Str::uuid();
    $data = rustDestroyReceipt($this->gateway->id);
    $fingerprint = app(OperationRequestFingerprint::class)->make(
        $this->gateway, 'websocket:app:destroy', ['websocket_app' => 'target'], '{"name":"spoof"}',
        new StartsOperation('websocket.app_destroy', bindCaller: true),
    );
    Http::fake(['http://127.0.0.1/api/v1/websocket-apps/target' => function (Request $request) use ($data, $requestId, $fingerprint) {
        expect($request->method())->toBe('DELETE')
            ->and($request->header('X-Orbit-Ingress-Peer'))->toBe([$this->gateway->wireguard_ip])
            ->and($request->header('X-Orbit-Request-Id'))->toBe([$requestId])
            ->and($request->header('X-Orbit-Ingress-Fingerprint'))->toBe([$fingerprint])
            ->and($request->header('Idempotency-Key'))->toBe(['delete-key'])
            ->and($request->data())->toBe([
                'actor_node_id' => $this->gateway->id, 'registry_key' => 'delete-key',
                'operation_version' => 1, 'version_deprecated' => false,
            ]);

        return Http::response(['data' => $data], 202);
    }]);

    $this->deleteJson('/api/v1/websocket-apps/target', ['name' => 'spoof'], [
        'Idempotency-Key' => 'delete-key', 'X-Orbit-Request-Id' => $requestId,
        'X-Orbit-Ingress-Fingerprint' => str_repeat('f', 64),
    ])->assertAccepted()->assertHeader('X-Orbit-Request-Id', $requestId)
        ->assertExactJson(['data' => $data, 'meta' => ['request_id' => $requestId]]);
    Http::assertSentCount(1);
});

it('keeps unkeyed, reserved, and other versions on stock admission', function (): void {
    Http::fake();
    $issuer = app(WebSocketAppIssuer::class);
    $issuer->issue('unkeyed');
    $issuer->issue('gateway');
    $issuer->issue('version-two');

    $this->deleteJson('/api/v1/websocket-apps/gateway', [], ['Idempotency-Key' => 'reserved'])
        ->assertConflict()->assertJsonPath('error.code', 'websocket.app_reserved');
    $this->deleteJson('/api/v1/websocket-apps/unkeyed')->assertAccepted();
    config()->set('operation_versions', ['websocket.app_destroy' => ['current' => 2]]);
    $this->deleteJson('/api/v1/websocket-apps/version-two', [], ['Idempotency-Key' => 'v2'])->assertAccepted();
    expect(Operation::query()->orderBy('id')->pluck('operation_version')->all())->toBe([1, 2]);
    Http::assertNothingSent();
});

it('replays a stock receipt after deletion and checks access and fingerprint before calling Rust', function (): void {
    Http::fake();
    app(WebSocketAppIssuer::class)->issue('old');
    config()->set('orbit.rust_websocket_destroy_socket', '');
    $key = ['Idempotency-Key' => 'stock-delete'];
    $id = $this->deleteJson('/api/v1/websocket-apps/old', [], $key)->assertAccepted()->json('data.id');
    config()->set('orbit.rust_websocket_destroy_socket', '/fixture/websocket.sock');

    $this->deleteJson('/api/v1/websocket-apps/old', [], $key)->assertAccepted()->assertJsonPath('data.id', $id);
    $this->deleteJson('/api/v1/websocket-apps/renamed', [], $key)
        ->assertConflict()->assertJsonPath('error.code', 'operation.idempotency_conflict');
    $this->withServerVariables(['REMOTE_ADDR' => '10.44.0.99'])
        ->deleteJson('/api/v1/websocket-apps/old', [], $key)->assertForbidden();
    Http::assertNothingSent();
});

it('preserves selected refusals and rejects inconsistent private success without stock writes', function (): void {
    $app = app(WebSocketAppIssuer::class)->issue('target');
    $invalid = rustDestroyReceipt($this->gateway->id);
    $invalid['input']['app']['instance_ids'] = [12];
    Http::fakeSequence('http://127.0.0.1/api/v1/websocket-apps/target')
        ->push(['error' => ['code' => 'websocket.app_in_use']], 409)
        ->push(['data' => $invalid], 202)
        ->pushFailedConnection();
    $key = ['Idempotency-Key' => 'scoped'];
    $this->deleteJson('/api/v1/websocket-apps/target', [], $key)
        ->assertConflict()->assertJsonPath('error.code', 'websocket.app_in_use');
    $this->deleteJson('/api/v1/websocket-apps/target', [], $key)
        ->assertInternalServerError()->assertJsonPath('error.code', 'gateway.unhandled');
    $this->deleteJson('/api/v1/websocket-apps/target', [], $key)
        ->assertServiceUnavailable()->assertJsonPath('error.code', 'websocket.gateway_unavailable');
    expect($app->fresh())->not->toBeNull()->and(Operation::query()->count())->toBe(0)
        ->and(WebSocketRegistryOperation::query()->count())->toBe(0);
});
