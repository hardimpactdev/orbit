<?php

declare(strict_types=1);

namespace App\Domain\Instances;

/**
 * Whether a seed take's seed is composable (`instance_runtimes.seed_composable`; docs/reference/gateway-engine.md#instancecreate):
 * it holds `/etc/orbit/seed-manifest.json` and a converted app account, as the seed writer reports in the run's result. A result
 * that reports neither is unknown (null), and a default with no fact is not composable.
 */
final class InstanceSeedFact
{
    /** @param array<array-key, mixed> $result */
    public static function composable(array $result): ?bool
    {
        $manifest = $result['seed_manifest'] ?? null;
        $account = $result['app_account_converted'] ?? null;

        return is_bool($manifest) && is_bool($account) ? $manifest && $account : null;
    }
}
