<?php

declare(strict_types=1);

namespace Tests\Support;

use Illuminate\Foundation\Testing\RefreshDatabaseState;
use Illuminate\Support\Facades\DB;

/**
 * A migrated copy of the test database for a test that runs the Gateway in another process on its own SQLite file. A child process that
 * migrates its file costs 1.4 to 3.3 s of PHPUnit's 5 s per-test limit; the copy costs milliseconds, because TestCase prepares the migrated
 * in-memory database once per process, before any test's limit starts. For a test class that uses RefreshDatabase or LazilyRefreshDatabase.
 *
 * The copy leaves the test's transaction (VACUUM refuses to run inside it), so the test writes nothing to its own default connection
 * afterwards: the shared database stays as it was migrated, and the next test must not migrate again.
 */
final class MigratedDatabaseCopy
{
    public static function write(string $path): void
    {
        // A lazily refreshing class has not touched the database yet: the first query restores the shared one and opens the transaction.
        DB::select('select 1');
        while (DB::transactionLevel() > 0) {
            DB::rollBack();
        }
        DB::statement('VACUUM INTO ?', [$path]);
        // Connections opened for the copy use real commit callbacks outside the test transaction.
        app()->forgetInstance('db.transactions');
        // Laravel's teardown finds the connection outside a transaction and marks the database unmigrated. It is as migrated as it was.
        test()->beforeApplicationDestroyed(static function (): void {
            RefreshDatabaseState::$migrated = true;
        });
    }
}
