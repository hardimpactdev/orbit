<?php

declare(strict_types=1);

namespace Orbit\Extensions\Conn\Models;

use Carbon\CarbonImmutable;
use Illuminate\Database\Eloquent\Model;

/**
 * Append-only, effective-dated model list price (USD per 1M tokens) for API-equivalent cost estimation
 * (docs/reference/conn.md#model-prices).
 *
 * @property int $id
 * @property string $model
 * @property CarbonImmutable $effective_from
 * @property float $input
 * @property float $cached_input
 * @property float $cache_creation
 * @property float $output
 * @property string|null $source_url
 * @property CarbonImmutable|null $created_at
 */
final class ConnModelPrice extends Model
{
    public const null UPDATED_AT = null;

    /** @var list<string> */
    #[\Override]
    protected $fillable = [
        'model',
        'effective_from',
        'input',
        'cached_input',
        'cache_creation',
        'output',
        'source_url',
    ];

    /** @return array<string, mixed> */
    public function toApiArray(): array
    {
        return [
            'id' => $this->id,
            'model' => $this->model,
            'effective_from' => $this->effective_from->utc()->toIso8601ZuluString(),
            'input' => $this->input,
            'cached_input' => $this->cached_input,
            'cache_creation' => $this->cache_creation,
            'output' => $this->output,
            'source_url' => $this->source_url,
            'created_at' => $this->created_at?->utc()->toIso8601ZuluString(),
        ];
    }

    /** @return array<string, string> */
    protected function casts(): array
    {
        return [
            'effective_from' => 'immutable_datetime',
            'input' => 'float',
            'cached_input' => 'float',
            'cache_creation' => 'float',
            'output' => 'float',
            'created_at' => 'immutable_datetime',
        ];
    }
}
