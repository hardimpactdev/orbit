<?php

declare(strict_types=1);

/*
 * Spike harness: boots the real Gateway (apps/gateway) against the spike ORBIT_HOME from bin/env.sh and drives the real
 * dispatch path of SendOperationOverdueAlert (OperationOverdueAlerts::raise, afterCommit, Redis `gateway` connection).
 *
 *   php harness.php setup                      register the `gateway-queue` Redis connection at 127.0.0.1:6379
 *   php harness.php dispatch <n> [queue]       raise n overdue alerts, each in its own committed transaction
 *   php harness.php rollback                   raise one alert in a transaction that rolls back (must enqueue nothing)
 *   php harness.php peek [queue]               print the first waiting raw payload
 *   php harness.php stats                      Activity outcome counts and failed_jobs rows for the spike
 */

use App\Domain\DatabaseConnections\DatabaseDriver;
use App\Domain\Operations\OperationOverdueAlerts;
use App\Jobs\Operations\SendOperationOverdueAlert;
use App\Models\DatabaseConnection;
use App\Models\Operation;
use Illuminate\Contracts\Console\Kernel;
use Illuminate\Support\Facades\DB;
use Illuminate\Support\Facades\Redis;

$gateway = getenv('GATEWAY') ?: '/srv/workspace/apps/gateway';
require $gateway.'/vendor/autoload.php';
$app = require $gateway.'/bootstrap/app.php';
$app->make(Kernel::class)->bootstrap();

$command = $argv[1] ?? 'help';

// Laravel's bootstrap handler renders an uncaught exception but leaves the CLI exit code 0; fail loudly instead.
set_exception_handler(static function (Throwable $e): void {
    fwrite(STDERR, $e::class.': '.$e->getMessage()."\n");
    exit(1);
});

/** An unsaved Operation shaped like the one ExpireOperationAction passes; raise() only reads it. */
function spikeOperation(int $id): Operation
{
    $operation = new Operation(['kind' => 'tasks.check', 'target_type' => 'task_group', 'target_id' => $id, 'node_id' => 1]);
    $operation->id = $id;

    return $operation;
}

/** raise() with the job routed to $queue: the one routing switch a gradual move needs. */
function spikeRaise(int $id, ?string $queue): void
{
    if ($queue === null) {
        app(OperationOverdueAlerts::class)->raise(spikeOperation($id), 900, now()->subMinute()->toISOString());

        return;
    }
    // Same payload as raise() (copied from OperationOverdueAlerts), dispatched to the Rust-owned queue name.
    $operation = spikeOperation($id);
    $payload = ['event' => 'operation.overdue', 'operation_id' => $operation->id, 'kind' => $operation->kind,
        'target_type' => $operation->target_type, 'target_id' => $operation->target_id, 'node_id' => $operation->node_id,
        'overdue_since' => now()->subMinute()->toISOString(), 'run_budget_seconds' => 900,
        'occurred_at' => now()->toISOString(), 'request_id' => (string) Illuminate\Support\Str::uuid(),
        'text' => sprintf('Operation %d (%s) exceeded its run budget.', $operation->id, $operation->kind)];
    SendOperationOverdueAlert::dispatch($payload)->onQueue($queue)->afterCommit();
}

switch ($command) {
    case 'setup':
        $port = (int) (getenv('SPIKE_REDIS_PORT') ?: 6379);
        DatabaseConnection::query()->updateOrCreate(['slug' => 'gateway-queue'], [
            'driver' => DatabaseDriver::Redis, 'host' => '127.0.0.1', 'port' => $port, 'database' => '1']);
        echo "gateway-queue -> 127.0.0.1:{$port}/1\n";
        break;

    case 'endpoint':
        // What the Gateway resolves at runtime, for asserting PHP targets the spike broker.
        App\Infrastructure\Gateway\GatewayQueueRedis::configure();
        echo config('database.redis.gateway.host'), ':', config('database.redis.gateway.port'), '/', config('database.redis.gateway.database'), "\n";
        break;

    case 'dispatch':
        $n = (int) ($argv[2] ?? 1);
        $queue = $argv[3] ?? null;
        $start = hrtime(true);
        for ($i = 1; $i <= $n; $i++) {
            DB::transaction(fn () => spikeRaise($i, $queue));
        }
        printf("dispatched %d to %s in %.1f ms\n", $n, $queue ?? 'tasks', (hrtime(true) - $start) / 1e6);
        break;

    case 'rollback':
        DB::beginTransaction();
        spikeRaise(999_999, $argv[2] ?? null);
        DB::rollBack();
        echo "rolled back\n";
        break;

    case 'peek':
        $queue = $argv[2] ?? 'tasks';
        echo Redis::connection('gateway')->lindex('queues:'.$queue, 0) ?? '(empty)', "\n";
        break;

    case 'stats':
        $rows = DB::table('activity_log')->where('command', 'operation:overdue-alert')
            ->selectRaw('status, count(*) as n')->groupBy('status')->pluck('n', 'status');
        echo json_encode(['activity' => $rows, 'failed_jobs' => DB::table('failed_jobs')->count()]), "\n";
        break;

    default:
        fwrite(STDERR, "usage: harness.php setup|dispatch <n> [queue]|rollback [queue]|peek [queue]|stats\n");
        exit(2);
}
