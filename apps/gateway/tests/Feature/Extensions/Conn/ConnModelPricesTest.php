<?php

declare(strict_types=1);

use App\Domain\Extensions\ExtensionStore;
use App\Domain\Nodes\RoleName;
use App\Models\Node;
use App\Models\NodeRole;
use Illuminate\Foundation\Testing\LazilyRefreshDatabase;
use Illuminate\Support\Facades\Artisan;
use Illuminate\Support\Facades\Schema;
use Orbit\Extensions\Conn\Models\ConnModelPrice;

uses(LazilyRefreshDatabase::class);

beforeEach(function (): void {
    app(ExtensionStore::class)->set('conn', true);
    $node = static fn (string $name, string $ip): Node => Node::withoutEvents(fn (): Node => Node::query()->create([
        'name' => $name,
        'status' => 'active',
        'platform' => 'linux',
        'public_ssh_host' => $ip,
        'wireguard_ip' => $ip,
        'user' => 'orbit',
    ]));
    $this->gateway = $node('gw', '10.44.0.1');
    NodeRole::query()->create(['node_id' => $this->gateway->id, 'role' => RoleName::Gateway->value, 'status' => 'active']);
    $this->operator = $node('operator', '10.44.0.2');
    $this->operator->accessibleNodes()->attach($this->gateway->id);
    $this->stranger = $node('stranger', '10.44.0.3');
});

it('lists seeded model prices and filters by model', function (): void {
    $response = $this->withServerVariables(['REMOTE_ADDR' => $this->operator->wireguard_ip])
        ->getJson('/api/v1/conn/model-prices');

    $response->assertOk();
    $models = array_column($response->json('data'), 'model');
    expect($models)->toContain('claude-opus-5-5', 'claude-sonnet-5-5', 'gpt-5.6-luna', 'gpt-5.3-codex');

    $filtered = $this->withServerVariables(['REMOTE_ADDR' => $this->operator->wireguard_ip])
        ->getJson('/api/v1/conn/model-prices?model=claude-opus-5-5');

    $filtered->assertOk();
    expect($filtered->json('data'))->toHaveCount(1)
        ->and($filtered->json('data.0.model'))->toBe('claude-opus-5-5');
});

it('appends effective-dated prices with explicit offset normalized to UTC and rejects duplicates with 409', function (): void {
    $payload = [
        'model' => 'claude-opus-5-5',
        'effective_from' => '2026-06-01T02:00:00+02:00',
        'input' => 12.0,
        'cached_input' => 1.2,
        'cache_creation' => 15.0,
        'output' => 60.0,
        'source_url' => 'https://docs.anthropic.com/en/docs/about-claude/pricing',
    ];

    $created = $this->withServerVariables(['REMOTE_ADDR' => $this->operator->wireguard_ip])
        ->postJson('/api/v1/conn/model-prices', $payload);

    $created->assertCreated()
        ->assertJsonPath('data.model', 'claude-opus-5-5')
        ->assertJsonPath('data.effective_from', '2026-06-01T00:00:00Z')
        ->assertJsonPath('data.input', 12);

    // Same instant in Z notation is a duplicate -> 409
    $duplicate = $this->withServerVariables(['REMOTE_ADDR' => $this->operator->wireguard_ip])
        ->postJson('/api/v1/conn/model-prices', [...$payload, 'effective_from' => '2026-06-01T00:00:00Z']);

    $duplicate->assertStatus(409)
        ->assertJsonPath('error.code', 'conn.model_price_exists');

    // Naive timestamp without explicit offset is rejected with 422
    $naive = $this->withServerVariables(['REMOTE_ADDR' => $this->operator->wireguard_ip])
        ->postJson('/api/v1/conn/model-prices', [...$payload, 'effective_from' => '2026-07-01T00:00:00']);

    $naive->assertUnprocessable()
        ->assertJsonPath('error.code', 'validation.failed');

    // Invalid calendar date (Feb 31) is rejected with 422
    $this->withServerVariables(['REMOTE_ADDR' => $this->operator->wireguard_ip])
        ->postJson('/api/v1/conn/model-prices', [...$payload, 'effective_from' => '2026-02-31T00:00:00Z'])
        ->assertUnprocessable()
        ->assertJsonPath('error.code', 'validation.failed');

    // Subsecond timestamps are preserved and remain distinct
    $sub1 = $this->withServerVariables(['REMOTE_ADDR' => $this->operator->wireguard_ip])
        ->postJson('/api/v1/conn/model-prices', [...$payload, 'effective_from' => '2026-06-01T10:00:00.900Z']);
    $sub1->assertCreated()
        ->assertJsonPath('data.effective_from', '2026-06-01T10:00:00.900000Z');

    $sub2 = $this->withServerVariables(['REMOTE_ADDR' => $this->operator->wireguard_ip])
        ->postJson('/api/v1/conn/model-prices', [...$payload, 'effective_from' => '2026-06-01T10:00:00.950Z']);
    $sub2->assertCreated()
        ->assertJsonPath('data.effective_from', '2026-06-01T10:00:00.950000Z');

    $this->withServerVariables(['REMOTE_ADDR' => $this->operator->wireguard_ip])
        ->postJson('/api/v1/conn/model-prices', [...$payload, 'effective_from' => '2026-06-01T10:00:00.900Z'])
        ->assertStatus(409)
        ->assertJsonPath('error.code', 'conn.model_price_exists');
});

it('enforces Gateway node access on model price routes', function (): void {
    $this->withServerVariables(['REMOTE_ADDR' => $this->stranger->wireguard_ip])
        ->getJson('/api/v1/conn/model-prices')
        ->assertForbidden();

    $this->withServerVariables(['REMOTE_ADDR' => $this->stranger->wireguard_ip])
        ->postJson('/api/v1/conn/model-prices', [
            'model' => 'test-model',
            'effective_from' => '2026-06-01T00:00:00Z',
            'input' => 1.0,
            'cached_input' => 0.1,
            'cache_creation' => 1.25,
            'output' => 5.0,
        ])
        ->assertForbidden();
});

it('loads conn extension migrations even when conn is disabled, then serves prices once enabled', function (): void {
    app(ExtensionStore::class)->set('conn', false);
    Artisan::call('migrate', ['--force' => true]);

    expect(Schema::hasTable('conn_model_prices'))->toBeTrue()
        ->and(ConnModelPrice::query()->where('model', 'claude-opus-5-5')->exists())->toBeTrue();

    $this->withServerVariables(['REMOTE_ADDR' => $this->operator->wireguard_ip])
        ->getJson('/api/v1/conn/model-prices')
        ->assertStatus(409)
        ->assertJsonPath('error.code', 'extension.disabled');

    app(ExtensionStore::class)->set('conn', true);
    $this->withServerVariables(['REMOTE_ADDR' => $this->operator->wireguard_ip])
        ->getJson('/api/v1/conn/model-prices')
        ->assertOk();
});
