<?php

declare(strict_types=1);

namespace App\Domain\Tasks;

use DateTimeInterface;

/**
 * Core plug-in point for estimating API-equivalent USD cost for one model's token usage at a timestamp.
 *
 * Contributed by extensions (such as `conn`); returns null when no estimator is enabled or no price applies.
 */
interface ModelCostEstimator
{
    /**
     * Estimate USD cost for one model's token counts at `$at`.
     *
     * `input_tokens` includes `cached_input_tokens` and `cache_creation_tokens`; uncached input is
     * `input_tokens - cached_input_tokens - cache_creation_tokens`, and reasoning tokens are included in
     * `output_tokens`. Returns null when disabled, no price is in effect at `$at`, required splits are missing,
     * or cache counts exceed `input_tokens`.
     */
    public function estimate(
        string $model,
        ?int $inputTokens,
        ?int $cachedInputTokens,
        ?int $cacheCreationTokens,
        ?int $outputTokens,
        DateTimeInterface $at,
    ): ?float;
}
