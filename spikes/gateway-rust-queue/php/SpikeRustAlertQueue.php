<?php

declare(strict_types=1);

/*
 * Spike-local, opt-in queue adapter (no Gateway file changes). Installed by harness.php when SPIKE_RUST_ALERTS_SOCKET
 * is set: the `gateway` connection's driver becomes `spike-rust-alerts`, whose queue wraps the real `gateway`
 * connection (built by the original `redis` connector, so Horizon's, under the name `spike-gateway-inner`) and
 * intercepts one job class, App\Jobs\Operations\SendOperationOverdueAlert. Every other job is delegated unchanged.
 *
 * After-commit: the intercepted job goes through Illuminate\Queue\Queue::enqueueUsing(). Its shouldDispatchAfterCommit()
 * takes the job's own `afterCommit` property first (raise() sets it with ->afterCommit()), then the connection's
 * `after_commit`, which this adapter carries over from the `gateway` config (the base class reads $dispatchAfterCommit).
 * On rollback Laravel discards the callback. After commit, the callback writes the job's own `payload` array as one JSON
 * line to the persistent `alert:serve` producer socket.
 *
 * The socket: every byte is written (partial writes are continued), the one-line reply is read with a timeout and a
 * length bound, and any failure closes and resets the connection. A reply that is missing or not `ok` after the line
 * was fully written is ambiguous (the alert may have been dispatched); it is raised as such and never resent.
 */

use App\Jobs\Operations\SendOperationOverdueAlert;
use Illuminate\Contracts\Queue\Queue as QueueContract;
use Illuminate\Queue\Connectors\ConnectorInterface;
use Illuminate\Queue\Queue;
use Illuminate\Queue\QueueManager;

final class SpikeRustAlertQueue extends Queue implements QueueContract
{
    private const int REPLY_TIMEOUT_SECONDS = 5;

    private const int REPLY_MAX_BYTES = 1024;

    /** @var resource|null */
    private static $connection = null;

    /** The request id of the last alert pushed (before commit), so a rollback can name it. */
    public static ?string $lastPushedRequestId = null;

    public function __construct(private readonly QueueContract $inner, private readonly string $socket, private readonly string $log, bool $afterCommit)
    {
        $this->dispatchAfterCommit = $afterCommit;
    }

    public static function install(QueueManager $manager, string $socket, string $log): void
    {
        $config = config('queue.connections.gateway');
        config(['queue.connections.spike-gateway-inner' => $config]);
        $manager->addConnector('spike-rust-alerts', static fn (): ConnectorInterface => new class($manager, $socket, $log) implements ConnectorInterface
        {
            public function __construct(private QueueManager $manager, private string $socket, private string $log) {}

            public function connect(array $config): QueueContract
            {
                return new SpikeRustAlertQueue($this->manager->connection('spike-gateway-inner'), $this->socket, $this->log,
                    (bool) ($config['after_commit'] ?? false));
            }
        });
        config(['queue.connections.gateway' => ['driver' => 'spike-rust-alerts'] + $config]);
    }

    public function push($job, $data = '', $queue = null)
    {
        if (! $job instanceof SendOperationOverdueAlert) {
            return $this->inner->push($job, $data, $queue);
        }
        self::$lastPushedRequestId = is_string($job->payload['request_id'] ?? null) ? $job->payload['request_id'] : null;

        return $this->enqueueUsing($job, $this->createPayload($job, $queue ?? $job->queue ?? 'tasks', $data), $queue, null,
            fn (): ?string => $this->send($job->payload));
    }

    /** @param array<string, mixed> $payload */
    private function send(array $payload): ?string
    {
        $started = hrtime(true);
        $line = json_encode($payload, JSON_THROW_ON_ERROR)."\n";
        $written = false;
        try {
            $connection = self::$connection ??= self::open($this->socket);
            for ($offset = 0, $length = strlen($line); $offset < $length; $offset += $sent) {
                $sent = fwrite($connection, substr($line, $offset));
                if ($sent === false || $sent === 0) {
                    throw new RuntimeException('alert:serve write failed after '.$offset.' of '.$length.' bytes; nothing was acknowledged');
                }
            }
            $written = true;
            $reply = fgets($connection, self::REPLY_MAX_BYTES);
            $meta = stream_get_meta_data($connection);
            if ($reply === false || ! str_ends_with($reply, "\n")) {
                throw new RuntimeException('ambiguous acknowledgement from alert:serve ('.($meta['timed_out'] ? 'timed out' : 'no complete reply')
                    .'): the alert may have been dispatched; it is not resent');
            }
            $reply = rtrim($reply);
            if ($reply !== 'ok') {
                throw new RuntimeException('alert:serve answered '.json_encode($reply).': the alert may not have been dispatched; it is not resent');
            }
        } catch (Throwable $e) {
            if (is_resource(self::$connection)) {
                fclose(self::$connection);
            }
            self::$connection = null;
            $this->record($payload, 1, $started, $written ? 'ambiguous' : 'unsent');
            throw $e;
        }
        $this->record($payload, 0, $started, 'ok');

        return null;
    }

    /** @return resource */
    private static function open(string $socket)
    {
        $connection = stream_socket_client('unix://'.$socket, $code, $message, self::REPLY_TIMEOUT_SECONDS);
        if ($connection === false) {
            throw new RuntimeException("alert:serve unreachable: {$message}");
        }
        stream_set_timeout($connection, self::REPLY_TIMEOUT_SECONDS);

        return $connection;
    }

    /** @param array<string, mixed> $payload */
    private function record(array $payload, int $exit, int $started, string $outcome): void
    {
        file_put_contents($this->log, json_encode(['request_id' => $payload['request_id'] ?? null, 'exit' => $exit, 'outcome' => $outcome,
            'ms' => round((hrtime(true) - $started) / 1e6, 3), 'mode' => 'adapter', 'at' => microtime(true)])."\n", FILE_APPEND);
    }

    public function size($queue = null)
    {
        return $this->inner->size($queue);
    }

    public function pendingSize($queue = null)
    {
        return $this->inner->pendingSize($queue);
    }

    public function delayedSize($queue = null)
    {
        return $this->inner->delayedSize($queue);
    }

    public function reservedSize($queue = null)
    {
        return $this->inner->reservedSize($queue);
    }

    public function creationTimeOfOldestPendingJob($queue = null)
    {
        return $this->inner->creationTimeOfOldestPendingJob($queue);
    }

    public function pushRaw($payload, $queue = null, array $options = [])
    {
        return $this->inner->pushRaw($payload, $queue, $options);
    }

    public function later($delay, $job, $data = '', $queue = null)
    {
        if ($job instanceof SendOperationOverdueAlert) {
            throw new LogicException('The spike adapter sends overdue alerts at once; it does not delay them.');
        }

        return $this->inner->later($delay, $job, $data, $queue);
    }

    public function pop($queue = null)
    {
        return $this->inner->pop($queue);
    }
}
