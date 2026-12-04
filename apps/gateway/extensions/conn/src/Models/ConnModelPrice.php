<?php

declare(strict_types=1);

namespace Orbit\Extensions\Conn\Models;

use Carbon\CarbonImmutable;
use DateTimeInterface;
use Illuminate\Database\Eloquent\Model;

/**
 * Append-only, effective-dated model list price (USD per 1M tokens) for API-equivalent cost estimation
 * (docs/reference/conn.md#model-prices).
 *
 * `effective_from` is stored as canonical UTC microsecond ISO-8601 (`Y-m-d\TH:i:s.u\Z`) so SQLite
 * lexicographical ordering, uniqueness checks, and lookups preserve full subsecond precision.
 *
 * @property int $id
 * @property string $model
 * @property string $effective_from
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

    /** Formats a timestamp to the canonical UTC microsecond storage key (`Y-m-d\TH:i:s.u\Z`). */
    public static function storageKey(DateTimeInterface $at): string
    {
        return CarbonImmutable::instance($at)->utc()->format('Y-m-d\TH:i:s.u\Z');
    }

    /** Formats a timestamp for API readback, preserving subsecond precision when non-zero. */
    public static function apiTimestamp(DateTimeInterface $at): string
    {
        $utc = CarbonImmutable::instance($at)->utc();

        return $utc->microsecond === 0 ? $utc->toIso8601ZuluString() : $utc->format('Y-m-d\TH:i:s.u\Z');
    }

    /** @return array<string, mixed> */
    public function toApiArray(): array
    {
        $effective = CarbonImmutable::parse($this->effective_from)->utc();

        return [
            'id' => $this->id,
            'model' => $this->model,
            'effective_from' => self::apiTimestamp($effective),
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
            'input' => 'float',
            'cached_input' => 'float',
            'cache_creation' => 'float',
            'output' => 'float',
            'created_at' => 'immutable_datetime',
        ];
    }
}
