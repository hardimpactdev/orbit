<?php

declare(strict_types=1);

use App\Actions\ProjectDefinitions\ReplaceProcessDefinitionAction;
use App\Data\ProjectDefinitions\ProjectDefinitionInputData;
use App\Models\ProcessDefinition;
use Illuminate\Foundation\Testing\RefreshDatabase;
use Illuminate\Foundation\Testing\RefreshDatabaseState;
use Illuminate\Support\Facades\Concurrency;
use Illuminate\Support\Facades\DB;

require_once __DIR__.'/ContainerInstanceHelpers.php';

// The class prepares the migrated in-memory database once per process, before any test's 5 s limit starts (TestCase::setUpBeforeClass).
// A migrate:fresh in the test took 1.4 to 3.3 s of that limit on an idle host and failed it under parallel CI load.
uses(RefreshDatabase::class);

it('commits both concurrent sparse edits made from the same stored definition', function (): void {
    $file = tempnam(sys_get_temp_dir(), 'orbit-gateway-test-definition-');
    $this->beforeApplicationDestroyed(static function () use ($file): void {
        DB::purge();
        // RefreshDatabase's teardown found its connection on the file, outside a transaction, and marked the database unmigrated.
        // The shared in-memory database is as migrated as it was: the next test must not migrate again.
        RefreshDatabaseState::$migrated = true;
        foreach ([$file, $file.'-wal', $file.'-shm', $file.'.0', $file.'.1'] as $path) {
            if (is_file($path)) {
                unlink($path);
            }
        }
    });
    // The test's copy of the migrated database is a file the two child processes open. VACUUM refuses to run inside the test's
    // transaction, and the shared in-memory database stays as it was migrated.
    DB::rollBack();
    DB::statement('VACUUM INTO ?', [$file]);
    DB::purge();
    config(['database.connections.sqlite.database' => $file]);
    $project = containerDefaultProject();
    $original = ['runtime' => 'systemd', 'command' => ['/usr/bin/worker', '--api-token=synthetic-secret'],
        'environment' => ['TOKEN' => 'synthetic-environment-secret'], 'keep_alive' => false, 'restart_policy' => 'never'];
    $definition = ProcessDefinition::query()->create(['project_id' => $project->id, 'name' => 'worker',
        'environments' => ['development'], 'spec' => $original]);
    $id = $definition->id;
    $tasks = [];
    foreach ([['keep_alive' => true], ['restart_policy' => 'always']] as $index => $change) {
        $tasks[] = Closure::bind(static function () use ($file, $id, $index, $change): bool {
            config(['database.connections.sqlite.database' => $file]);
            DB::purge();
            $stale = ProcessDefinition::query()->findOrFail($id);
            touch($file.'.'.$index);
            // The children boot the application in parallel, and a loaded host skews their starts by seconds.
            $deadline = microtime(true) + 4;
            while (! is_file($file.'.'.(1 - $index))) {
                if (microtime(true) >= $deadline) {
                    throw new RuntimeException('The other sparse edit did not reach the barrier.');
                }
                usleep(1000);
            }
            app(ReplaceProcessDefinitionAction::class)->execute(
                $stale, new ProjectDefinitionInputData('worker', ['development'], $change),
            );

            return true;
        }, null, null);
    }

    expect(Concurrency::driver('process')->run($tasks, timeout: 5))->toBe([true, true]);
    expect($definition->refresh()->spec)->toBe([...$original, 'keep_alive' => true, 'restart_policy' => 'always']);
});
