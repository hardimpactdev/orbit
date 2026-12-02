<?php

declare(strict_types=1);

namespace Tests\Support;

use RuntimeException;

final class TestDatabasePreparation
{
    public const LogFileVariable = 'ORBIT_TEST_DB_PREP_LOG';

    public static function bootstrap(): void
    {
        if (getenv('PARATEST') !== false || getenv(self::LogFileVariable) !== false) {
            return;
        }

        $logFile = sys_get_temp_dir().'/orbit-gateway-test-db-prep-'.getmypid().'-'.bin2hex(random_bytes(6)).'.log';

        if (! putenv(self::LogFileVariable.'='.$logFile)) {
            throw new RuntimeException('Could not set the '.self::LogFileVariable.' test environment variable.');
        }

        $_ENV[self::LogFileVariable] = $logFile;
        $_SERVER[self::LogFileVariable] = $logFile;

        register_shutdown_function(static function () use ($logFile): void {
            if (! is_file($logFile)) {
                return;
            }

            $contents = file_get_contents($logFile);
            @unlink($logFile);

            if (is_string($contents) && $contents !== '') {
                fwrite(STDERR, $contents);
            }
        });
    }

    public static function report(float $elapsedSeconds): void
    {
        $token = getenv('TEST_TOKEN');
        $worker = is_string($token) && $token !== '' ? "worker {$token}" : 'serial';
        $line = sprintf("Prepared Gateway test database (%s) in %.3fs\n", $worker, $elapsedSeconds);

        $logFile = getenv(self::LogFileVariable);

        if (getenv('PARATEST') !== false && is_string($logFile) && $logFile !== '') {
            file_put_contents($logFile, $line, FILE_APPEND | LOCK_EX);

            return;
        }

        fwrite(STDERR, $line);
    }
}
