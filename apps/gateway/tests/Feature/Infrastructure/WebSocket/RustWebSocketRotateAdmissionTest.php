<?php

declare(strict_types=1);

use App\Domain\Operations\OperationRequestFingerprint;
use App\Domain\WebSocket\WebSocketAppIssuer;
use App\Domain\WebSocket\WebSocketRegistry;
use App\Http\Requests\Operations\StartsOperation;
use App\Models\Node;
use App\Models\Operation;
use App\Models\WebSocketRegistryOperation;
use Illuminate\Database\Events\QueryExecuted;
use Illuminate\Foundation\Testing\LazilyRefreshDatabase;
use Illuminate\Http\Client\Request;
use Illuminate\Support\Facades\Crypt;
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

function rustRotateReceipt(int $actorId): array
{
    return ['id' => 41, 'kind' => 'websocket.app_rotate', 'target_type' => 'websocket_revision', 'target_id' => 3,
        'status' => 'queued', 'sequence' => 1,
        'input' => ['registry_operation_id' => (string) Str::uuid(), 'epoch' => (string) Str::uuid(), 'revision' => 3,
            'app' => ['id' => 11, 'name' => 'target', 'app_id' => 'id', 'key' => 'key', 'instance_ids' => [],
                'instance_rollout' => ['state' => 'configuration_stored', 'instance_ids' => [], 'requires_env_sync' => true, 'requires_reload' => true]],
            'caller_node_id' => $actorId]];
}

it('samples app and attachment presence in one statement and sends only replacement ciphertext', function (): void {
    $app = app(WebSocketAppIssuer::class)->issue('target');
    $oldSecret = $app->secret;
    $version = app(WebSocketRegistry::class)->version();
    $requestId = (string) Str::uuid();
    $fingerprint = app(OperationRequestFingerprint::class)->make(
        $this->gateway, 'websocket:app:rotate', ['websocket_app' => 'target'], '[]',
        new StartsOperation('websocket.app_rotate', bindCaller: true),
    );
    $queries = [];
    DB::listen(static function (QueryExecuted $query) use (&$queries): void {
        if (str_contains($query->sql, 'websocket_apps') || str_contains($query->sql, 'websocket_app_targets')) {
            $queries[] = strtolower(trim($query->sql));
        }
    });
    Http::fake(['http://127.0.0.1/api/v1/websocket-apps/target/rotate' => function (Request $request) use ($oldSecret, $requestId, $fingerprint) {
        expect($request->method())->toBe('POST')
            ->and($request->header('X-Orbit-Request-Id'))->toBe([$requestId])
            ->and($request->header('X-Orbit-Ingress-Fingerprint'))->toBe([$fingerprint])
            ->and($request->header('Idempotency-Key'))->toBe(['rotate-key']);
        $body = $request->data();
        expect(array_keys($body))->toBe(['actor_node_id', 'registry_key', 'operation_version', 'version_deprecated', 'secret_ciphertext'])
            ->and($body['actor_node_id'])->toBe($this->gateway->id)->and($body['operation_version'])->toBe(1);
        $replacement = Crypt::decrypt($body['secret_ciphertext'], false);
        expect(strlen($replacement))->toBe(40)
            ->and($replacement !== $oldSecret)->toBeTrue()
            ->and(str_contains($request->body(), $oldSecret) || str_contains($request->body(), $replacement))->toBeFalse();

        return Http::response(['data' => rustRotateReceipt($this->gateway->id)], 202);
    }]);

    $this->postJson('/api/v1/websocket-apps/target/rotate', [], [
        'Idempotency-Key' => 'rotate-key', 'X-Orbit-Request-Id' => $requestId,
    ])->assertAccepted()->assertHeader('X-Orbit-Request-Id', $requestId)
        ->assertJsonPath('data.input.app.instance_rollout.requires_env_sync', true)
        ->assertJsonPath('data.input.app.instance_rollout.requires_reload', true)
        ->assertJsonMissingPath('data.input.app.secret_ciphertext');
    expect($queries)->toHaveCount(1)
        ->and(str_contains($queries[0], 'select exists') && str_contains($queries[0], 'websocket_app_targets'))->toBeTrue()
        ->and(str_contains($queries[0], 'secret'))->toBeFalse();
    expect($app->fresh()->credential_generation)->toBe(1)->and(app(WebSocketRegistry::class)->version())->toBe($version)
        ->and(Operation::query()->count())->toBe(0);
});

it('keeps unkeyed, reserved, and other versions on stock admission', function (): void {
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

it('keeps a known attachment on stock before preparing any secret', function (): void {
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

it('keeps exact public replay and reports selected drift or a bad rollout without a second write', function (): void {
    $app = app(WebSocketAppIssuer::class)->issue('target');
    config(['orbit.rust_families' => '']);
    $key = ['Idempotency-Key' => 'original'];
    $id = $this->postJson('/api/v1/websocket-apps/target/rotate', [], $key)->assertAccepted()->json('data.id');
    config(['orbit.rust_families' => 'websocket', 'orbit.rust_socket' => '/fixture/websocket.sock']);
    $invalid = rustRotateReceipt($this->gateway->id);
    $invalid['input']['app']['instance_rollout']['requires_reload'] = false;
    Http::fakeSequence('http://127.0.0.1/api/v1/websocket-apps/target/rotate')
        ->push(['error' => ['code' => 'websocket.attachments_changed']], 409)
        ->push(['data' => $invalid], 202)
        ->pushFailedConnection();

    $this->postJson('/api/v1/websocket-apps/target/rotate', [], $key)->assertAccepted()->assertJsonPath('data.id', $id);
    $this->postJson('/api/v1/websocket-apps/elsewhere/rotate', [], $key)->assertConflict()->assertJsonPath('error.code', 'operation.idempotency_conflict');
    $fresh = ['Idempotency-Key' => 'fresh'];
    $this->postJson('/api/v1/websocket-apps/target/rotate', [], $fresh)
        ->assertConflict()->assertJsonPath('error.code', 'websocket.attachments_changed');
    $this->postJson('/api/v1/websocket-apps/target/rotate', [], $fresh)->assertInternalServerError();
    $this->postJson('/api/v1/websocket-apps/target/rotate', [], $fresh)
        ->assertServiceUnavailable()->assertJsonPath('error.code', 'websocket.gateway_unavailable');
    Http::assertSentCount(3);
    expect($app->fresh()->credential_generation)->toBe(2)->and(Operation::query()->count())->toBe(1);
});
