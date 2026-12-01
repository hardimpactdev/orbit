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
 *   php harness.php raise <operation> [hold_ms] the unmodified OperationOverdueAlerts::raise() on a persisted Operation,
 *                                              committed after an optional hold; logs commit time and origin id
 *   php harness.php raise-rollback <operation> the same, rolled back
 *   php harness.php raise-observed <operation> raise() with a committed marker row; reports the outcome as JSON
 *   php harness.php outbox-relay <rows> <secs> one bounded drain of the opt-in alert outbox (SPIKE_ALERT_OUTBOX=1)
 *
 * With SPIKE_RUST_ALERTS_SOCKET set, SpikeRustAlertQueue (php/SpikeRustAlertQueue.php) is installed first: the `gateway`
 * connection then hands SendOperationOverdueAlert to the native laravel-rust producer after commit, and delegates
 * every other job to the real connection.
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

if ((string) getenv('SPIKE_RUST_ALERTS_SOCKET') !== '') {
    require __DIR__.'/SpikeRustAlertQueue.php';
    SpikeRustAlertQueue::install(app('queue'), (string) getenv('SPIKE_RUST_ALERTS_SOCKET'), (string) getenv('SPIKE_PRODUCER_LOG'));
}

/**
 * The unmodified entry point: OperationOverdueAlerts::raise() on a persisted Operation inside a transaction. A marker
 * after-commit callback registered before raise() stamps the commit (callbacks run in registration order); the origin
 * request id comes from Laravel's own JobQueueing event for the alert, which both connections raise after commit.
 */
function spikeRaisePersisted(int $operationId, int $holdMs, bool $commit): array
{
    $operation = Operation::query()->findOrFail($operationId);
    $seen = ['committed_at' => null, 'request_id' => null];
    Illuminate\Support\Facades\Event::listen(Illuminate\Queue\Events\JobQueueing::class, static function ($event) use (&$seen): void {
        if ($event->job instanceof SendOperationOverdueAlert) {
            $seen['request_id'] = $event->job->payload['request_id'] ?? null;
        }
    });
    DB::beginTransaction();
    DB::afterCommit(static function () use (&$seen): void {
        $seen['committed_at'] = microtime(true);
    });
    app(OperationOverdueAlerts::class)->raise($operation, 900, now()->subMinute()->toISOString());
    if ($holdMs > 0) {
        usleep($holdMs * 1000);
    }
    $seen['hold_ended_at'] = microtime(true);
    $commit ? DB::commit() : DB::rollBack();

    return $seen;
}

/** An unsaved Operation shaped like the one ExpireOperationAction passes; raise() only reads it. */
function spikeOperation(int $id): Operation
{
    $operation = new Operation(['kind' => 'tasks.check', 'target_type' => 'task_group', 'target_id' => $id, 'node_id' => 1]);
    $operation->id = $id;

    return $operation;
}

/** raise() with the job routed to $queue: the one routing switch a gradual move needs. */
/**
 * With SPIKE_COMMIT_LOG set, records the moment the enclosing transaction commits, before the dispatch's own
 * after-commit callback (callbacks run in registration order).
 */
function spikeCommitMark(string $requestId, string $path): void
{
    $log = (string) getenv('SPIKE_COMMIT_LOG');
    if ($log === '') {
        return;
    }
    DB::afterCommit(static function () use ($log, $requestId, $path): void {
        file_put_contents($log, json_encode(['request_id' => $requestId, 'path' => $path, 'committed_at' => microtime(true)])."\n", FILE_APPEND);
    });
}

function spikeRaise(int $id, ?string $queue): void
{
    if ($queue === null) {
        app(OperationOverdueAlerts::class)->raise(spikeOperation($id), 900, now()->subMinute()->toISOString());

        return;
    }
    $payload = spikePayload($id);
    spikeCommitMark($payload['request_id'], 'laravel:'.$queue);
    SendOperationOverdueAlert::dispatch($payload)->onQueue($queue)->afterCommit();
}

