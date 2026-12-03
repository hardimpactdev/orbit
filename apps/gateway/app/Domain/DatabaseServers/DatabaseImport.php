<?php

declare(strict_types=1);

namespace App\Domain\DatabaseServers;

use App\Domain\DatabaseConnections\DatabaseDriver;
use App\Domain\Shared\ResourceOperationException;

/**
 * database:import (docs/cli/database/import.mdx): the path rule, the one argv the run sends over SSH, and the reading of
 * its one result line. The shell runs as the Node's SSH user without sudo, so it opens only a file that user can open;
 * it then requires the open file to have exactly the given path (no symbolic link), to be regular and to be owned by
 * that user. The client runs in a throwaway container of the server's image on the server's network and logs in as the
 * owner over TCP at the server container's own address, never its loopback, which the PostgreSQL image trusts. The password
 * comes from the first stdin line.
 *
 * A dump is caller text, and the client would run a client command in it. That container shares the Docker network with
 * other servers, so the client never runs one: psql reads the dump after Orbit's own `\restrict <random key>`, which
 * refuses every backslash command but `\unrestrict` with that key. A pg_dump plain dump has its own `\restrict` after its
 * header comment and the matching `\unrestrict` at its end; those two lines are dropped, never others. mysql runs with its commands
 * (such as system and source) off; a client without these options refuses to start.
 */
final class DatabaseImport
{
    /** The step's time limit: a 2 GB dump at 1 MB/s with room for both table counts. */
    public const int TimeoutSeconds = 3600;

    private const string PATH = '#\A(?:/[A-Za-z0-9_.-]+)+\.sql(?:\.gz)?\z#D';

    private const string NAME = '/\A[A-Za-z0-9_]{1,64}\z/D';

    private const string IMAGE = '/\A[A-Za-z0-9][A-Za-z0-9._\/:@-]*\z/D';

    private const string LINE = '/^orbit-import outcome=(ok|failed|file_refused|login_failed|not_empty) state=(done|unchanged|empty|partial|unknown)'
        .'(?: exit=(\d+))?(?: bytes=(\d+))?(?: tables=(\d+|unknown))?(?: error=([A-Za-z0-9 ()]{1,64}))?$/m';

    /** The Gateway's half of the path rule; the Node checks the open file. */
    public static function path(string $path): string
    {
        if (strlen($path) > 1024 || preg_match(self::PATH, $path) !== 1 || preg_match('#/\.{1,2}(?:/|\z)#', $path) === 1) {
            throw new ResourceOperationException('database.import_path_invalid',
                'The file must be an absolute path ending in .sql or .sql.gz, with only letters, digits, ".", "_", "-" and "/", and no "." or ".." part.', 422);
        }

        return $path;
    }

    /**
     * The argv for official SSH exec: run as the Node's SSH user, password line on stdin.
     *
     * @return list<string>
     */
    public static function argv(DatabaseDriver $driver, string $file, string $container, string $image, string $user, string $database): array
    {
        if (! in_array($driver, [DatabaseDriver::Mysql, DatabaseDriver::Pgsql], true) || preg_match(self::NAME, $user) !== 1
            || preg_match(self::NAME, $database) !== 1 || preg_match(self::IMAGE, $image) !== 1
            || preg_match('/\A[a-z0-9][a-z0-9-]*\z/D', $container) !== 1) {
            throw new ResourceOperationException('database.import_unsupported', 'The connection is not a MySQL or PostgreSQL database on a Database server.', 422);
        }

        $script = file_get_contents(__DIR__.'/database-import.sh');
        if ($script === false) {
            throw new \RuntimeException('The database import script could not be loaded.');
        }

        return ['timeout', (string) self::TimeoutSeconds, 'bash', '-c', rtrim($script, "\n"), 'bash', self::path($file), $container, $image,
            $driver->value, $user, $database];
    }

    /**
     * The run's result line as the Operation's error code and result. No table name or data is in it.
     *
     * @return array{error_code: ?string, result: array<string, int|string|null>}
     */
    public static function outcome(string $output): array
    {
        if (preg_match_all(self::LINE, $output, $matches, PREG_SET_ORDER) !== 1) {
            return ['error_code' => 'database.import_failed', 'result' => ['database_state' => 'unknown']];
        }
        [, $outcome, $state] = $matches[0];
        $number = static fn (int $index): ?int => ($matches[0][$index] ?? '') === '' || $matches[0][$index] === 'unknown' ? null : (int) $matches[0][$index];
        $result = array_filter(['database_state' => $state === 'done' ? null : $state, 'exit_code' => $number(3), 'bytes_read' => $number(4),
            'tables' => $number(5), 'error' => ($matches[0][6] ?? '') === '' ? null : $matches[0][6]], static fn (mixed $value): bool => $value !== null);

        return ['error_code' => match ($outcome) {
            'ok' => null,
            'file_refused' => 'database.import_file_refused',
            'login_failed' => 'database.import_login_failed',
            'not_empty' => 'database.not_empty',
            default => 'database.import_failed',
        }, 'result' => $result];
    }
}
