<?php

declare(strict_types=1);

namespace Orbit\Extensions\Conn\Models;

use Illuminate\Database\Eloquent\Model;
use Illuminate\Support\Carbon;

/**
 * A Gateway admin session with a pending revoke on its server, along with any held session labels that still need revocation.
 * See [Unregister a host server](/reference/conn#unregister-a-host-server).
 *
 * @property int $id
 * @property string $environment_id
 * @property string $url
 * @property string $admin_session
 * @property Carbon $admin_session_expires_at
 * @property list<string>|null $held_labels
 * @property Carbon|null $logout_started_at
 * @property Carbon $created_at
 * @property Carbon $updated_at
 */
final class ConnOwedGatewayRevoke extends Model
{
    /** @var list<string> */
    #[\Override]
    protected $fillable = ['environment_id', 'url', 'admin_session', 'admin_session_expires_at', 'held_labels', 'logout_started_at'];

    /** @var list<string> */
    #[\Override]
    protected $hidden = ['admin_session'];

    /** @return array<string, string> */
    protected function casts(): array
    {
        return ['admin_session' => 'encrypted', 'admin_session_expires_at' => 'datetime', 'held_labels' => 'array', 'logout_started_at' => 'datetime'];
    }
}
