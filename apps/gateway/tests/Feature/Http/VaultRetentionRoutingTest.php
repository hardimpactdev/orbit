<?php

declare(strict_types=1);

use App\Domain\Extensions\ExtensionStore;
use App\Domain\Nodes\RoleName;
use App\Models\Node;
use App\Models\Operation;
use Illuminate\Foundation\Testing\LazilyRefreshDatabase;
use Illuminate\Http\Client\Request;
use Illuminate\Support\Facades\Http;
use Orbit\Extensions\Vault\Domain\VaultConfiguration;
use Orbit\Extensions\Vault\Domain\VaultCredentials;
use Orbit\Extensions\Vault\Domain\VaultSettings;

uses(LazilyRefreshDatabase::class);

beforeEach(function (): void {
    $node = static fn (string $name, string $ip): Node => Node::withoutEvents(fn (): Node => Node::query()->create([
        'name' => $name, 'platform' => 'linux', 'status' => 'active', 'wireguard_ip' => $ip, 'public_ssh_host' => $ip, 'user' => 'orbit',
    ]));
    $this->gateway = $node('gateway', '10.44.0.2');
    $this->gateway->roles()->create(['role' => RoleName::Gateway, 'status' => 'active']);
    $this->caller = $node('caller', '10.44.0.9');
    $this->caller->accessibleNodes()->attach($this->gateway);
    $this->withServerVariables(['REMOTE_ADDR' => $this->caller->wireguard_ip]);
    app(ExtensionStore::class)->set('vault', true);
    $this->settings = app(VaultSettings::class);
    $this->settings->put(new VaultConfiguration(new VaultCredentials('https://vault.orbit', 'fixture-id', 'fixture-secret', 'fixture-password', 'fixture-device'),
        'fixture@example.invalid', 'org-id', 'Organization', 'collection-id', 'Collection'));
    $this->route = '/api/v1/vault';
});

it('selects only the strict keep-items boolean in the request body', function (): void {
    config(['orbit.rust_families' => 'vault', 'orbit.rust_socket' => '/test/vault.sock']);
    Http::fake(fn () => Http::response(['data' => ['id' => 77]], 202));

    $this->deleteJson($this->route, ['keep_items' => 'true'])->assertUnprocessable();
    $this->deleteJson($this->route, ['keep_items' => true, 'unknown' => true])->assertUnprocessable();
    $this->settings->clear();
    $this->deleteJson($this->route, ['keep_items' => false])->assertConflict()->assertJsonPath('error.code', 'vault.not_configured');
    $this->deleteJson($this->route.'?keep_items=true')->assertConflict()->assertJsonPath('error.code', 'vault.not_configured');
    Http::assertNothingSent();
});

it('forwards authorized retention with its keyed identity and a redacted capture', function (): void {
    config(['orbit.rust_families' => 'vault', 'orbit.rust_socket' => '/test/vault.sock']);
    Http::fake(fn () => Http::response(['data' => ['id' => 77]], 202));

    $this->caller->accessibleNodes()->detach();
    $this->deleteJson($this->route, ['keep_items' => true])->assertForbidden()->assertJsonPath('error.code', 'node_access.required');
    $this->caller->accessibleNodes()->attach($this->gateway);
    app(ExtensionStore::class)->set('vault', false);
    $this->deleteJson($this->route, ['keep_items' => true])->assertConflict()->assertJsonPath('error.code', 'extension.disabled');
    app(ExtensionStore::class)->set('vault', true);
    $this->deleteJson($this->route, ['keep_items' => true], ['Idempotency-Key' => 'retain.1'])->assertAccepted()->assertJsonPath('data.id', 77);

    Http::assertSentCount(1);
    Http::assertSent(fn (Request $request): bool => $request->method() === 'DELETE'
        && $request->url() === 'http://127.0.0.1/api/v1/vault'
        && $request->data() === ['keep_items' => true, 'configuration_revision' => $this->settings->retentionRevision(),
            'gateway_id' => $this->gateway->id, 'operation_version' => 1]
        && $request->hasHeader('Idempotency-Key', 'retain.1')
        && $request->hasHeader('X-Orbit-Ingress-Peer', $this->caller->wireguard_ip));
});

it('replays a stock keep-items receipt through the common boundary even after configuration is cleared', function (): void {
    Http::fake(['*' => Http::failedConnection()]);
    $headers = ['Idempotency-Key' => 'retain.replay'];
    $body = ['keep_items' => true];
    $stock = $this->deleteJson($this->route, $body, $headers)->assertAccepted()->assertJsonPath('data.status', 'succeeded');
    expect($this->settings->configuration())->toBeNull();
    config(['orbit.rust_families' => 'vault', 'orbit.rust_socket' => '/test/vault.sock']);

    $this->deleteJson($this->route, $body, $headers)->assertAccepted()->assertJsonPath('data.id', $stock->json('data.id'));
    $this->deleteJson($this->route, ['keep_items' => false], $headers)->assertConflict()->assertJsonPath('error.code', 'operation.idempotency_conflict');
    Http::assertNothingSent();
    expect(Operation::query()->count())->toBe(1);
});

it('keeps the configured state when the selected socket cannot be reached', function (): void {
    config(['orbit.rust_families' => 'vault', 'orbit.rust_socket' => '/test/vault.sock']);
    Http::fake(['*' => Http::failedConnection()]);
    $this->deleteJson($this->route, ['keep_items' => true])->assertServiceUnavailable()->assertJsonPath('error.code', 'vault.gateway_unavailable');
    expect($this->settings->configuration())->not->toBeNull()->and(Operation::query()->count())->toBe(0);
});
