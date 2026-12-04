<?php

declare(strict_types=1);

namespace App\Infrastructure\GitHub;

use App\Domain\Shared\ResourceOperationException;
use App\Infrastructure\Processes\CommandDeadline;
use App\Infrastructure\Settings\WritableGatewayStore;
use App\Models\Setting;
use Illuminate\Database\SQLiteConnection;
use Illuminate\Http\Client\ConnectionException;
use Illuminate\Http\Request;
use Illuminate\Support\Facades\DB;
use Illuminate\Support\Facades\Http;
use PDOException;

final readonly class RustGitHubAppDestroy
{
    public function __construct(private CommandDeadline $deadline) {}

    /** The metadata projection is specific to the enabled, unsplit SQLite route. */
    public function eligible(): bool
    {
        if (config()->string('orbit.rust_github_app_destroy_socket') === '') {
            return false;
        }
        $connection = (new Setting)->getConnection();

        return $connection instanceof SQLiteConnection && $connection === DB::connection()
            && $connection->getRawReadPdo() === null && $connection->transactionLevel() === 0;
    }

    public function delete(Request $request, int $appId): void
    {
        try {
            $pin = app(WritableGatewayStore::class)->identity(config()->string('orbit.rust_extension_write_store'));
        } catch (PDOException) {
            throw self::unavailable();
        }
        if ($pin === null) {
            throw self::unavailable();
        }
        $requestId = $request->attributes->getString('orbit.request_id');

        try {
            $reply = Http::withoutRedirecting()->connectTimeout($this->deadline->cap(1))->timeout($this->deadline->cap(15))
                ->withOptions(['proxy' => '', 'curl' => [CURLOPT_UNIX_SOCKET_PATH => config()->string('orbit.rust_github_app_destroy_socket')]])
                ->withHeaders(['X-Orbit-Ingress-Peer' => $request->server->getString('REMOTE_ADDR'), 'X-Orbit-Request-Id' => $requestId])
                ->acceptJson()->post('http://127.0.0.1/api/v1/private/github/app/destroy', [
                    'app_id' => $appId, 'device' => $pin['device'], 'inode' => $pin['inode'],
                ]);
        } catch (ConnectionException) {
            throw self::unavailable();
        }

        $ack = $reply->json();
        if (! is_array($ack) || count($ack) !== 3 || ($ack['request_id'] ?? null) !== $requestId || ($ack['app_id'] ?? null) !== $appId) {
            throw self::unavailable();
        }
        if ($reply->status() === 409 && ($ack['outcome'] ?? null) === 'app_changed') {
            throw new ResourceOperationException('github.app_destroy_conflict', 'The stored GitHub App changed during removal.', 409);
        }
        if ($reply->status() !== 200 || ($ack['outcome'] ?? null) !== 'committed') {
            throw self::unavailable();
        }
    }

    private static function unavailable(): ResourceOperationException
    {
        return new ResourceOperationException('github.app_destroy_unavailable', 'The Gateway could not verify removal of the stored GitHub App.', 503);
    }
}
