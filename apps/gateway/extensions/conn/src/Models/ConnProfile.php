<?php

declare(strict_types=1);

namespace Orbit\Extensions\Conn\Models;

use App\Support\ValidatedData;
use Illuminate\Database\Eloquent\Collection;
use Illuminate\Database\Eloquent\Model;
use Illuminate\Database\Eloquent\Relations\HasMany;
use Illuminate\Support\Carbon;
use Orbit\Extensions\Conn\Domain\ConnProfileSections;
use stdClass;
use UnexpectedValueException;

/**
 * A named set of Conn settings that the Nodes bound to it share.
 *
 * @property int $id
 * @property string $name
 * @property array<string, mixed> $settings
 * @property int $settings_version
 * @property array<string, array{version: int, updated_at: string, updated_by_node_id: int|null}>|null $section_meta
 * @property Carbon $created_at
 * @property Carbon $updated_at
 * @property-read Collection<int, ConnProfileBinding> $bindings
 */
final class ConnProfile extends Model
{
    /** @var list<string> */
    #[\Override]
    protected $fillable = ['name', 'settings', 'settings_version', 'section_meta'];

    #[\Override]
    public function resolveRouteBinding($value, $field = null): ?self
    {
        if ($field === null && (is_int($value) || (is_string($value) && ctype_digit($value)))) {
            $byId = self::query()->whereKey($value)->first();
            if ($byId !== null) {
                return $byId;
            }
        }

        return self::query()->where($field ?? 'name', $value)->first();
    }

    /**
     * Keep nested panel JSON objects intact through reads and subsequent settings writes.
     * Descriptors stored before drivers were introduced represent Orbit panels.
     *
     * @return array<string, mixed>
     */
    public function getSettingsAttribute(string $value): array
    {
        $settings = ValidatedData::object(json_decode($value, true, flags: JSON_THROW_ON_ERROR));
        if (isset($settings['panels'])) {
            $items = data_get(json_decode($value, flags: JSON_THROW_ON_ERROR), 'panels.items');
            if (! is_array($items)) {
                throw new UnexpectedValueException('Stored panel items must be a JSON list.');
            }
            $panels = [];
            foreach ($items as $item) {
                if (! $item instanceof stdClass) {
                    throw new UnexpectedValueException('A stored panel must be a JSON object.');
                }
                $panels[] = get_object_vars($item) + ['driver' => 'orbit'];
            }
            $settings['panels'] = ['schema' => ConnProfileSections::PanelsSchema, 'items' => $panels];
        }

        return $settings;
    }

    /** @return HasMany<ConnProfileBinding, $this> */
    public function bindings(): HasMany
    {
        return $this->hasMany(ConnProfileBinding::class);
    }

    /** @return array<string, string> */
    protected function casts(): array
    {
        return [
            'settings' => 'array',
            'settings_version' => 'integer',
            'section_meta' => 'array',
        ];
    }
}
