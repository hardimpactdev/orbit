<?php

declare(strict_types=1);

use App\Domain\Proof\ProofAdmissionJobs;
use App\Jobs\Proof\AdmitProofRun;
use App\Models\Operation;
use Illuminate\Support\Facades\Queue;
use Illuminate\Support\Facades\Redis;
use Illuminate\Support\Str;

/**
 * The reader against a real Redis or Valkey server: ORBIT_TEST_REDIS (host:port, default 127.0.0.1:6379). The test is in the
 * `privileged` group, which the Gateway suite excludes, and runs only with ORBIT_TEST_REDIS_ENABLED=1:
 * `ORBIT_TEST_REDIS_ENABLED=1 vendor/bin/pest --group privileged tests/Feature/Domain/Proof/ProofAdmissionJobsRedisTest.php`.
 * With the flag set it fails when no server answers. It writes only keys under its own random prefix, and removes them.
 */
function proofTestRedis(): ?array
{
    $target = getenv('ORBIT_TEST_REDIS');
    [$host, $port] = explode(':', is_string($target) && $target !== '' ? $target : '127.0.0.1:6379') + [1 => '6379'];
    $socket = @fsockopen($host, (int) $port, $code, $message, 0.5);
    if ($socket === false) {
        return null;
    }
    fclose($socket);

    return ['host' => $host, 'port' => (int) $port];
}

/** The Gateway queue on database $database of the test server. */
function proofTestRedisQueue(array $server, string $prefix, int $database): void
{
    config(['database.redis.proof-test' => [...$server, 'database' => $database, 'timeout' => 2, 'options' => ['prefix' => $prefix]],
        // Horizon's queue records each job's metadata beside it, under the same prefix.
        'database.redis.horizon' => [...$server, 'database' => $database, 'timeout' => 2, 'options' => ['prefix' => $prefix.'horizon:']],
        'queue.connections.gateway' => ['driver' => 'redis', 'connection' => 'proof-test', 'queue' => 'tasks', 'retry_after' => 1800, 'block_for' => null, 'after_commit' => false]]);
    // The Redis manager copies its configuration when it is built, so the reader gets a new one.
    app()->forgetInstance('redis');
    Redis::clearResolvedInstance('redis');
}

beforeEach(function (): void {
    if (getenv('ORBIT_TEST_REDIS_ENABLED') !== '1') {
        $this->markTestSkipped('Set ORBIT_TEST_REDIS_ENABLED=1 with a Redis or Valkey server at ORBIT_TEST_REDIS or 127.0.0.1:6379.');
    }
    $server = proofTestRedis() ?? throw new RuntimeException('No Redis or Valkey server at ORBIT_TEST_REDIS or 127.0.0.1:6379.');
    $this->redisServer = $server;
    $this->redisPrefix = 'orbit-proof-test-'.Str::lower(Str::random(10)).':';
    proofTestRedisQueue($server, $this->redisPrefix, 14);
});

afterEach(function (): void {
    if (! isset($this->redisServer)) {
        return;
    }
    foreach ([14, 15] as $database) {
        proofTestRedisQueue($this->redisServer, $this->redisPrefix, $database);
        // The pattern is an argument, not a key, so the client does not prefix it twice.
        Redis::connection('proof-test')->command('eval', ["for _, key in ipairs(redis.call('keys', ARGV[1])) do redis.call('del', key) end return 0",
            0, $this->redisPrefix.'*']);
    }
});

it('finds the admission job in the real queue while it waits, is reserved or is delayed, and no longer once it is deleted', function (): void {
    $proof = new Operation()->forceFill(['id' => 51637, 'state' => [ProofAdmissionJobs::IdentityKey => ProofAdmissionJobs::identity()]]);
    $jobs = app(ProofAdmissionJobs::class);
    expect($proof->state[ProofAdmissionJobs::IdentityKey])->toMatchArray(['driver' => 'redis', 'redis_connection' => 'proof-test',
        'database' => '14', 'prefix' => $this->redisPrefix, 'queue' => 'tasks']);
    $queue = Queue::connection('gateway');
    // Another proof's job beside it, which never counts.
    $queue->push(new AdmitProofRun(51638));
    expect($jobs->held($proof))->toBeFalse();

    $queue->push(new AdmitProofRun(51637));
    expect($jobs->held($proof))->toBeTrue();

    // A worker takes the jobs, as Horizon would, without running them.
    $other = $queue->pop('tasks');
    $taken = $queue->pop('tasks');
    expect(Redis::connection('proof-test')->command('llen', ['queues:tasks']))->toBe(0)
        ->and(Redis::connection('proof-test')->command('zcard', ['queues:tasks:reserved']))->toBe(2)
        ->and($jobs->held($proof))->toBeTrue();

    $taken?->delete();
    expect($jobs->held($proof))->toBeFalse();

    $queue->later(60, new AdmitProofRun(51637));
    expect(Redis::connection('proof-test')->command('zcard', ['queues:tasks:delayed']))->toBe(1)
        ->and($jobs->held($proof))->toBeTrue();
    $other?->delete();

    // Another database of the same server: its empty queue says nothing of the job.
    proofTestRedisQueue($this->redisServer, $this->redisPrefix, 15);
    expect($jobs->held($proof))->toBeNull();
})->group('privileged');
