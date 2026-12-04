<?php

declare(strict_types=1);

namespace Tests;

use App\Domain\RemotePrograms\RemoteProgramRunner;
use App\Infrastructure\Swamp\SwampHandshakes;
use Illuminate\Contracts\Console\Kernel;
use Illuminate\Foundation\Application;
use Illuminate\Foundation\Bootstrap\HandleExceptions;
use Illuminate\Foundation\Testing\CachedState;
use Illuminate\Foundation\Testing\RefreshDatabase;
use Illuminate\Foundation\Testing\RefreshDatabaseState;
use Illuminate\Foundation\Testing\TestCase as BaseTestCase;
use Illuminate\Foundation\Testing\WithCachedConfig;
use Illuminate\Foundation\Testing\WithCachedRoutes;
use Illuminate\Support\Facades\Facade;
use RuntimeException;
use Tests\Support\FakeRemoteProgramRunner;
use Tests\Support\SeededAgentDigest;
use Tests\Support\TestDatabaseGuard;
use Tests\Support\TestDatabasePreparation;

abstract class TestCase extends BaseTestCase
{
    use WithCachedConfig;
    use WithCachedRoutes;

    public static function setUpBeforeClass(): void
    {
        parent::setUpBeforeClass();

        if (RefreshDatabaseState::$migrated) {
            return;
        }

        if (! isset(class_uses_recursive(static::class)[RefreshDatabase::class])) {
            return;
        }

        self::prepareInMemoryDatabase();
    }

    private static function prepareInMemoryDatabase(): void
    {
        $startedAt = hrtime(true);
        $app = require Application::inferBasePath().'/bootstrap/app.php';
        $app->loadEnvironmentFrom('.env.example');
        TestDatabaseGuard::register($app);
        SeededAgentDigest::register($app);

        try {
            $app->make(Kernel::class)->bootstrap();

            $connectionName = $app['config']->get('database.default');

            if (
                ! is_string($connectionName)
                || $connectionName === ''
                || $app['config']->get("database.connections.{$connectionName}.database") !== ':memory:'
            ) {
                return;
            }

            $connection = $app->make('db')->connection($connectionName);
            $dispatcher = $connection->getEventDispatcher();
            $connection->unsetEventDispatcher();

            try {
                $status = $app->make(Kernel::class)->call('migrate:fresh');

                if ($status !== 0) {
                    throw new RuntimeException("Gateway test database preparation failed with exit code {$status}.");
                }
            } finally {
                if ($dispatcher !== null) {
                    $connection->setEventDispatcher($dispatcher);
                }
            }

            RefreshDatabaseState::$inMemoryConnections[$connectionName] = $connection->getPdo();
            RefreshDatabaseState::$migrated = true;

            $elapsedSeconds = (hrtime(true) - $startedAt) / 1_000_000_000;
            TestDatabasePreparation::report($elapsedSeconds);
        } finally {
            HandleExceptions::flushState();
            Facade::clearResolvedInstances();
            Facade::setFacadeApplication(null);
            Application::setInstance(null);
            $app->flush();
        }
    }

    public function createApplication(): Application
    {
        $app = require Application::inferBasePath().'/bootstrap/app.php';

        // The test application reads the tracked `.env.example`, as CI does, not the untracked `.env`. A checkout
        // without `.env` would otherwise give every test a PHP warning from the environment loader, and a
        // developer's `.env` would make local results differ from CI. Child processes that boot the Gateway
        // themselves, such as `artisan` calls, still read `.env` when it exists.
        $app->loadEnvironmentFrom('.env.example');

        $this->traitsUsedByTest = class_uses_recursive(static::class);

        if (isset(CachedState::$cachedConfig, $this->traitsUsedByTest[WithCachedConfig::class])) {
            $this->markConfigCached($app);
        }

        if (isset(CachedState::$cachedRoutes, $this->traitsUsedByTest[WithCachedRoutes::class])) {
            $app->booting(fn (): mixed => $this->markRoutesCached($app));
        }

        TestDatabaseGuard::register($app);
        SeededAgentDigest::register($app);
        $app->make(Kernel::class)->bootstrap();
        $app->instance(RemoteProgramRunner::class, new FakeRemoteProgramRunner);
        // Each test gets its own handshake ledger: parallel test processes and earlier tests must not share a serve window.
        $ledger = sys_get_temp_dir().'/orbit-test-swamp-handshakes/'.getmypid().'-'.bin2hex(random_bytes(6)).'.json';
        $app->instance(SwampHandshakes::class, new SwampHandshakes($ledger));
        $this->beforeApplicationDestroyed(static function () use ($ledger): void {
            @unlink($ledger);
        });
        $app['config']->set('swamp.ssh_public_key',
            'ssh-ed25519 '.base64_encode(pack('N', 11).'ssh-ed25519'.pack('N', 32).str_repeat('t', 32)));

        return $app;
    }
}
