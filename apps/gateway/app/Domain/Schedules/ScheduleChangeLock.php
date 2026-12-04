<?php

declare(strict_types=1);

namespace App\Domain\Schedules;

use App\Domain\Shared\ResourceOperationException;
use Closure;

final class ScheduleChangeLock
{
    /** @template T
     *
     * @param  Closure(): T  $change
     * @return T
     */
    public static function run(string $id, Closure $change): mixed
    {
        if (preg_match('/\A[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}\z/D', $id) !== 1) {
            throw self::busy();
        }
        $directory = config()->string('orbit.home').'/locks/schedule-changes';
        if (! is_dir($directory) && ! @mkdir($directory, 0700, true) && ! is_dir($directory)) {
            throw self::busy();
        }

        // Rust opens the same file. Leave the inode in place when releasing the lock.
        $path = $directory.'/'.$id.'.lock';
        $handle = @fopen($path, 'c+');
        if ($handle === false) {
            throw self::busy();
        }
        try {
            if (! @chmod($path, 0600)) {
                throw self::busy();
            }
            $deadline = hrtime(true) + 35_000_000_000;
            while (! flock($handle, LOCK_EX | LOCK_NB, $wouldBlock)) {
                if (! $wouldBlock || hrtime(true) >= $deadline) {
                    throw self::busy();
                }
                usleep(10_000);
            }

            return $change();
        } finally {
            fclose($handle);
        }
    }

    private static function busy(): ResourceOperationException
    {
        return new ResourceOperationException('operation.target_busy', 'Another Operation owns this target.', 409);
    }
}
