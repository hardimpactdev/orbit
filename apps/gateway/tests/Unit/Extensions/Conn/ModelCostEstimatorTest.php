<?php

declare(strict_types=1);

use App\Domain\Extensions\ExtensionStore;
use App\Domain\Tasks\ModelCostEstimators;
use App\Domain\Tasks\ThreadUsage;
use Carbon\CarbonImmutable;
use Illuminate\Foundation\Testing\LazilyRefreshDatabase;
use Orbit\Extensions\Conn\Models\ConnModelPrice;

uses(LazilyRefreshDatabase::class);

beforeEach(function (): void {
    app(ExtensionStore::class)->set('conn', true);
});

it('computes cache-aware USD cost with verified seeded fleet list prices', function (): void {
    $estimator = app(ModelCostEstimators::class);
    $at = CarbonImmutable::parse('2026-02-01T00:00:00Z');

    // claude-opus-5-5: input=4.0, cached_input=0.2, cache_creation=5.0, output=20.0 per 1M
    // uncached=300, cached=600, cache_creation=100, output=100 => (1200 + 120 + 500 + 2000) / 1_000_000 = 0.003820
    expect($estimator->estimate('claude-opus-5-5', 1000, 600, 100, 100, $at))->toEqualWithDelta(0.003820, 1e-9)
        ->and($estimator->estimate('claude-fable-5-2', 1_000_000, 0, 0, 0, $at))->toEqualWithDelta(8.0, 1e-9)
        ->and($estimator->estimate('claude-fable-5-1', 1_000_000, 0, 0, 0, $at))->toEqualWithDelta(10.0, 1e-9)
        ->and($estimator->estimate('claude-fable-5', 1_000_000, 0, 0, 0, $at))->toEqualWithDelta(10.0, 1e-9)
        ->and($estimator->estimate('claude-opus-5', 1_000_000, 0, 0, 0, $at))->toEqualWithDelta(5.0, 1e-9)
        ->and($estimator->estimate('claude-opus-4-8', 1_000_000, 0, 0, 0, $at))->toEqualWithDelta(5.0, 1e-9)
        ->and($estimator->estimate('claude-opus-4-7', 1_000_000, 0, 0, 0, $at))->toEqualWithDelta(5.0, 1e-9)
        ->and($estimator->estimate('claude-opus-4-5', 1_000_000, 0, 0, 0, $at))->toEqualWithDelta(5.0, 1e-9)
        ->and($estimator->estimate('claude-sonnet-5', 1_000_000, 0, 0, 0, $at))->toEqualWithDelta(2.0, 1e-9)
        ->and($estimator->estimate('gpt-6-astra', 1_000_000, 0, 0, 0, $at))->toEqualWithDelta(10.0, 1e-9)
        ->and($estimator->estimate('gpt-6.1-sol', 1_000_000, 0, 0, 0, $at))->toEqualWithDelta(2.0, 1e-9)
        ->and($estimator->estimate('gpt-6.1-terra', 1_000_000, 0, 0, 0, $at))->toEqualWithDelta(1.0, 1e-9)
        ->and($estimator->estimate('gpt-6-luna', 1_000_000, 0, 0, 0, $at))->toEqualWithDelta(0.1, 1e-9)
        ->and($estimator->estimate('gpt-6-sol', 1_000_000, 0, 0, 0, $at))->toEqualWithDelta(2.0, 1e-9)
        ->and($estimator->estimate('gpt-5.6-sol', 1_000_000, 0, 0, 0, $at))->toEqualWithDelta(5.0, 1e-9)
        ->and($estimator->estimate('gpt-5.6-terra', 1_000_000, 0, 0, 0, $at))->toEqualWithDelta(2.0, 1e-9)
        ->and($estimator->estimate('gpt-5.6-luna', 1_000_000, 0, 0, 0, $at))->toEqualWithDelta(0.2, 1e-9)
        ->and($estimator->estimate('gpt-5.5', 1_000_000, 0, 0, 0, $at))->toEqualWithDelta(5.0, 1e-9);
});

