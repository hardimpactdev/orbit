<?php

declare(strict_types=1);

namespace App\Domain\Tasks;

use DateTimeInterface;

/**
 * Core plug-in point for estimating API-equivalent USD cost for token usage at a timestamp.
 *
 * Contributed by extensions (such as `conn`); returns null when no estimator is enabled or no price applies.
 *
 * @phpstan-import-type Snapshot from ThreadUsage
 */
interface ModelCostEstimator
{
    /**
     * Estimate USD cost for one model's token counts at `$at`.
     *
     * `input_tokens` includes `cached_input_tokens` and `cache_creation_tokens`; uncached input is
     * `input_tokens - cached_input_tokens - cache_creation_tokens`, and reasoning tokens are included in
     * `output_tokens`. Returns null when disabled, no price is in effect at `$at`, required splits are missing
     * (including null `cache_creation_tokens`), or cache counts exceed `input_tokens`.
     */
    public function estimate(
        string $model,
        ?int $inputTokens,
        ?int $cachedInputTokens,
        ?int $cacheCreationTokens,
        ?int $outputTokens,
        DateTimeInterface $at,
    ): ?float;

    /**
     * Estimate missing `cost_usd` on a full usage snapshot at `$at`.
     *
     * Returns null when disabled (leaving the snapshot untouched). Otherwise returns the updated snapshot
     * with provider costs preserved and missing costs filled only when all used models and splits are accounted for.
     *
     * @param  Snapshot  $snapshot
     * @return Snapshot|null
     */
    public function estimateSnapshot(array $snapshot, ?string $model, DateTimeInterface $at): ?array;
}
