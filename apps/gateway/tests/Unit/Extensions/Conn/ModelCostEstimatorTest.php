<?php

declare(strict_types=1);

use App\Domain\Extensions\ExtensionStore;
use App\Domain\Tasks\ModelCostEstimators;
use Carbon\CarbonImmutable;
use Illuminate\Foundation\Testing\LazilyRefreshDatabase;
use Orbit\Extensions\Conn\Models\ConnModelPrice;

uses(LazilyRefreshDatabase::class);

beforeEach(function (): void {
    app(ExtensionStore::class)->set('conn', true);
});

it('computes cache-aware USD cost with uncached input = input - cached - cache_creation and reasoning inside output', function (): void {
    ConnModelPrice::query()->create([
        'model' => 'test-model',
        'effective_from' => CarbonImmutable::parse('2026-01-01T00:00:00Z'),
        'input' => 10.0,
        'cached_input' => 1.0,
        'cache_creation' => 12.5,
        'output' => 50.0,
        'source_url' => 'https://example.test/pricing',
    ]);

    // input=1_000_000, cached=400_000, cache_creation=100_000 => uncached=500_000
    // cost = (500_000*10 + 400_000*1 + 100_000*12.5 + 200_000*50) / 1_000_000 = 5.0 + 0.4 + 1.25 + 10.0 = 16.65
    $cost = app(ModelCostEstimators::class)->estimate(
        'test-model',
        1_000_000,
        400_000,
        100_000,
        200_000,
        CarbonImmutable::parse('2026-02-01T00:00:00Z'),
    );

    expect($cost)->toEqualWithDelta(16.65, 1e-9);
});

it('selects the newest price at or before T, handles exact boundary, future prices, offsets, and backdated entries', function (): void {
    // Initial price at 2026-03-01 00:00:00 UTC
    ConnModelPrice::query()->create([
        'model' => 'timed-model',
        'effective_from' => CarbonImmutable::parse('2026-03-01T00:00:00Z'),
        'input' => 2.0,
        'cached_input' => 0.2,
        'cache_creation' => 2.5,
        'output' => 10.0,
    ]);
    // Newer price at 2026-04-01 02:00:00+02:00 (= 2026-04-01 00:00:00 UTC)
    ConnModelPrice::query()->create([
        'model' => 'timed-model',
        'effective_from' => CarbonImmutable::parse('2026-04-01T02:00:00+02:00')->utc(),
        'input' => 4.0,
        'cached_input' => 0.4,
        'cache_creation' => 5.0,
        'output' => 20.0,
    ]);
    // Future price at 2026-06-01 00:00:00 UTC
    ConnModelPrice::query()->create([
        'model' => 'timed-model',
        'effective_from' => CarbonImmutable::parse('2026-06-01T00:00:00Z'),
        'input' => 8.0,
        'cached_input' => 0.8,
        'cache_creation' => 10.0,
        'output' => 40.0,
    ]);

    $estimator = app(ModelCostEstimators::class);

    // Before earliest price -> null
    expect($estimator->estimate('timed-model', 1_000_000, 0, 0, 0, CarbonImmutable::parse('2026-02-28T23:59:59Z')))->toBeNull();

    // Exact boundary of first price
    expect($estimator->estimate('timed-model', 1_000_000, 0, 0, 0, CarbonImmutable::parse('2026-03-01T00:00:00Z')))->toEqualWithDelta(2.0, 1e-9);

    // Just before second price (using explicit offset)
    expect($estimator->estimate('timed-model', 1_000_000, 0, 0, 0, CarbonImmutable::parse('2026-04-01T01:59:59+02:00')))->toEqualWithDelta(2.0, 1e-9);

    // Exact boundary of second price (via offset)
    expect($estimator->estimate('timed-model', 1_000_000, 0, 0, 0, CarbonImmutable::parse('2026-04-01T02:00:00+02:00')))->toEqualWithDelta(4.0, 1e-9);

    // Before future price still uses second price
    expect($estimator->estimate('timed-model', 1_000_000, 0, 0, 0, CarbonImmutable::parse('2026-05-15T12:00:00Z')))->toEqualWithDelta(4.0, 1e-9);

    // Backdated price inserted later applies to timestamps between 2026-01-15 and 2026-03-01
    ConnModelPrice::query()->create([
        'model' => 'timed-model',
        'effective_from' => CarbonImmutable::parse('2026-01-15T00:00:00Z'),
        'input' => 1.0,
        'cached_input' => 0.1,
        'cache_creation' => 1.25,
        'output' => 5.0,
    ]);
    expect($estimator->estimate('timed-model', 1_000_000, 0, 0, 0, CarbonImmutable::parse('2026-02-01T00:00:00Z')))->toEqualWithDelta(1.0, 1e-9);
});

it('returns null for unknown models, missing splits, cache exceeding input, and when conn is disabled', function (): void {
    $estimator = app(ModelCostEstimators::class);
    $at = CarbonImmutable::parse('2026-05-01T00:00:00Z');

    // Unknown model
    expect($estimator->estimate('unknown-model-xyz', 1000, 0, 0, 100, $at))->toBeNull();

    // Missing input or output splits
    expect($estimator->estimate('claude-opus-5-5', null, 0, 0, 100, $at))->toBeNull();
    expect($estimator->estimate('claude-opus-5-5', 1000, 0, 0, null, $at))->toBeNull();

    // Cache exceeds input (cached + cache_creation > input)
    expect($estimator->estimate('claude-opus-5-5', 1000, 700, 400, 100, $at))->toBeNull();

    // Disabled extension returns null, then returns estimate once enabled
    app(ExtensionStore::class)->set('conn', false);
    expect($estimator->estimate('claude-opus-5-5', 1_000_000, 0, 0, 0, $at))->toBeNull();

    app(ExtensionStore::class)->set('conn', true);
    expect($estimator->estimate('claude-opus-5-5', 1_000_000, 0, 0, 0, $at))->toEqualWithDelta(15.0, 1e-9);
});
