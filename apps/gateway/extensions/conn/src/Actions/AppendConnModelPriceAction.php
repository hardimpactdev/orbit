<?php

declare(strict_types=1);

namespace Orbit\Extensions\Conn\Actions;

use App\Domain\Shared\ResourceOperationException;
use Carbon\CarbonImmutable;
use Illuminate\Database\QueryException;
use Orbit\Extensions\Conn\Models\ConnModelPrice;

/**
 * Appends one effective-dated model list price to `conn_model_prices` (docs/reference/conn.md#model-prices).
 *
 * Existing rows are never modified; a duplicate `(model, effective_from)` pair fails with HTTP 409.
 */
final readonly class AppendConnModelPriceAction
{
    /**
     * @param  array{model: string, effective_from: CarbonImmutable, input: float, cached_input: float, cache_creation: float, output: float, source_url: ?string}  $payload
     */
    public function execute(array $payload): ConnModelPrice
    {
        $effectiveKey = ConnModelPrice::storageKey($payload['effective_from']);
        $effectiveApi = ConnModelPrice::apiTimestamp($payload['effective_from']);
        $exists = ConnModelPrice::query()
            ->where('model', $payload['model'])
            ->where('effective_from', $effectiveKey)
            ->exists();

        if ($exists) {
            throw new ResourceOperationException(
                'conn.model_price_exists',
                'A price for this model at this effective_from timestamp already exists.',
                409,
                details: [
                    'model' => $payload['model'],
                    'effective_from' => $effectiveApi,
                ],
            );
        }

        try {
            return ConnModelPrice::query()->create([
                'model' => $payload['model'],
                'effective_from' => $effectiveKey,
                'input' => $payload['input'],
                'cached_input' => $payload['cached_input'],
                'cache_creation' => $payload['cache_creation'],
                'output' => $payload['output'],
                'source_url' => $payload['source_url'],
            ]);
        } catch (QueryException $e) {
            if (str_contains(strtolower($e->getMessage()), 'unique')) {
                throw new ResourceOperationException(
                    'conn.model_price_exists',
                    'A price for this model at this effective_from timestamp already exists.',
                    409,
                    details: [
                        'model' => $payload['model'],
                        'effective_from' => $effectiveApi,
                    ],
                );
            }

            throw $e;
        }
    }
}
