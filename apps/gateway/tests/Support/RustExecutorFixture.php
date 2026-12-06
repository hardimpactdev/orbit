<?php

declare(strict_types=1);

namespace Tests\Support;

use App\Infrastructure\Engine\EngineBus;
use Basis\Nats\Client;
use Basis\Nats\Message\Payload;
use Illuminate\Support\Facades\DB;
use Illuminate\Support\Facades\Http;
use RuntimeException;

/**
 * A Rust worker that serves this test's database and a Node executor that reports the given actions and features, so
 * `RustReceiptPlan::available` answers as on a fleet whose executor can run a plan. Call it before the first query that
 * needs the file database.
 */
final class RustExecutorFixture extends Client
{
    /** @var list<string> */
    public array $sent = [];

    /**
     * @param  list<string>  $plans  the worker's local plans, such as `process.create.r1`
     * @param  list<string>  $actions
     * @param  list<string>  $features
     */
    public function __construct(public array $plans, public array $actions, public array $features)
    {
        parent::__construct();
    }

    /**
     * @param  list<string>  $plans
     * @param  list<string>  $actions
     * @param  list<string>  $features
     * @param  callable(string): void  $cleanup  registers the database file's removal, such as `$this->beforeApplicationDestroyed`
     */
    public static function install(array $plans, array $actions, array $features, callable $cleanup): self
    {
        $database = tempnam(sys_get_temp_dir(), 'orbit-gateway-rust-executor-');
        if ($database === false) {
            throw new RuntimeException('Could not create the Rust executor fixture database.');
        }
        MigratedDatabaseCopy::write($database);
        config(['database.connections.sqlite.database' => $database, 'orbit.rust_engine_socket' => '/test/engine.sock']);
        DB::purge('sqlite');
        $cleanup(static function () use ($database): void {
            DB::purge('sqlite');
            @unlink($database);
        });
        $fixture = new self($plans, $actions, $features);
        $store = stat($database);
        if ($store === false) {
            throw new RuntimeException('Could not read the Rust executor fixture database.');
        }
        Http::fake(['*/engine/local-plans' => fn () => Http::response(['plans' => $fixture->plans, 'store' => ['device' => $store['dev'], 'inode' => $store['ino']]])]);
        app()->instance(EngineBus::class, new EngineBus(static fn (): Client => $fixture));

        return $fixture;
    }

    public function ping(): bool
    {
        return true;
    }

    public function dispatch(string $name, mixed $payload, ?float $timeout = null): mixed
    {
        $this->sent[] = $name;
        if (str_contains($name, 'KV_NODES')) {
            return new Payload(json_encode(['actions' => $this->actions, 'node_targets' => $this->actions, 'features' => $this->features], JSON_THROW_ON_ERROR));
        }

        return new Payload('{"seq":1}');
    }
}