it('selects the newest price at or before T, handles exact boundary, subsecond precision, future prices, offsets, and backdated entries', function (): void {
    ConnModelPrice::query()->create([
        'model' => 'timed-model',
        'effective_from' => ConnModelPrice::storageKey(CarbonImmutable::parse('2026-03-01T00:00:00Z')),
        'input' => 2.0,
        'cached_input' => 0.2,
        'cache_creation' => 2.5,
        'output' => 10.0,
    ]);
    ConnModelPrice::query()->create([
        'model' => 'timed-model',
        'effective_from' => ConnModelPrice::storageKey(CarbonImmutable::parse('2026-04-01T02:00:00+02:00')),
        'input' => 4.0,
        'cached_input' => 0.4,
        'cache_creation' => 5.0,
        'output' => 20.0,
    ]);
    ConnModelPrice::query()->create([
        'model' => 'timed-model',
        'effective_from' => ConnModelPrice::storageKey(CarbonImmutable::parse('2026-05-01T10:00:00.900Z')),
        'input' => 6.0,
        'cached_input' => 0.6,
        'cache_creation' => 7.5,
        'output' => 30.0,
    ]);
    ConnModelPrice::query()->create([
        'model' => 'timed-model',
        'effective_from' => ConnModelPrice::storageKey(CarbonImmutable::parse('2026-06-01T00:00:00Z')),
        'input' => 8.0,
        'cached_input' => 0.8,
        'cache_creation' => 10.0,
        'output' => 40.0,
    ]);

    $estimator = app(ModelCostEstimators::class);

    expect($estimator->estimate('timed-model', 1_000_000, 0, 0, 0, CarbonImmutable::parse('2026-02-28T23:59:59Z')))->toBeNull()
        ->and($estimator->estimate('timed-model', 1_000_000, 0, 0, 0, CarbonImmutable::parse('2026-03-01T00:00:00Z')))->toEqualWithDelta(2.0, 1e-9)
        ->and($estimator->estimate('timed-model', 1_000_000, 0, 0, 0, CarbonImmutable::parse('2026-04-01T01:59:59+02:00')))->toEqualWithDelta(2.0, 1e-9)
        ->and($estimator->estimate('timed-model', 1_000_000, 0, 0, 0, CarbonImmutable::parse('2026-04-01T02:00:00+02:00')))->toEqualWithDelta(4.0, 1e-9)
        // Subsecond boundary: .100Z uses 4.0, .900Z uses 6.0
        ->and($estimator->estimate('timed-model', 1_000_000, 0, 0, 0, CarbonImmutable::parse('2026-05-01T10:00:00.100Z')))->toEqualWithDelta(4.0, 1e-9)
        ->and($estimator->estimate('timed-model', 1_000_000, 0, 0, 0, CarbonImmutable::parse('2026-05-01T10:00:00.900Z')))->toEqualWithDelta(6.0, 1e-9)
        ->and($estimator->estimate('timed-model', 1_000_000, 0, 0, 0, CarbonImmutable::parse('2026-05-15T12:00:00Z')))->toEqualWithDelta(6.0, 1e-9);

    // Backdated entry
    ConnModelPrice::query()->create([
        'model' => 'timed-model',
        'effective_from' => ConnModelPrice::storageKey(CarbonImmutable::parse('2026-01-15T00:00:00Z')),
        'input' => 1.0,
        'cached_input' => 0.1,
        'cache_creation' => 1.25,
        'output' => 5.0,
    ]);
    expect($estimator->estimate('timed-model', 1_000_000, 0, 0, 0, CarbonImmutable::parse('2026-02-01T00:00:00Z')))->toEqualWithDelta(1.0, 1e-9);
});

