<?php

declare(strict_types=1);

namespace Orbit\Extensions\Conn\Models;

use Illuminate\Database\Eloquent\Model;
use Illuminate\Support\Carbon;

/**
 * One Conn thread's usage snapshot, as its Conn Server sent it (docs/reference/conn.md#thread-usage). `usage` counts input with its
 * cache. `body_hash` tells an identical replay of a revision from a different body of the same revision.
 *
 * @property int $id
 * @property int $conn_environment_id
 * @property string $thread_id
 * @property string|null $parent_thread_id
 * @property string $root_thread_id
 * @property int $revision
 * @property string|null $driver
 * @property string|null $provider_instance_id
 * @property string|null $model
 * @property array<string, mixed> $usage
 * @property string $body_hash
 * @property Carbon $created_at
 * @property Carbon $updated_at
 */
final class ConnThreadUsage extends Model
{
    /** @var list<string> */
    #[\Override]
    protected $fillable = ['conn_environment_id', 'thread_id', 'parent_thread_id', 'root_thread_id', 'revision', 'driver', 'provider_instance_id', 'model', 'usage', 'body_hash'];

    /** @return array<string, string> */
    protected function casts(): array
    {
        return ['conn_environment_id' => 'integer', 'revision' => 'integer', 'usage' => 'array'];
    }
}
