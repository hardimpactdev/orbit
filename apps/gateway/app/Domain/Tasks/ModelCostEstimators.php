<?php

declare(strict_types=1);

namespace App\Domain\Tasks;

use DateTimeInterface;
use Illuminate\Container\Attributes\Tag;

/**
 * Resolves the tagged {@see ModelCostEstimator} contributions.
 *
 * Returns the first non-null estimate, or null when no estimator is enabled or no price applies.
 *
 * @phpstan-import-type Snapshot from ThreadUsage
 */
final readonly class ModelCostEstimators
{
    /** @param iterable<ModelCostEstimator> $estimators */
    public function __construct(#[Tag(ModelCostEstimator::class)] private iterable $estimators) {}

    public function estimate(
        string $model,
        ?int $inputTokens,
        ?int $cachedInputTokens,
        ?int $cacheCreationTokens,
        ?int $outputTokens,
        DateTimeInterface $at,
    ): ?float {
        foreach ($this->estimators as $estimator) {
            $cost = $estimator->estimate($model, $inputTokens, $cachedInputTokens, $cacheCreationTokens, $outputTokens, $at);
            if ($cost !== null) {
                return $cost;
            }
        }

        return null;
    }

    /**
     * @param  Snapshot  $snapshot
     * @return Snapshot
     */
    public function estimateSnapshot(array $snapshot, ?string $model, DateTimeInterface $at): array
    {
        foreach ($this->estimators as $estimator) {
            $estimated = $estimator->estimateSnapshot($snapshot, $model, $at);
            if ($estimated !== null) {
                return $estimated;
            }
        }

        return $snapshot;
    }
}
