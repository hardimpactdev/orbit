<?php

declare(strict_types=1);

use App\Domain\Operations\OperationRequestFingerprint;
use App\Domain\WebSocket\WebSocketAppIssuer;
use App\Domain\WebSocket\WebSocketRegistry;
use App\Http\Requests\Operations\StartsOperation;
use App\Models\Node;
use App\Models\Operation;
use App\Models\WebSocketApp;
use App\Models\WebSocketRegistryOperation;
use Illuminate\Foundation\Testing\LazilyRefreshDatabase;
use Illuminate\Http\Client\Request;
use Illuminate\Support\Facades\Crypt;
use Illuminate\Support\Facades\Http;
use Illuminate\Support\Str;

uses(LazilyRefreshDatabase::class);

beforeEach(function (): void {
    $gateway = Node::withoutEvents(fn (): Node => Node::query()->create([
        'name' => 'create-gateway', 'status' => 'active', 'platform' => 'linux', 'architecture' => 'x86_64',
        'wireguard_ip' => '10.44.0.53', 'public_ssh_host' => '10.44.0.53', 'user' => 'orbit',
    ]));
    $gateway->roles()->create(['role' => 'gateway', 'status' => 'active']);
    $this->gateway = $gateway;
    $this->withServerVariables(['REMOTE_ADDR' => $gateway->wireguard_ip]);
    config()->set('orbit.rust_websocket_create_socket', '/fixture/websocket.sock');
    config()->set('orbit.rust_engine_socket', '/fixture/engine.sock');
});

it('forwards only generated app identifiers and stock cast ciphertext without writing', function (): void {
    $requestId = (string) Str::uuid();
    $version = app(WebSocketRegistry::class)->version();
    $fingerprint = app(OperationRequestFingerprint::class)->make(
        $this->gateway, 'websocket:app:create', [], '{"name":"fresh"}', new StartsOperation('websocket.app_create', bindCaller: true),
    );
    Http::fake(['http://127.0.0.1/api/v1/websocket-apps' => function (Request $request) use ($requestId, $fingerprint) {
        expect($request->method())->toBe('POST')
            ->and($request->header('X-Orbit-Request-Id'))->toBe([$requestId])
            ->and($request->header('X-Orbit-Ingress-Fingerprint'))->toBe([$fingerprint])
            ->and($request->header('Idempotency-Key'))->toBe(['create-key']);
        $body = $request->data();
        $app = $body['prepared_app'];
        expect(array_keys($body))->toBe(['actor_node_id', 'registry_key', 'operation_version', 'version_deprecated', 'name', 'prepared_app'])
            ->and($body['name'])->toBe('fresh')->and($body['actor_node_id'])->toBe($this->gateway->id)
            ->and($body['operation_version'])->toBe(1)
            ->and(array_keys($app))->toBe(['app_id', 'key', 'secret_ciphertext']);
        $plaintext = Crypt::decrypt($app['secret_ciphertext'], false);
        expect(strlen($plaintext))->toBe(40)
            ->and(str_contains($request->body(), $plaintext))->toBeFalse()
            ->and(strlen($app['app_id']))->toBe(20)->and(strlen($app['key']))->toBe(20);

        return Http::response(['data' => [
            'id' => 41, 'kind' => 'websocket.app_create', 'target_type' => 'websocket_revision', 'target_id' => 3,
            'status' => 'queued', 'sequence' => 1,
            'input' => ['registry_operation_id' => (string) Str::uuid(), 'epoch' => (string) Str::uuid(), 'revision' => 3,
                'app' => ['id' => 11, 'name' => 'fresh', 'app_id' => $app['app_id'], 'key' => $app['key'], 'instance_ids' => []],
                'caller_node_id' => $this->gateway->id],
        ]], 202);
    }]);

    $this->postJson('/api/v1/websocket-apps', ['name' => 'fresh'], [
        'Idempotency-Key' => 'create-key', 'X-Orbit-Request-Id' => $requestId,
        'X-Orbit-Ingress-Fingerprint' => str_repeat('f', 64),
    ])->assertAccepted()->assertHeader('X-Orbit-Request-Id', $requestId)
        ->assertJsonPath('data.input.app.instance_ids', [])->assertJsonMissingPath('data.input.app.secret_ciphertext');
    Http::assertSentCount(1);
    expect(WebSocketApp::query()->count())->toBe(0)->and(Operation::query()->count())->toBe(0)
        ->and(app(WebSocketRegistry::class)->version())->toBe($version);
});

it('keeps strict validation and unkeyed stock admission before handing off', function (): void {
    Http::fake();
    $key = ['Idempotency-Key' => 'create-key'];
    $this->postJson('/api/v1/websocket-apps', ['name' => 'gateway'], $key)->assertUnprocessable();
    $this->postJson('/api/v1/websocket-apps', ['name' => 'fresh', 'prepared_app' => null], $key)->assertUnprocessable();
    $this->postJson('/api/v1/websocket-apps', ['name' => 'stock'])->assertAccepted();
    config()->set('operation_versions', ['websocket.app_create' => ['current' => 2]]);
    $this->postJson('/api/v1/websocket-apps', ['name' => 'other-version'], $key)->assertAccepted();
    Http::assertNothingSent();
    expect(Operation::query()->orderBy('id')->pluck('operation_version')->all())->toBe([1, 2]);
});

it('replays before preparation and preserves selected failures with no stock mutation', function (): void {
    config()->set('orbit.rust_websocket_create_socket', '');
    $key = ['Idempotency-Key' => 'original'];
    $id = $this->postJson('/api/v1/websocket-apps', ['name' => 'original'], $key)->assertAccepted()->json('data.id');
    config()->set('orbit.rust_websocket_create_socket', '/fixture/websocket.sock');
    Http::fake(['http://127.0.0.1/api/v1/websocket-apps' => function (Request $request) {
        expect($request->data()['prepared_app'])->toBeNull();

        return Http::response(['error' => ['code' => 'validation.failed']], 422);
    }]);
    Str::createRandomStringsUsing(static fn () => throw new RuntimeException('Fixture entropy unavailable'));
    try {
        $this->postJson('/api/v1/websocket-apps', ['name' => 'original'], $key)->assertAccepted()->assertJsonPath('data.id', $id);
        $this->postJson('/api/v1/websocket-apps', ['name' => 'changed'], $key)->assertConflict();
        $this->postJson('/api/v1/websocket-apps', ['name' => 'original'], ['Idempotency-Key' => 'fresh-key'])
            ->assertUnprocessable()->assertJsonPath('error.details.name', ['The app name is reserved or taken.']);
    } finally {
        Str::createRandomStringsNormally();
    }
    Http::assertSentCount(1);
    expect(Operation::query()->count())->toBe(1)->and(WebSocketRegistryOperation::query()->count())->toBe(1);
});

it('prepares an unsaved app through the stock encrypted model cast', function (): void {
    $model = app(WebSocketAppIssuer::class)->prepare('unsaved');
    $raw = $model->getAttributes()['secret'];
    expect($model->exists)->toBeFalse()->and(WebSocketApp::query()->count())->toBe(0)
        ->and(Crypt::decrypt($raw, false) === $model->secret)->toBeTrue();
});
