<?php

declare(strict_types=1);

namespace Orbit\Extensions\Conn\Models;

use Illuminate\Database\Eloquent\Model;
use Illuminate\Support\Carbon;

/**
 * A Gateway admin session that no longer has a holder, with a pending revoke on its server.
 *
 * @property int $id
 * @property string $environment_id
 * @property string $url
 * @property string $admin_session
 * @property Carbon $admin_session_expires_at
 * @property Carbon $created_at
 * @property Carbon $updated_at
 */
final class ConnOwedGatewayRevoke extends Model
{
    /** @var list<string> */
    #[\Override]
    protected $fillable = ['environment_id', 'url', 'admin_session', 'admin_session_expires_at'];

    /** @var list<string> */
    #[\Override]
    protected $hidden = ['admin_session'];

    /** @return array<string, string> */
    protected function casts(): array
    {
        return ['admin_session' => 'encrypted', 'admin_session_expires_at' => 'datetime'];
    }
}
