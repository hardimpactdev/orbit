<?php

declare(strict_types=1);

namespace App\Models;

use Illuminate\Database\Eloquent\Model;

/**
 * A Conn provider instance that the routed-client converge owns on an agent Node (RoutedClientPlan).
 *
 * @property int $id
 * @property int $node_id
 * @property string $environment_id The Conn Server registration the instance was applied to.
 * @property string $instance_id
 * @property string|null $digest The digest of the instance last applied enabled; null once disabled.
 */
final class RoutedClientInstance extends Model
{
    protected $fillable = ['node_id', 'environment_id', 'instance_id', 'digest'];

    /** @return array<string, string|null> */
    public static function owned(int $nodeId, string $environmentId): array
    {
        $owned = [];
        foreach (self::query()->where('node_id', $nodeId)->where('environment_id', $environmentId)->orderBy('instance_id')->get() as $row) {
            $owned[$row->instance_id] = $row->digest;
        }

        return $owned;
    }

    /** @param  array<string, string|null>  $owned */
    public static function record(int $nodeId, string $environmentId, array $owned): void
    {
        foreach ($owned as $instance => $digest) {
            self::query()->updateOrCreate(['node_id' => $nodeId, 'environment_id' => $environmentId, 'instance_id' => $instance], ['digest' => $digest]);
        }
    }
}