/** The payload raise() builds (copied from OperationOverdueAlerts). Remembers its request id for spikeLastRequestId(). */
function spikePayload(int $id): array
{
    // SPIKE_OPERATION_ID marks the alert for a probe, e.g. one the webhook receiver is told to reject.
    $operation = spikeOperation((int) (getenv('SPIKE_OPERATION_ID') ?: $id));
    $requestId = (string) Illuminate\Support\Str::uuid();
    spikeLastRequestId($requestId);

    return ['event' => 'operation.overdue', 'operation_id' => $operation->id, 'kind' => $operation->kind,
        'target_type' => $operation->target_type, 'target_id' => $operation->target_id, 'node_id' => $operation->node_id,
        'overdue_since' => now()->subMinute()->toISOString(), 'run_budget_seconds' => 900,
        'occurred_at' => now()->toISOString(), 'request_id' => $requestId,
        'text' => sprintf('Operation %d (%s) exceeded its run budget.', $operation->id, $operation->kind)];
}

/** The request id of the last payload built, so a rollback can name the alert it discarded. */
/** The origin id the adapter saw pushed before a rollback, or "-" (the ordinary connection pushes only after commit). */
function spikeAdapterPushedRequestId(): string
{
    return class_exists(SpikeRustAlertQueue::class, false) ? (SpikeRustAlertQueue::$lastPushedRequestId ?? '-') : '-';
}

function spikeLastRequestId(?string $set = null): string
{
    static $last = '';
    if ($set !== null) {
        $last = $set;
    }

    return $last;
}

/**
 * The laravel-rust handoff: after commit, run the Rust producer (SPIKE_NATIVE_BIN alert:dispatch) with the alert JSON
 * on stdin. PHP knows no Redis key or payload format of the framework. Each call is logged to SPIKE_PRODUCER_LOG.
 */
