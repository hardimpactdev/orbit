<?php

declare(strict_types=1);

use App\Domain\Nodes\RoleName;
use App\Infrastructure\Settings\WritableGatewayStore;
use App\Models\Node;
use Illuminate\Database\Events\QueryExecuted;
use Illuminate\Http\Client\Request;
use Illuminate\Support\Facades\Artisan;
use Illuminate\Support\Facades\DB;
use Illuminate\Support\Facades\Http;

beforeEach(function (): void {
    $this->database = tempnam(realpath(sys_get_temp_dir()), 'orbit-gateway-test-document-write-');
    config([
        'database.connections.sqlite.database' => $this->database,
        'orbit.rust_extension_enable_socket' => '/test/documents.sock',
        'orbit.rust_extension_disable_socket' => '/test/documents.sock',
    ]);
    DB::purge('sqlite');
    Artisan::call('migrate', ['--force' => true]);
    $stat = stat($this->database);
    config(['orbit.rust_extension_write_store' => $stat['dev'].':'.$stat['ino']]);

    $gateway = Node::withoutEvents(fn (): Node => Node::query()->create([
        'name' => 'gateway', 'status' => 'active', 'platform' => 'linux', 'architecture' => 'x86_64',
        'wireguard_ip' => '10.44.0.1', 'public_ssh_host' => '10.44.0.1', 'user' => 'orbit',
    ]));
    $gateway->roles()->create(['role' => RoleName::Gateway, 'status' => 'active']);
    $this->withServerVariables(['REMOTE_ADDR' => '10.44.0.1']);
    $this->requestId = 'c0eb51ef-50a2-42d9-8192-284a49499246';

    $this->settingQueries = [];
    DB::listen(function (QueryExecuted $query): void {
        if (str_contains($query->sql, '"settings"')) {
            $this->settingQueries[] = $query->sql;
        }
    });
});

afterEach(function (): void {
    DB::purge('sqlite');
    foreach (['', '-wal', '-shm'] as $suffix) {
        $path = $this->database.$suffix;
        if (is_file($path)) {
            unlink($path);
        }
    }
});

it('projects the ordinary response after one matching private acknowledgment', function (bool $enabled, string $kind): void {
    $action = $enabled ? 'enable' : 'disable';
    Http::fake(['*' => Http::response(['kind' => $kind, 'request_id' => $this->requestId])]);
    $reply = $this->postJson("/api/v1/extensions/documents/$action", ['device' => 999, 'inode' => 999], [
        'X-Orbit-Request-Id' => $this->requestId,
        'X-Orbit-Ingress-Peer' => '10.44.0.88',
    ])->assertOk()->assertHeader('X-Orbit-Request-Id', $this->requestId);

    expect($reply->json())->toBe([
        'data' => ['name' => 'documents', 'enabled' => $enabled],
        'meta' => ['request_id' => $this->requestId],
    ])->and($this->settingQueries)->toBe([]);
    Http::assertSentCount(1);
    Http::assertSent(function (Request $request) use ($action): bool {
        $stat = stat($this->database);

        return $request->method() === 'POST'
            && $request->url() === "http://127.0.0.1/api/v1/private/extensions/documents/$action"
            && $request->hasHeader('X-Orbit-Ingress-Peer', '10.44.0.1')
            && $request->hasHeader('X-Orbit-Request-Id', $this->requestId)
            && $request->data() === ['device' => $stat['dev'], 'inode' => $stat['ino']];
    });
})->with([[true, 'inserted'], [true, 'already_enabled'], [false, 'deleted'], [false, 'already_absent']]);

it('uses stock Laravel for unselected Documents and other slugs', function (): void {
    Http::fake();
    config(['orbit.rust_extension_enable_socket' => '']);
    $this->postJson('/api/v1/extensions/documents/enable')->assertOk()->assertJsonPath('data.enabled', true);
    $this->postJson('/api/v1/extensions/vault/disable')->assertOk()->assertJsonPath('data.enabled', false);
    Http::assertNothingSent();

    expect($this->settingQueries)->toHaveCount(3);
});

it('stops at public authority or the effective write PDO check', function (): void {
    Http::fake();
    $this->withServerVariables(['REMOTE_ADDR' => '10.44.0.88'])
        ->postJson('/api/v1/extensions/documents/disable')->assertForbidden()->assertJsonPath('error.code', 'peer.identity_unknown');
    $this->withServerVariables(['REMOTE_ADDR' => '10.44.0.1']);
    config(['orbit.rust_extension_write_store' => '0:1']);
    $this->postJson('/api/v1/extensions/documents/enable')
        ->assertServiceUnavailable()->assertJsonPath('error.code', 'extension.gateway_store_mismatch');
    Http::assertNothingSent();

    expect($this->settingQueries)->toBe([]);
});

it('rejects a different effective PDO even when the configured path matches the release pin', function (): void {
    DB::connection()->setPdo(new PDO('sqlite::memory:'));

    expect(app(WritableGatewayStore::class)->identity(config()->string('orbit.rust_extension_write_store')))->toBeNull();
});

it('fails a rejected or ambiguous selected exchange without retry or stock mutation', function (array $body, int $status, string $code): void {
    Http::fake(['*' => Http::response($body, $status)]);
    $this->postJson('/api/v1/extensions/documents/disable', [], ['X-Orbit-Request-Id' => $this->requestId])
        ->assertServiceUnavailable()->assertHeader('X-Orbit-Request-Id', $this->requestId)->assertJsonPath('error.code', $code);
    Http::assertSentCount(1);

    expect($this->settingQueries)->toBe([])
        ->and(DB::table('activity_log')->where('request_id', $this->requestId)->value('status'))->toBe('failed');
})->with([
    'identity refused' => [['kind' => 'store_identity_mismatch'], 503, 'extension.gateway_store_mismatch'],
    'wrong request ID' => [['kind' => 'deleted', 'request_id' => 'wrong'], 200, 'extension.gateway_write_failed'],
    'wrong operation' => [['kind' => 'inserted', 'request_id' => 'c0eb51ef-50a2-42d9-8192-284a49499246'], 200, 'extension.gateway_write_failed'],
]);
