<?php

declare(strict_types=1);

namespace App\Infrastructure\Engine;

use App\Models\Operation;
use Illuminate\Database\Connection;

final class WritableGatewayStore
{
    /** @return array{device: string, inode: string}|null */
    public static function identity(Connection $connection, string $pin): ?array
    {
        $path = $connection->getDatabaseName();
        if ($connection !== (new Operation)->getConnection() || $connection->getDriverName() !== 'sqlite'
            || $connection->getRawReadPdo() !== null || $connection->transactionLevel() !== 0 || ! str_starts_with($path, '/')) {
            return null;
        }
        clearstatcache(true, $path);
        $configured = @stat($path);
        if ($configured === false || ($configured['mode'] & 0170000) !== 0100000 || realpath($path) !== $path
            || $configured['ino'] <= 0 || $pin !== $configured['dev'].':'.$configured['ino']) {
            return null;
        }

        // Query the actual write PDO's main filename. Under the stable-file pin it must have a writable descriptor for that inode.
        foreach ($connection->selectFromWriteConnection('PRAGMA database_list') as $database) {
            if (($database->name ?? null) === 'main' && ($database->file ?? null) === $path) {
                foreach (glob('/proc/self/fd/[0-9]*') ?: [] as $descriptor) {
                    if (@readlink($descriptor) !== $path) {
                        continue;
                    }
                    $opened = @stat($descriptor);
                    $info = @file_get_contents('/proc/self/fdinfo/'.basename($descriptor));
                    if ($opened !== false && $opened['dev'] === $configured['dev'] && $opened['ino'] === $configured['ino']
                        && is_string($info) && preg_match('/^flags:\s+([0-7]+)$/m', $info, $flags) === 1 && (octdec($flags[1]) & 3) === 2) {
                        return ['device' => (string) $opened['dev'], 'inode' => (string) $opened['ino']];
                    }
                }
            }
        }

        return null;
    }
}