it('returns null for unknown models, missing splits (including null cache_creation), incomplete breakdowns, cache bounds, zero billable splits, and disabled conn', function (): void {
    $estimator = app(ModelCostEstimators::class);
    $at = CarbonImmutable::parse('2026-05-01T00:00:00Z');

    // Unknown model, missing splits (including null cache_creation_tokens), cache > input
    expect($estimator->estimate('unknown-model-xyz', 1000, 0, 0, 100, $at))->toBeNull()
        ->and($estimator->estimate('claude-opus-5-5', null, 0, 0, 100, $at))->toBeNull()
        ->and($estimator->estimate('claude-opus-5-5', 1000, null, 0, 100, $at))->toBeNull()
        ->and($estimator->estimate('claude-opus-5-5', 1000, 0, null, 100, $at))->toBeNull()
        ->and($estimator->estimate('claude-opus-5-5', 1000, 0, 0, null, $at))->toBeNull()
        ->and($estimator->estimate('claude-opus-5-5', 1000, 700, 400, 100, $at))->toBeNull();

    // Incomplete breakdown (covers only half of top-level input) -> null
    $half = ThreadUsage::snapshot([
        'tokens' => 1_000_000, 'input_tokens' => 1_000_000, 'cached_input_tokens' => 0, 'cache_creation_tokens' => 0, 'output_tokens' => 0, 'model_calls' => 1, 'cost_usd' => null,
        'by_model' => ['gpt-6-astra' => ['tokens' => 500_000, 'input_tokens' => 500_000, 'cached_input_tokens' => 0, 'cache_creation_tokens' => 0, 'output_tokens' => 0, 'model_calls' => 1, 'cost_usd' => null]],
    ]);
    expect($half)->not->toBeNull();
    expect(ThreadUsage::estimate($half, 'gpt-6-astra', $estimator, $at)['cost_usd'])->toBeNull();

    // Unpriced model with model_calls=1 and missing splits -> null
    $unpricedCall = ThreadUsage::snapshot([
        'tokens' => 500_000, 'input_tokens' => 500_000, 'cached_input_tokens' => 0, 'cache_creation_tokens' => 0, 'output_tokens' => 0, 'model_calls' => 2, 'cost_usd' => null,
        'by_model' => [
            'gpt-6-astra' => ['tokens' => 500_000, 'input_tokens' => 500_000, 'cached_input_tokens' => 0, 'cache_creation_tokens' => 0, 'output_tokens' => 0, 'model_calls' => 1, 'cost_usd' => null],
            'unpriced-model' => ['model_calls' => 1],
        ],
    ]);
    expect($unpricedCall)->not->toBeNull();
    expect(ThreadUsage::estimate($unpricedCall, null, $estimator, $at)['cost_usd'])->toBeNull();

    // Aggregate cache writes exceeding input even with valid-looking breakdown -> null
    $badAggCache = ThreadUsage::snapshot([
        'tokens' => 1000, 'input_tokens' => 1000, 'cached_input_tokens' => 600, 'cache_creation_tokens' => 500, 'output_tokens' => 0, 'model_calls' => 1, 'cost_usd' => null,
        'by_model' => ['claude-opus-5-5' => ['tokens' => 1000, 'input_tokens' => 1000, 'cached_input_tokens' => 600, 'cache_creation_tokens' => 100, 'output_tokens' => 0, 'model_calls' => 1, 'cost_usd' => null]],
    ]);
    expect($badAggCache)->not->toBeNull();
    expect(ThreadUsage::estimate($badAggCache, null, $estimator, $at)['cost_usd'])->toBeNull();

    // Positive token total with all billable splits zero -> null (never 0)
    $zeroBillable = ThreadUsage::snapshot([
        'tokens' => 500, 'input_tokens' => 0, 'cached_input_tokens' => 0, 'cache_creation_tokens' => 0, 'output_tokens' => 0, 'model_calls' => 1, 'cost_usd' => null, 'by_model' => null,
    ]);
    expect($zeroBillable)->not->toBeNull();
    expect(ThreadUsage::estimate($zeroBillable, 'claude-opus-5-5', $estimator, $at)['cost_usd'])->toBeNull();

    // Inconsistent by_model cache reads/writes or input exceeding thread total -> null
    $mismatchCache = ThreadUsage::snapshot([
        'tokens' => 100, 'input_tokens' => 100, 'cached_input_tokens' => 100, 'cache_creation_tokens' => 0, 'output_tokens' => 0, 'model_calls' => 1, 'cost_usd' => null,
        'by_model' => ['claude-opus-5-5' => ['tokens' => 100, 'input_tokens' => 100, 'cached_input_tokens' => 0, 'cache_creation_tokens' => 0, 'output_tokens' => 0, 'model_calls' => 1, 'cost_usd' => null]],
    ]);
    expect($mismatchCache)->not->toBeNull();
    expect(ThreadUsage::estimate($mismatchCache, null, $estimator, $at)['cost_usd'])->toBeNull();

    $overInput = ThreadUsage::snapshot([
        'tokens' => 100, 'input_tokens' => 100, 'cached_input_tokens' => 0, 'cache_creation_tokens' => 0, 'output_tokens' => 0, 'model_calls' => 1, 'cost_usd' => null,
        'by_model' => ['claude-opus-5-5' => ['tokens' => 200, 'input_tokens' => 200, 'cached_input_tokens' => 0, 'cache_creation_tokens' => 0, 'output_tokens' => 0, 'model_calls' => 1, 'cost_usd' => null]],
    ]);
    expect($overInput)->not->toBeNull();
    expect(ThreadUsage::estimate($overInput, null, $estimator, $at)['cost_usd'])->toBeNull();

    // Provider-priced subtotal accounting for all tokens and calls is retained even without per-model billable splits
    $providerOnly = ThreadUsage::snapshot([
        'tokens' => 100, 'input_tokens' => 80, 'cached_input_tokens' => 0, 'cache_creation_tokens' => 0, 'output_tokens' => 20, 'model_calls' => 1, 'cost_usd' => null,
        'by_model' => ['claude-opus-5-5' => ['tokens' => 100, 'model_calls' => 1, 'cost_usd' => 0.25]],
    ]);
    expect($providerOnly)->not->toBeNull();
    expect(ThreadUsage::estimate($providerOnly, null, $estimator, $at)['cost_usd'])->toEqualWithDelta(0.25, 1e-9);

    // Disabled extension returns null and does not synthesize top-level cost from by_model provider cost
    app(ExtensionStore::class)->set('conn', false);
    expect($estimator->estimate('claude-opus-5-5', 1_000_000, 0, 0, 0, $at))->toBeNull();
    $providerSub = ThreadUsage::snapshot([
        'tokens' => 1000, 'input_tokens' => 1000, 'cached_input_tokens' => 0, 'cache_creation_tokens' => 0, 'output_tokens' => 0, 'model_calls' => 1, 'cost_usd' => null,
        'by_model' => ['claude-opus-5-5' => ['tokens' => 1000, 'input_tokens' => 1000, 'cached_input_tokens' => 0, 'cache_creation_tokens' => 0, 'output_tokens' => 0, 'model_calls' => 1, 'cost_usd' => 2.0]],
    ]);
    expect($providerSub)->not->toBeNull();
    expect(ThreadUsage::estimate($providerSub, null, $estimator, $at)['cost_usd'])->toBeNull();

    app(ExtensionStore::class)->set('conn', true);
    expect($estimator->estimate('claude-opus-5-5', 1_000_000, 0, 0, 0, $at))->toEqualWithDelta(4.0, 1e-9);
});
