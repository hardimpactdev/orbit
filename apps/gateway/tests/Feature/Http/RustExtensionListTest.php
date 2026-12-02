<?php

declare(strict_types=1);

use App\Domain\Extensions\ExtensionStore;
use App\Domain\Nodes\RoleName;
use App\Domain\Settings\SettingRepository;
use App\Domain\Settings\SettingScope;
use App\Domain\Settings\SettingScopeType;
use App\Domain\Settings\SettingValueProtection;
use App\Models\Node;
use Illuminate\Database\Events\QueryExecuted;
use Illuminate\Http\Client\Request;
use Illuminate\Support\Facades\Artisan;
use Illuminate\Support\Facades\DB;
use Illuminate\Support\Facades\Http;

beforeEach(function (): void {
    $directory = realpath(sys_get_temp_dir());
    $this->database = tempnam($directory, 'orbit-gateway-test-extension-');
    config([
        'database.connections.sqlite.database' => $this->database,
        'orbit.rust_extension_read_socket' => '/test/extension.sock',
    ]);
    DB::purge('sqlite');
    Artisan::call('migrate', ['--force' => true]);
    $stat = stat($this->database);
    config(['orbit.rust_extension_read_store' => $stat['dev'].':'.$stat['ino']]);

    $gateway = Node::withoutEvents(fn (): Node => Node::query()->create([
        'name' => 'gateway', 'status' => 'active', 'platform' => 'linux', 'architecture' => 'x86_64',
        'wireguard_ip' => '10.44.0.1', 'public_ssh_host' => '10.44.0.1', 'user' => 'orbit',
    ]));
    $gateway->roles()->create(['role' => RoleName::Gateway, 'status' => 'active']);
    $this->withServerVariables(['REMOTE_ADDR' => '10.44.0.1']);
    $this->requestId = 'c0eb51ef-50a2-42d9-8192-284a49499246';

    $this->listSelects = 0;
    DB::listen(function (QueryExecuted $query): void {
        if (! str_contains($query->sql, 'from "settings"')) {
            return;
        }
        foreach (debug_backtrace(DEBUG_BACKTRACE_IGNORE_ARGS) as $frame) {
            if (($frame['class'] ?? null) === ExtensionStore::class && $frame['function'] === 'all') {
                $this->listSelects++;

                return;
            }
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

it('forwards only admitted context and renders the ordered stock wire shape', function (): void {
    $states = ['tasks' => false, 'ai-router' => false, 'documents' => true, 'vault' => false, 'conn' => false];
    $rows = [];
    foreach ($states as $name => $enabled) {
        $rows[] = [$name, $enabled];
    }
    Http::fake(['*' => Http::response(['kind' => 'switches', 'switches' => $rows])]);

    $reply = $this->getJson('/api/v1/extensions?catalog=caller&inode=1', [
        'X-Orbit-Request-Id' => $this->requestId,
        'X-Orbit-Ingress-Peer' => '10.44.0.88',
    ])->assertOk()->assertHeader('X-Orbit-Request-Id', $this->requestId);
    expect($reply->json())->toBe(['data' => $states, 'meta' => ['request_id' => $this->requestId]])
        ->and($this->listSelects)->toBe(0);
    Http::assertSentCount(1);
    Http::assertSent(function (Request $request) use ($states): bool {
        $parts = parse_url($request->url());
        parse_str($parts['query'] ?? '', $query);
        $stat = stat($this->database);

        return $request->method() === 'GET'
            && ($parts['path'] ?? '') === '/api/v1/extensions'
            && $request->hasHeader('X-Orbit-Ingress-Peer', '10.44.0.1')
            && $request->hasHeader('X-Orbit-Request-Id', $this->requestId)
            && $query === ['catalog' => json_encode(array_keys($states)), 'device' => (string) $stat['dev'], 'inode' => (string) $stat['ino']];
    });
});

it('runs the complete stock reader for a protected decline', function (): void {
    $settings = app(SettingRepository::class);
    $scope = new SettingScope(SettingScopeType::Gateway);
    $settings->put($scope, 'extension.tasks.enabled', null, SettingValueProtection::Secret);
    $settings->put($scope, 'extension.ai-router.enabled', '0');
    $settings->put($scope, 'extension.documents.enabled', '1', SettingValueProtection::Secret);
    $settings->put($scope, 'extension.conn.enabled', '01');
    Http::fake(['*' => Http::response(['kind' => 'protected'])]);

    $this->getJson('/api/v1/extensions', ['X-Orbit-Request-Id' => $this->requestId])
        ->assertOk()->assertHeader('X-Orbit-Request-Id', $this->requestId)
        ->assertJsonPath('data', ['tasks' => false, 'ai-router' => false, 'documents' => true, 'vault' => false, 'conn' => false]);
    Http::assertSentCount(1);
    expect($this->listSelects)->toBe(5);
});

it('returns a selected failure for a store refusal or malformed reply', function (array $body, int $status, string $code): void {
    Http::fake(['*' => Http::response($body, $status)]);

    $this->getJson('/api/v1/extensions', ['X-Orbit-Request-Id' => $this->requestId])
        ->assertServiceUnavailable()->assertHeader('X-Orbit-Request-Id', $this->requestId)->assertJsonPath('error.code', $code);
    Http::assertSentCount(1);
    expect($this->listSelects)->toBe(0);
})->with([
    'store refusal' => [['kind' => 'store_identity_mismatch'], 503, 'extension.gateway_store_mismatch'],
    'malformed decline' => [['kind' => 'protected', 'switches' => []], 200, 'extension.gateway_read_failed'],
    'unordered reply' => [['kind' => 'switches', 'switches' => [['ai-router', false], ['tasks', false], ['documents', false], ['vault', false], ['conn', false]]], 200, 'extension.gateway_read_failed'],
]);

it('refuses an inactive peer or unqualified local store before forwarding', function (): void {
    Http::fake();
    $this->withServerVariables(['REMOTE_ADDR' => '10.44.0.88'])
        ->getJson('/api/v1/extensions')->assertForbidden()->assertJsonPath('error.code', 'peer.identity_unknown');
    $this->withServerVariables(['REMOTE_ADDR' => '10.44.0.1']);
    config(['orbit.rust_extension_read_store' => '0:1']);
    $this->getJson('/api/v1/extensions')->assertServiceUnavailable()->assertJsonPath('error.code', 'extension.gateway_store_mismatch');

    Http::assertNothingSent();
    expect($this->listSelects)->toBe(0);
});
