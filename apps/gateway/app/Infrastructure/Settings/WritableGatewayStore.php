<?php

declare(strict_types=1);

namespace App\Infrastructure\Settings;

use App\Models\Setting;
use PDO;

final class WritableGatewayStore
{
    /** @return array{device: int, inode: int}|null */
    public function identity(string $releasePin): ?array
    {
        $connection = (new Setting)->getConnection();
        $path = $connection->getDatabaseName();
        if ($connection->getDriverName() !== 'sqlite' || $connection->getRawReadPdo() !== null
            || ! str_starts_with($path, '/')) {
            return null;
        }

        $pdo = $connection->getPdo();
        if (! $pdo instanceof PDO || $pdo->getAttribute(PDO::ATTR_DRIVER_NAME) !== 'sqlite' || $pdo->inTransaction()) {
            return null;
        }

        $databases = $pdo->query('PRAGMA database_list');
        if ($databases === false) {
            return null;
        }
        $main = array_find($databases->fetchAll(PDO::FETCH_ASSOC),
            static fn (array $attachment): bool => $attachment['name'] === 'main')['file'] ?? null;
        $databases->closeCursor();
        if ($main !== $path) {
            return null;
        }

        clearstatcache(true, $path);
        $configured = @stat($path);
        if ($configured === false || ($configured['mode'] & 0170000) !== 0100000 || realpath($path) !== $path
            || $configured['dev'] < 0 || $configured['ino'] <= 0
            || $releasePin !== $configured['dev'].':'.$configured['ino']) {
            return null;
        }

        // The PDO names the actual main file. The matched release keeps that file fixed while
        // both processes are running, so correlate the pin to an open descriptor of this process.
        foreach (glob('/proc/self/fd/[0-9]*') ?: [] as $descriptor) {
            if (@readlink($descriptor) !== $path) {
                continue;
            }

            clearstatcache(true, $descriptor);
            $opened = @stat($descriptor);
            if ($opened !== false && $opened['dev'] === $configured['dev'] && $opened['ino'] === $configured['ino']) {
                return ['device' => $opened['dev'], 'inode' => $opened['ino']];
            }
        }

        return null;
    }
}
