<?php

declare(strict_types=1);

namespace App\Infrastructure\Extensions;

use App\Domain\Extensions\ExtensionRegistry;
use App\Domain\Shared\ResourceOperationException;
use App\Infrastructure\Processes\CommandDeadline;
use App\Models\Setting;
use Illuminate\Http\Client\ConnectionException;
use Illuminate\Http\Request;
use Illuminate\Support\Facades\Http;
use PDO;
use stdClass;

final readonly class RustExtensionList
{
    public function __construct(private ExtensionRegistry $registry, private CommandDeadline $deadline) {}

    /** @return array<string, bool>|null Null leaves the whole list with the stock reader. */
    public function read(Request $request): ?array
    {
        $socket = config()->string('orbit.rust_extension_read_socket');
        if ($socket === '' || ! $request->isMethod('GET')) {
            return null;
        }

        [$device, $inode] = $this->store();
        $catalog = $this->registry->names();
        $query = [
            'catalog' => json_encode($catalog, JSON_THROW_ON_ERROR),
            'device' => $device,
            'inode' => $inode,
        ];

        try {
            $reply = Http::withoutRedirecting()->connectTimeout(1)->timeout($this->deadline->cap(15))
                ->withOptions(['proxy' => '', 'curl' => [CURLOPT_UNIX_SOCKET_PATH => $socket]])
                ->withHeaders([
                    'X-Orbit-Ingress-Peer' => $request->server->getString('REMOTE_ADDR'),
                    'X-Orbit-Request-Id' => $request->attributes->getString('orbit.request_id'),
                ])
                ->acceptJson()->get('http://127.0.0.1/api/v1/extensions', $query);
        } catch (ConnectionException) {
            throw new ResourceOperationException('extension.gateway_unavailable', 'The Gateway could not reach the extension reader.', 503);
        }

        $answer = $reply->object();
        if ($reply->status() === 503 && $answer instanceof stdClass && get_object_vars($answer) === ['kind' => 'store_identity_mismatch']) {
            throw self::storeMismatch();
        }
        if ($reply->ok() && $answer instanceof stdClass) {
            if (get_object_vars($answer) === ['kind' => 'protected']) {
                return null;
            }
            if (($answer->kind ?? null) === 'switches' && count(get_object_vars($answer)) === 2
                && is_array($answer->switches ?? null) && count($answer->switches) === count($catalog)) {
                return $this->switches($catalog, $answer->switches);
            }
        }

        throw self::invalidReply();
    }

    /** @return array{int, int} */
    private function store(): array
    {
        $connection = (new Setting)->getConnection();
        $path = $connection->getDatabaseName();
        if ($connection->getDriverName() !== 'sqlite' || ! str_starts_with($path, '/')
            || $connection->getRawReadPdo() !== null || ! ($connection->getRawPdo() instanceof PDO)) {
            throw self::storeMismatch();
        }

        clearstatcache(true, $path);
        $configured = @stat($path);
        if ($configured === false || ($configured['mode'] & 0170000) !== 0100000 || realpath($path) !== $path
            || $configured['dev'] < 0 || $configured['ino'] <= 0
            || config()->string('orbit.rust_extension_read_store') !== $configured['dev'].':'.$configured['ino']) {
            throw self::storeMismatch();
        }

        // Ordinary admission has already opened the Gateway PDO. Verify its canonical main file
        // is open in this process under the qualified stable-file contract, without another SQL query.
        foreach (glob('/proc/self/fd/[0-9]*') ?: [] as $descriptor) {
            if (@readlink($descriptor) !== $path) {
                continue;
            }

            clearstatcache(true, $descriptor);
            $opened = @stat($descriptor);
            if ($opened !== false && $opened['dev'] === $configured['dev'] && $opened['ino'] === $configured['ino']) {
                return [$opened['dev'], $opened['ino']];
            }
        }

        throw self::storeMismatch();
    }

    /**
     * @param  list<string>  $catalog
     * @param  array<array-key, mixed>  $rows
     * @return array<string, bool>
     */
    private function switches(array $catalog, array $rows): array
    {
        $switches = [];
        foreach ($catalog as $index => $slug) {
            $row = $rows[$index] ?? null;
            if (! is_array($row) || ! array_is_list($row) || count($row) !== 2 || $row[0] !== $slug || ! is_bool($row[1])) {
                throw self::invalidReply();
            }
            $switches[$slug] = $row[1];
        }

        return $switches;
    }

    private static function storeMismatch(): ResourceOperationException
    {
        return new ResourceOperationException('extension.gateway_store_mismatch', 'The extension reader does not have the qualified Gateway database.', 503);
    }

    private static function invalidReply(): ResourceOperationException
    {
        return new ResourceOperationException('extension.gateway_read_failed', 'The Gateway could not read the extension switches.', 503);
    }
}
