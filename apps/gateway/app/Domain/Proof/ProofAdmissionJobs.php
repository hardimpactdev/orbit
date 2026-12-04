<?php

declare(strict_types=1);

namespace App\Domain\Proof;

use App\Domain\Gateway\GatewayQueue;
use App\Jobs\Proof\AdmitProofRun;
use App\Models\Operation;
use Illuminate\Contracts\Encryption\StringEncrypter;
use Illuminate\Queue\CallQueuedHandler;
use Illuminate\Redis\Connections\Connection;
use Illuminate\Support\Facades\DB;
use Illuminate\Support\Facades\Log;
use Illuminate\Support\Facades\Redis;
use Predis\Client;
use Predis\Command\Processor\KeyPrefixProcessor;
use Predis\Connection\NodeConnectionInterface;
use Throwable;
use UnexpectedValueException;

/**
 * Whether the Gateway queue still holds an admission job of a proof (docs/cli/proof/run.mmd). A queued job sits in the queue list,
 * a delayed retry in its delayed set, and a job a worker took in its reserved set until the job has ended and written its outcome.
 * A job that is in none of them was lost. Horizon's job records are metadata beside these keys, so they are not read.
 *
 * Absence is concluded only from the queue the job went to: the proof records the queue's identity when its job is dispatched, and
 * a reader on any other queue, or without that record, knows nothing. Every entry must be classified; one it cannot read could be the job.
 */
