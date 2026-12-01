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
 * length bound, and any failure closes and resets the connection. Only `ok` counts as dispatched; see transmit() for
 * the other outcomes. The direct path raises them and never resends.
 *
 * Opt-in outbox (SPIKE_ALERT_OUTBOX=1, only with the adapter): push() inserts the alert's payload and origin id into
 * the spike-only table spike_alert_outbox, through the same connection and inside the open transaction, instead of
 * sending after commit; relay() delivers pending rows later.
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
        if ((string) getenv('SPIKE_ALERT_OUTBOX') === '1') {
            // Outbox mode (opt-in on top of the opt-in adapter): capture the original payload and origin id through
            // the same connection, inside whatever transaction is open (raise() runs inside the caller's), so a
            // rollback removes it. Nothing is sent here; relay() delivers it later.
            Illuminate\Support\Facades\DB::table('spike_alert_outbox')->insert(['request_id' => self::$lastPushedRequestId,
                'payload' => json_encode($job->payload, JSON_THROW_ON_ERROR), 'status' => 'pending', 'attempts' => 0, 'created_at' => microtime(true)]);

            return null;
        }

        return $this->enqueueUsing($job, $this->createPayload($job, $queue ?? $job->queue ?? 'tasks', $data), $queue, null,
            fn (): ?string => $this->send($job->payload));
    }

    /** @param array<string, mixed> $payload */
    private function send(array $payload): ?string
    {
        $started = hrtime(true);
        $result = self::transmit($this->socket, json_encode($payload, JSON_THROW_ON_ERROR)."\n");
        self::record($this->log, $payload['request_id'] ?? null, $result['outcome'], $started, 'adapter');
        if ($result['outcome'] !== 'ok') {
            throw new RuntimeException('alert:serve '.$result['outcome'].' ('.$result['error'].'): '.match ($result['outcome']) {
                'unsent' => 'not dispatched',
                'rejected' => 'refused before dispatch',
                default => 'it may have been dispatched',
            }.'; it is not resent');
        }

        return null;
    }

    /** alert:serve's own refusals before it calls dispatch (src/main.rs ServeAlerts): framing and parsing only. */
    private const array PRE_DISPATCH_REPLIES = ['err not a JSON object', 'err request line not complete within 5 s', 'err request line longer than 64 KiB'];

    /**
     * One line to the producer and its one-line reply. Outcomes:
     * - `ok`: dispatched;
     * - `unsent`: no connection, or the line was not completely written, so the producer cannot have dispatched it
     *   (the only outcome safe to resend);
     * - `rejected`: one of the producer's own framing/parsing refusals, which come before dispatch (resending the same
     *   bytes cannot help, so it is terminal);
     * - `ambiguous`: the line was completely written and the reply is missing, incomplete, or anything else, including
     *   a dispatch error, which can follow a write Redis accepted. It may have been dispatched.
     * Any outcome but `ok` closes and resets the connection.
     *
     * @return array{outcome: 'ok'|'unsent'|'rejected'|'ambiguous', error: ?string}
     */
    private static function transmit(string $socket, string $line): array
    {
        $fail = static function (string $outcome, string $error): array {
            if (is_resource(self::$connection)) {
                fclose(self::$connection);
            }
            self::$connection = null;

            return ['outcome' => $outcome, 'error' => $error];
        };
        try {
            $connection = self::$connection ??= self::open($socket);
        } catch (Throwable $e) {
            return $fail('unsent', $e->getMessage());
        }
        for ($offset = 0, $length = strlen($line); $offset < $length; $offset += $sent) {
            $sent = @fwrite($connection, substr($line, $offset));
            if ($sent === false || $sent === 0) {
                return $fail('unsent', "write stopped after {$offset} of {$length} bytes");
            }
        }
        $reply = fgets($connection, self::REPLY_MAX_BYTES);
        if ($reply === false || ! str_ends_with($reply, "\n")) {
            return $fail('ambiguous', stream_get_meta_data($connection)['timed_out'] ? 'reply timed out' : 'no complete reply');
        }
        $reply = rtrim($reply);
        if ($reply === 'ok') {
            return ['outcome' => 'ok', 'error' => null];
        }

        return $fail(in_array($reply, self::PRE_DISPATCH_REPLIES, true) ? 'rejected' : 'ambiguous', $reply);
    }

    /**
     * Drains pending outbox rows, oldest first, within $maxRows (an integer ≥ 1) and $deadlineSeconds (finite, > 0),
     * both checked at entry. The deadline governs waiting for the lock and starting another row only; it does not
     * interrupt a row in flight. Within a row, only the connect (5 s) and the reply read (5 s) are bounded; the socket
     * write and the row update have no timeout of their own, so no total bound on a drain is claimed. It holds an
     * exclusive lock on
     * $lockPath (one per outbox) so overlapping drains never select the same rows. `ok` marks a row sent; `unsent` leaves
     * it pending for a later drain; `rejected` and `ambiguous` park it under that status, never resent automatically.
     * With $crashAfterAck the relay exits after an `ok` and before marking the row: the window in which a later drain
     * sends the same alert again (at-least-once, not exactly-once).
     *
     * @return array<string, int|bool>
     */
    public static function relay(string $socket, string $log, string $lockPath, int $maxRows, float $deadlineSeconds, bool $crashAfterAck): array
    {
        if ($maxRows < 1 || ! is_finite($deadlineSeconds) || $deadlineSeconds <= 0) {
            throw new InvalidArgumentException('outbox relay limits must be a positive row count and a positive finite number of seconds');
        }
        $deadline = microtime(true) + $deadlineSeconds;
        $counts = ['locked' => false, 'ok' => 0, 'unsent' => 0, 'rejected' => 0, 'ambiguous' => 0];
        $lock = fopen($lockPath, 'c');
        if ($lock === false) {
            throw new RuntimeException("cannot open the outbox lock {$lockPath}");
        }
        while (! flock($lock, LOCK_EX | LOCK_NB)) {
            if (microtime(true) >= $deadline) {
                return $counts;   // another drain holds the outbox: nothing selected, nothing sent
            }
            usleep(10_000);
        }
        $counts['locked'] = true;
        try {
            $rows = Illuminate\Support\Facades\DB::table('spike_alert_outbox')->where('status', 'pending')->orderBy('created_at')->limit($maxRows)->get();
            foreach ($rows as $row) {
                if (microtime(true) >= $deadline) {
                    break;
                }
                $started = hrtime(true);
                $result = self::transmit($socket, $row->payload."\n");
                self::record($log, $row->request_id, $result['outcome'], $started, 'outbox-relay');
                $counts[$result['outcome']]++;
                if ($result['outcome'] === 'ok' && $crashAfterAck) {
                    exit(3);
                }
                Illuminate\Support\Facades\DB::table('spike_alert_outbox')->where('request_id', $row->request_id)->update(match ($result['outcome']) {
                    'ok' => ['status' => 'sent', 'sent_at' => microtime(true), 'attempts' => $row->attempts + 1, 'last_error' => null],
                    'unsent' => ['attempts' => $row->attempts + 1, 'last_error' => 'unsent: '.$result['error']],
                    default => ['status' => $result['outcome'], 'attempts' => $row->attempts + 1, 'last_error' => $result['error']],
                });
            }
        } finally {
            flock($lock, LOCK_UN);
            fclose($lock);
        }

        return $counts;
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

    private static function record(string $log, ?string $requestId, string $outcome, int $started, string $mode): void
    {
        file_put_contents($log, json_encode(['request_id' => $requestId, 'exit' => $outcome === 'ok' ? 0 : 1, 'outcome' => $outcome,
            'ms' => round((hrtime(true) - $started) / 1e6, 3), 'mode' => $mode, 'at' => microtime(true)])."\n", FILE_APPEND);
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
