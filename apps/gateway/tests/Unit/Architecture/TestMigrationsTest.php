<?php

declare(strict_types=1);

// docs/reference/implementation-loop.md#gateway-test-time-limits: a migration inside a test costs 1.4 to 3.3 s of PHPUnit's 5 s limit,
// and under a loaded CI runner it ends the test. TestCase migrates the in-memory database once per process, before any test's limit starts.
it('runs no migration inside a test but those that name their reason', function (): void {
    $reasons = [
        'tests/TestCase.php' => 'prepares the shared in-memory database once per process, before the limit of any test',
        'tests/Feature/NestedFleetRecordsTest.php' => 'runs the migrations before and at one migration on its own in-memory database, which is what it proves',
        'tests/Feature/Extensions/Conn/ConnModelPricesTest.php' => 'runs `migrate` on a database that is already migrated, to prove an extension loads its migrations',
    ];
    $found = [];
    foreach (new RecursiveIteratorIterator(new RecursiveDirectoryIterator(base_path('tests'), FilesystemIterator::SKIP_DOTS)) as $file) {
        $relative = 'tests/'.ltrim(substr((string) $file, strlen(base_path('tests'))), '/');
        if ($file->getExtension() !== 'php' || $relative === 'tests/Unit/Architecture/TestMigrationsTest.php') {
            continue;
        }
        // The call outside comments, not a word of a string: `migrate:fresh` or `migrate` as the command name of Artisan.
        $code = '';
        foreach (token_get_all((string) file_get_contents((string) $file)) as $token) {
            if (! is_array($token) || ! in_array($token[0], [T_COMMENT, T_DOC_COMMENT], true)) {
                $code .= is_array($token) ? $token[1] : $token;
            }
        }
        if (preg_match('/(?:Artisan::call|->artisan|->call)\(\s*[\'"]migrate(?::fresh|:rollback)?[\'"]/', $code) === 1) {
            $found[] = $relative;
        }
    }
    // A file may drop its migration and stay listed; a new file that migrates must name its reason.
    expect(array_values(array_diff($found, array_keys($reasons))))->toBe([]);
});
