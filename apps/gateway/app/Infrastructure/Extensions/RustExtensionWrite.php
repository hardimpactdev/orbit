<?php

declare(strict_types=1);

namespace App\Infrastructure\Extensions;

use App\Domain\Extensions\ExtensionRegistry;
use App\Domain\Shared\ResourceOperationException;
use App\Infrastructure\Processes\CommandDeadline;
use App\Infrastructure\Settings\WritableGatewayStore;
use Illuminate\Http\Client\ConnectionException;
use Illuminate\Http\Request;
use Illuminate\Support\Facades\Http;
use PDOException;
use stdClass;

final readonly class RustExtensionWrite
{
    public function __construct(
        private ExtensionRegistry $registry,
        private WritableGatewayStore $store,
        private CommandDeadline $deadline,
    ) {}

    /** False leaves the command on its stock PHP settings path. */
    public function write(Request $request, string $extension, bool $enabled): bool
    {
        $action = $enabled ? 'enable' : 'disable';
        $socket = config()->string("orbit.rust_extension_{$action}_socket");
        if ($socket === '' || $extension !== 'documents' || ! $request->isMethod('POST')
            || ! $request->routeIs("extension:$action")
            || $this->registry->names() !== ['tasks', 'ai-router', 'documents', 'vault', 'conn']) {
            return false;
        }

        try {
            $identity = $this->store->identity(config()->string('orbit.rust_extension_write_store'));
        } catch (PDOException) {
            throw self::storeMismatch();
        }
        if ($identity === null) {
            throw self::storeMismatch();
        }

        $requestId = $request->attributes->getString('orbit.request_id');
        try {
            $reply = Http::withoutRedirecting()->connectTimeout(1)->timeout($this->deadline->cap(15))
                ->withOptions(['proxy' => '', 'curl' => [CURLOPT_UNIX_SOCKET_PATH => $socket]])
                ->withHeaders([
                    'X-Orbit-Ingress-Peer' => $request->server->getString('REMOTE_ADDR'),
                    'X-Orbit-Request-Id' => $requestId,
                ])
                ->acceptJson()->post("http://127.0.0.1/api/v1/private/extensions/documents/$action", $identity);
        } catch (ConnectionException) {
            throw self::writeFailed();
        }

        $answer = $reply->object();
        if ($reply->status() === 503 && $answer instanceof stdClass && get_object_vars($answer) === ['kind' => 'store_identity_mismatch']) {
            throw self::storeMismatch();
        }
        $outcomes = $enabled ? ['inserted', 'updated', 'already_enabled'] : ['deleted', 'already_absent'];
        if (! $reply->ok() || ! $answer instanceof stdClass || count(get_object_vars($answer)) !== 2
            || ($answer->request_id ?? null) !== $requestId || ! in_array($answer->kind ?? null, $outcomes, true)) {
            throw self::writeFailed();
        }

        return true;
    }

    private static function storeMismatch(): ResourceOperationException
    {
        return new ResourceOperationException('extension.gateway_store_mismatch', 'The extension writer does not have the qualified Gateway database.', 503);
    }

    private static function writeFailed(): ResourceOperationException
    {
        return new ResourceOperationException('extension.gateway_write_failed', 'The Gateway could not complete the extension settings write.', 503);
    }
}
