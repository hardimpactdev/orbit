<?php

declare(strict_types=1);

namespace Orbit\Extensions\Conn\Domain;

use App\Domain\Extensions\ExtensionStore;
use App\Domain\Tasks\ModelCostEstimator;
use App\Domain\Tasks\ThreadUsage;
use DateTimeInterface;
use Orbit\Extensions\Conn\Models\ConnModelPrice;

/**
 * Estimates API-equivalent USD cost from `conn_model_prices` at a given Gateway timestamp
 * (docs/reference/conn.md#model-prices). Returns null when the `conn` extension is disabled.
 *
 * @phpstan-import-type Snapshot from ThreadUsage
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
        if ($model === '' || $inputTokens === null || $cachedInputTokens === null || $cacheCreationTokens === null || $outputTokens === null) {
            return null;
        }
        if ($inputTokens < 0 || $cachedInputTokens < 0 || $cacheCreationTokens < 0 || $outputTokens < 0) {
            return null;
        }
        $uncachedInput = $inputTokens - $cachedInputTokens - $cacheCreationTokens;
        if ($uncachedInput < 0) {
            return null;
        }

        $atKey = ConnModelPrice::storageKey($at);
        $price = ConnModelPrice::query()
            ->where('model', $model)
            ->where('effective_from', '<=', $atKey)
            ->orderByDesc('effective_from')
            ->first();

        if (! $price instanceof ConnModelPrice) {
            return null;
        }

        return (
            $uncachedInput * $price->input
            + $cachedInputTokens * $price->cached_input
            + $cacheCreationTokens * $price->cache_creation
            + $outputTokens * $price->output
        ) / 1_000_000;
    }

    /**
     * @param  Snapshot  $snapshot
     * @return Snapshot|null
     */
    public function estimateSnapshot(array $snapshot, ?string $model, DateTimeInterface $at): ?array
    {
        if (! $this->extensions->enabled('conn')) {
            return null;
        }
        if ($snapshot['cost_usd'] !== null) {
            return $snapshot;
        }

        // Aggregate cache bounds must hold even when a per-model breakdown is present.
        if ($snapshot['cache_creation_tokens'] !== null
            && ($snapshot['cached_input_tokens'] + $snapshot['cache_creation_tokens']) > $snapshot['input_tokens']) {
            return $snapshot;
        }

        if ($snapshot['by_model'] !== null && $snapshot['by_model'] !== []) {
            $byModel = $snapshot['by_model'];
            $total = 0.0;
            $anyKnown = false;
            $anyEstimated = false;
            $missingCost = false;
            $sumTokens = 0;
            $sumInput = 0;
            $sumCached = 0;
            $sumCacheCreation = 0;
            $sumOutput = 0;
            $sumCalls = 0;
            foreach ($byModel as $modelName => $entry) {
                $entryTokens = is_int($entry['tokens']) ? $entry['tokens'] : 0;
                $entryInput = is_int($entry['input_tokens']) ? $entry['input_tokens'] : null;
                $entryCached = is_int($entry['cached_input_tokens']) ? $entry['cached_input_tokens'] : null;
                $entryCacheCreation = is_int($entry['cache_creation_tokens']) ? $entry['cache_creation_tokens'] : null;
                $entryOutput = is_int($entry['output_tokens']) ? $entry['output_tokens'] : null;
                $entryCalls = is_int($entry['model_calls']) ? $entry['model_calls'] : 0;
                $sumTokens += $entryTokens;
                $sumCalls += $entryCalls;
                if ($entryInput !== null) {
                    $sumInput += $entryInput;
                }
                if ($entryCached !== null) {
                    $sumCached += $entryCached;
                }
                if ($entryCacheCreation !== null) {
                    $sumCacheCreation += $entryCacheCreation;
                }
                if ($entryOutput !== null) {
                    $sumOutput += $entryOutput;
                }
                if ($entry['cost_usd'] !== null) {
                    if (ThreadUsage::hasModelActivity($entry)) {
                        $total += (float) $entry['cost_usd'];
                        $anyKnown = true;
                    }

                    continue;
                }
                if (! ThreadUsage::hasModelActivity($entry)) {
                    continue;
                }
                // Positive token total with all billable splits zero cannot be priced as $0.
                if ($entryTokens > 0 && ($entryInput ?? 0) === 0 && ($entryOutput ?? 0) === 0) {
                    $missingCost = true;

                    continue;
                }
                $estimated = $this->estimate(
                    (string) $modelName,
                    $entryInput,
                    $entryCached,
                    $entryCacheCreation,
                    $entryOutput,
                    $at,
                );
                if ($estimated === null) {
                    $missingCost = true;
                } else {
                    $byModel[$modelName]['cost_usd'] = $estimated;
                    $total += $estimated;
                    $anyKnown = true;
                    $anyEstimated = true;
                }
            }

            if ($anyEstimated) {
                // Estimated breakdowns must reconcile billable splits exactly with the thread totals.
                if ($sumInput !== $snapshot['input_tokens']
                    || $sumOutput !== $snapshot['output_tokens']
                    || $sumCached !== $snapshot['cached_input_tokens']
                    || ($snapshot['cache_creation_tokens'] !== null && $sumCacheCreation !== $snapshot['cache_creation_tokens'])) {
                    $missingCost = true;
                }
                if ($snapshot['tokens'] > 0 && $snapshot['input_tokens'] === 0 && $snapshot['output_tokens'] === 0) {
                    $missingCost = true;
                }
            } elseif ($anyKnown && ! $missingCost) {
                // Provider-priced subtotals are retained only when they account for all thread usage.
                $coversBillable = $sumInput >= $snapshot['input_tokens'] && $sumOutput >= $snapshot['output_tokens'];
                $coversTotals = $sumTokens >= $snapshot['tokens'] && $sumCalls >= $snapshot['model_calls'];
                if (! $coversBillable && ! $coversTotals) {
                    $missingCost = true;
                }
            }

            return [
                ...$snapshot,
                'cost_usd' => (! $missingCost && $anyKnown) ? $total : null,
                'by_model' => $byModel,
            ];
        }

        if ($model !== null && $model !== '' && ThreadUsage::hasSnapshotActivity($snapshot)) {
            if ($snapshot['tokens'] > 0 && $snapshot['input_tokens'] === 0 && $snapshot['output_tokens'] === 0) {
                return $snapshot;
            }
            $snapshot['cost_usd'] = $this->estimate(
                $model,
                $snapshot['input_tokens'],
                $snapshot['cached_input_tokens'],
                $snapshot['cache_creation_tokens'],
                $snapshot['output_tokens'],
                $at,
            );
        }

        return $snapshot;
    }
}