final readonly class ProofAdmissionJobs
{
    /** The state key of a proof that holds the identity of the queue its admission job was dispatched to. */
    public const string IdentityKey = 'admission_queue';

    /** Reads the queue list, the delayed set and the reserved set in one atomic step, so a job that moves on between them is not missed. */
    private const string ReadScript = <<<'LUA'
        local jobs = redis.call('lrange', KEYS[1], 0, -1)
        for _, key in ipairs({KEYS[2], KEYS[3]}) do
            for _, job in ipairs(redis.call('zrange', key, 0, -1)) do
                table.insert(jobs, job)
            end
        end
        return jobs
        LUA;

    /**
     * The identity of the queue an admission job goes to now: the queue connection, its driver and store, and the queue. Null when
     * the store cannot be named, so a proof that records it is never ended early.
     *
     * @return array<string,string>|null
     */
    public static function identity(): ?array
    {
        $config = config('queue.connections.'.GatewayQueue::Connection);
        if (! is_array($config)) {
            return null;
        }
        $connection = is_string($config['connection'] ?? null) ? $config['connection'] : null;
        $identity = ['queue_connection' => GatewayQueue::Connection, 'queue' => GatewayQueue::Tasks->value];
        try {
            $store = match ($config['driver'] ?? null) {
                'redis' => self::redisIdentity(Redis::connection($connection)),
                'database' => ['driver' => 'database', 'connection' => DB::connection($connection)->getName() ?? throw new UnexpectedValueException('The queue database has no name.'),
                    'table' => is_string($config['table'] ?? null) ? $config['table'] : 'jobs'],
                default => null,
            };
        } catch (Throwable) {
            return null;
        }
        if ($store === null) {
            return null;
        }
        $identity = [...$identity, ...$store];
        ksort($identity);

        return $identity;
    }

    /**
     * @return bool|null true when an admission job of the proof is queued, delayed, reserved or running; false when the queue it was
     *                   dispatched to holds none; null when that is not known: another queue, an unreadable queue or an unreadable entry
     */
    public function held(Operation $proof): ?bool
    {
        $recorded = $proof->state[self::IdentityKey] ?? null;
        $identity = self::identity();
        if (is_array($recorded)) {
            ksort($recorded);
        }
        if ($identity === null || $recorded !== $identity) {
            Log::info('The Gateway reads a queue other than the one the admission job of a proof went to, so it keeps the proof.',
                ['proof' => $proof->id, 'recorded' => $recorded, 'current' => $identity]);

            return null;
        }
        try {
            $payloads = match ($identity['driver']) {
                'redis' => self::redis(Redis::connection($identity['redis_connection']), 'queues:'.$identity['queue']),
                default => DB::connection($identity['connection'])->table($identity['table'])->where('queue', $identity['queue'])->pluck('payload')->all(),
            };
        } catch (Throwable $exception) {
            Log::warning('The Gateway could not read the queue for the admission job of a proof.', ['proof' => $proof->id, 'exception' => $exception->getMessage()]);

            return null;
        }
        $known = true;
        foreach ($payloads as $payload) {
            $admits = self::admits($payload, $proof->id);
            if ($admits === true) {
                return true;
            }
            $known = $known && $admits === false;
        }

        return $known ? false : null;
    }

    /** @return array<string,string> */
    private static function redisIdentity(Connection $redis): array
    {
        // Read from the client, which applied the connection's own options over the shared ones.
        $client = $redis->client();
        $node = $client instanceof Client ? $client->getConnection() : null;
        if (! $client instanceof Client || ! $node instanceof NodeConnectionInterface) {
            throw new UnexpectedValueException('The Gateway queue reads one Predis node only.');
        }
        $options = $client->getOptions();
        $prefix = $options->defined('prefix') ? $options->prefix : null;
        if ($prefix !== null && ! $prefix instanceof KeyPrefixProcessor) {
            throw new UnexpectedValueException('The Gateway queue client has an unknown key processor.');
        }

        return ['driver' => 'redis', 'redis_connection' => (string) $redis->getName(), 'database' => (string) ($node->getParameters()->database ?? 0),
            'prefix' => $prefix?->getPrefix() ?? ''];
    }

    /** @return list<mixed> */
    private static function redis(Connection $redis, string $key): array
    {
        $jobs = $redis->command('eval', [self::ReadScript, 3, $key, $key.':delayed', $key.':reserved']);

        return is_array($jobs) ? array_values($jobs) : throw new UnexpectedValueException('The queue read returned no list.');
    }

    /**
     * Whether one queue payload is the admission job of the proof: true when it is, false when it is another job, null when it cannot
     * be told. The command is read as Laravel's CallQueuedHandler reads it, so a job without a command name still counts.
     */
    private static function admits(mixed $payload, int $proofId): ?bool
    {
        $job = is_string($payload) ? json_decode($payload, true) : null;
        if (! is_array($job) || ! is_string($job['job'] ?? null) || ! is_array($job['data'] ?? null)) {
            return null;
        }
        // Only the command handler runs a job object; a payload for another handler (a queued listener, say) never admits a proof.
        if ($job['job'] !== CallQueuedHandler::class.'@call') {
            return false;
        }
        $command = self::command($job['data']['command'] ?? null);
        $name = $job['data']['commandName'] ?? null;
        if ($command instanceof AdmitProofRun) {
            if (! isset($command->operationId)) {
                return null;
            }

            return $command->operationId === $proofId ? true : ($name === AdmitProofRun::class ? false : null);
        }
        // Any other class stays incomplete; it is another job only when the payload names the same class.
        $class = is_object($command) ? ((array) $command)['__PHP_Incomplete_Class_Name'] ?? null : null;

        return is_string($class) && $name === $class ? false : null;
    }

    /** The job object of a command payload, plain or encrypted, with no class but AdmitProofRun restored. */
    private static function command(mixed $command): ?object
    {
        if (! is_string($command)) {
            return null;
        }
        try {
            if (! str_starts_with($command, 'O:')) {
                $command = @unserialize(app(StringEncrypter::class)->decryptString($command), ['allowed_classes' => false]);
                if (! is_string($command)) {
                    return null;
                }
            }
            $object = @unserialize($command, ['allowed_classes' => [AdmitProofRun::class]]);
        } catch (Throwable) {
            return null;
        }

        return is_object($object) ? $object : null;
    }
}
