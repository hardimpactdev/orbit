<?php

declare(strict_types=1);

namespace Orbit\Extensions\Conn\Domain;

use App\Domain\Extensions\ExtensionStore;
use App\Domain\Tasks\ModelCostEstimator;
use Carbon\CarbonImmutable;
use DateTimeInterface;
use Orbit\Extensions\Conn\Models\ConnModelPrice;

/**
 * Estimates API-equivalent USD cost from `conn_model_prices` at a given Gateway timestamp
 * (docs/reference/conn.md#model-prices). Returns null when the `conn` extension is disabled.
 */
final readonly class ConnModelCostEstimator implements ModelCostEstimator
{
    public function __construct(private ExtensionStore $extensions) {}

    public function estimate(
        string $model,
        ?int $inputTokens,
        ?int $cachedInputTokens,
        ?int $cacheCreationTokens,
        ?int $outputTokens,
        DateTimeInterface $at,
    ): ?float {
        if (! $this->extensions->enabled('conn')) {
            return null;
        }
        if ($model === '' || $inputTokens === null || $cachedInputTokens === null || $outputTokens === null) {
            return null;
        }
        $cached = $cachedInputTokens;
        $cacheCreation = $cacheCreationTokens ?? 0;
        if ($inputTokens < 0 || $cached < 0 || $cacheCreation < 0 || $outputTokens < 0) {
            return null;
        }
        $uncachedInput = $inputTokens - $cached - $cacheCreation;
        if ($uncachedInput < 0) {
            return null;
        }

        $atUtc = CarbonImmutable::instance($at)->utc()->format('Y-m-d H:i:s');
        $price = ConnModelPrice::query()
            ->where('model', $model)
            ->where('effective_from', '<=', $atUtc)
            ->orderByDesc('effective_from')
            ->first();

        if (! $price instanceof ConnModelPrice) {
            return null;
        }

        return (
            $uncachedInput * $price->input
            + $cached * $price->cached_input
            + $cacheCreation * $price->cache_creation
            + $outputTokens * $price->output
        ) / 1_000_000;
    }
}