function spikeNativeRaise(int $id): void
{
    $payload = spikePayload($id);
    spikeCommitMark($payload['request_id'], getenv('SPIKE_PRODUCER_SOCKET') ? 'native:socket' : 'native:spawn');
    $socket = (string) getenv('SPIKE_PRODUCER_SOCKET');
    if ($socket !== '') {
        // Persistent producer (alert:serve): one JSON line on a kept-open private Unix socket, one `ok` line back.
        DB::afterCommit(static function () use ($payload, $socket): void {
            static $connection = null;
            $started = hrtime(true);
            $connection ??= stream_socket_client('unix://'.$socket, $code, $message, 5)
                ?: throw new RuntimeException("alert:serve unreachable: {$message}");
            fwrite($connection, json_encode($payload, JSON_THROW_ON_ERROR)."\n");
            $reply = rtrim((string) fgets($connection));
            $ms = (hrtime(true) - $started) / 1e6;
            file_put_contents((string) getenv('SPIKE_PRODUCER_LOG'), json_encode(['request_id' => $payload['request_id'],
                'exit' => $reply === 'ok' ? 0 : 1, 'ms' => round($ms, 3), 'mode' => 'socket'])."\n", FILE_APPEND);
            if ($reply !== 'ok') {
                throw new RuntimeException('alert:serve refused: '.$reply);
            }
        });

        return;
    }
    DB::afterCommit(static function () use ($payload): void {
        $started = hrtime(true);
        $result = Illuminate\Support\Facades\Process::input(json_encode($payload, JSON_THROW_ON_ERROR))
            ->timeout(30)->run([getenv('SPIKE_NATIVE_BIN'), 'alert:dispatch']);
        $ms = (hrtime(true) - $started) / 1e6;
        file_put_contents((string) getenv('SPIKE_PRODUCER_LOG'), json_encode(['request_id' => $payload['request_id'],
            'exit' => $result->exitCode(), 'ms' => round($ms, 2)])."\n", FILE_APPEND);
        if (! $result->successful()) {
            throw new RuntimeException('alert:dispatch failed: '.trim($result->errorOutput()));
        }
    });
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
        echo 'rolled back ', spikeLastRequestId(), "\n";
        break;

    case 'native-dispatch':
        $n = (int) ($argv[2] ?? 1);
        $start = hrtime(true);
        for ($i = 1; $i <= $n; $i++) {
            DB::transaction(fn () => spikeNativeRaise($i));
        }
        printf("native-dispatched %d in %.1f ms\n", $n, (hrtime(true) - $start) / 1e6);
        break;

    case 'native-rollback':
        DB::beginTransaction();
        spikeNativeRaise(999_999);
        DB::rollBack();
        echo 'rolled back ', spikeLastRequestId(), "\n";
        break;

    case 'raise':
        $seen = spikeRaisePersisted((int) ($argv[2] ?? 0), (int) ($argv[3] ?? 0), true);
        $path = (string) getenv('SPIKE_RUST_ALERTS_SOCKET') !== '' ? 'raise:native-adapter' : 'raise:laravel';
        if (! is_string($seen['request_id']) || ! is_float($seen['committed_at'])) {
            throw new RuntimeException('raise() did not queue an alert after commit');
        }
        file_put_contents((string) getenv('SPIKE_COMMIT_LOG'), json_encode(['request_id' => $seen['request_id'], 'path' => $path,
            'committed_at' => $seen['committed_at'], 'hold_ended_at' => $seen['hold_ended_at']])."\n", FILE_APPEND);
        echo $seen['request_id'], "\n";
        break;

    case 'raise-observed':
        // For failure probes: as `raise`, plus an independent durable marker row written in the same transaction
        // (spike table spike_commit_markers, created by the probe), and the outcome reported as JSON instead of thrown.
        $marker = (string) Illuminate\Support\Str::uuid();
        $operation = Operation::query()->findOrFail((int) ($argv[2] ?? 0));
        $seen = ['request_id' => null, 'committed_at' => null];
        Illuminate\Support\Facades\Event::listen(Illuminate\Queue\Events\JobQueueing::class, static function ($event) use (&$seen): void {
            if ($event->job instanceof SendOperationOverdueAlert) {
                $seen['request_id'] = $event->job->payload['request_id'] ?? null;
            }
        });
        $error = null;
        DB::beginTransaction();
        DB::table('spike_commit_markers')->insert(['marker' => $marker, 'created_at' => microtime(true)]);
        DB::afterCommit(static function () use (&$seen): void {
            $seen['committed_at'] = microtime(true);
        });
        app(OperationOverdueAlerts::class)->raise($operation, 900, now()->subMinute()->toISOString());
        try {
            DB::commit();
        } catch (Throwable $e) {
            $error = ['class' => $e::class, 'message' => mb_substr($e->getMessage(), 0, 300)];
        }
        echo json_encode(['marker' => $marker, 'request_id' => $seen['request_id'] ?? spikeAdapterPushedRequestId(),
            'committed_at' => $seen['committed_at'], 'transaction_level' => DB::transactionLevel(), 'error' => $error]), "\n";
        exit($error === null ? 0 : 1);

    case 'outbox-relay':
        // One bounded drain of spike_alert_outbox (SpikeRustAlertQueue::relay): <max_rows> <deadline_seconds>.
        require_once __DIR__.'/SpikeRustAlertQueue.php';
        $rows = filter_var($argv[2] ?? '10', FILTER_VALIDATE_INT);
        $seconds = filter_var($argv[3] ?? '5', FILTER_VALIDATE_FLOAT);
        if ($rows === false || $seconds === false) {
            throw new InvalidArgumentException('usage: outbox-relay <rows: integer> <seconds: number>');
        }
        $counts = SpikeRustAlertQueue::relay((string) getenv('SPIKE_PRODUCER_SOCKET'), (string) getenv('SPIKE_PRODUCER_LOG'),
            (string) getenv('SPIKE_OUTBOX_LOCK'), $rows, $seconds, getenv('SPIKE_OUTBOX_CRASH_AFTER_ACK') === '1');
        echo json_encode($counts), "\n";
        break;

    case 'raise-rollback':
        $seen = spikeRaisePersisted((int) ($argv[2] ?? 0), 0, false);
        echo 'rolled back ', spikeAdapterPushedRequestId(), ' queued ', $seen['request_id'] ?? '-', "\n";
        break;

    case 'delegate-probe':
        // A harmless unrelated job (RunScheduledCommand of `list`) through the `gateway` connection: with the adapter
        // installed it must be delegated to the real connection, which reports itself in Laravel's JobQueued event.
        $queued = [];
        Illuminate\Support\Facades\Event::listen(Illuminate\Queue\Events\JobQueued::class, static function ($event) use (&$queued): void {
            $queued[] = ['connection' => $event->connectionName, 'job' => $event->job::class, 'id' => $event->id];
        });
        App\Jobs\RunScheduledCommand::dispatch('list', 60);
        echo json_encode(['adapter' => class_exists(SpikeRustAlertQueue::class, false), 'resolved' => app('queue')->connection('gateway')::class,
            'queued' => $queued]), "\n";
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
