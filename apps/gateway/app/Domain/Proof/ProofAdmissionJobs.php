<?php

declare(strict_types=1);

namespace App\Domain\Proof;

use App\Domain\Gateway\GatewayQueue;
use App\Jobs\Proof\AdmitProofRun;
use Illuminate\Redis\Connections\Connection;
use Illuminate\Support\Facades\DB;
use Illuminate\Support\Facades\Log;
use Illuminate\Support\Facades\Redis;
use Throwable;
use UnexpectedValueException;

/**
 * Whether the Gateway queue still holds an admission job of a proof (docs/cli/proof/run.mmd). A queued job sits in the queue list,
 * a delayed retry in its delayed set, and a job a worker took in its reserved set until the job has ended and written its outcome.
 * A job that is in none of them was lost. Horizon's job records are metadata beside these keys, so they are not read.
 */
final readonly class ProofAdmissionJobs
{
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
     * @return bool|null true when an admission job of the proof is queued, delayed, reserved or running; false when the queue holds none;
     *                   null when the queue could not be read, which proves nothing
     */
    public function held(int $proofId): ?bool
    {
        // The queue's own store, read from its configuration: a test that fakes the queue reads the empty store, as a lost job leaves it.
        $config = config('queue.connections.'.GatewayQueue::Connection);
        $config = is_array($config) ? $config : [];
        $connection = is_string($config['connection'] ?? null) ? $config['connection'] : null;
        $queue = GatewayQueue::Tasks->value;
        try {
            $payloads = match ($config['driver'] ?? null) {
                'redis' => self::redis(Redis::connection($connection), 'queues:'.$queue),
                'database' => DB::connection($connection)->table(is_string($config['table'] ?? null) ? $config['table'] : 'jobs')
                    ->where('queue', $queue)->pluck('payload')->all(),
                default => null,
            };
        } catch (Throwable $exception) {
            Log::warning('The Gateway could not read the queue for the admission job of a proof.', ['proof' => $proofId, 'exception' => $exception->getMessage()]);

            return null;
        }
        if ($payloads === null) {
            return null;
        }
        foreach ($payloads as $payload) {
            if (is_string($payload) && self::admits($payload, $proofId)) {
                return true;
            }
        }

        return false;
    }

    /** @return list<mixed> */
    private static function redis(Connection $redis, string $key): array
    {
        $jobs = $redis->command('eval', [self::ReadScript, 3, $key, $key.':delayed', $key.':reserved']);

        return is_array($jobs) ? array_values($jobs) : throw new UnexpectedValueException('The queue read returned no list.');
    }

    /** Whether one queue payload is the admission job of the proof. */
    private static function admits(string $payload, int $proofId): bool
    {
        $job = json_decode($payload, true);
        if (! is_array($job) || ! is_array($job['data'] ?? null) || ($job['data']['commandName'] ?? null) !== AdmitProofRun::class || ! is_string($job['data']['command'] ?? null)) {
            return false;
        }
        $command = @unserialize($job['data']['command'], ['allowed_classes' => [AdmitProofRun::class]]);

        return $command instanceof AdmitProofRun && $command->operationId === $proofId;
    }
}
