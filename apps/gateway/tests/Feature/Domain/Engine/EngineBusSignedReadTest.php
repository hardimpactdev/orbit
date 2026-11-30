<?php

declare(strict_types=1);

use App\Domain\Executor\SignedExecutorOrder;
use App\Domain\Nodes\RoleName;
use App\Infrastructure\Engine\EngineBus;
use App\Infrastructure\Engine\NatsCredentials;
use App\Models\Node;
use Illuminate\Foundation\Testing\LazilyRefreshDatabase;

uses(LazilyRefreshDatabase::class);

/*
 * The signed read's bus side against a local stand-in peer (tests/Fixtures/nats-silent-peer.php): no NATS server, Node or
 * container is contacted. Every wait ends by the read's deadline, and a closed connection is reported, not waited out.
 */

/**
 * The stand-in peers this test started, stopped after each test.
 *
 * @return ArrayObject<int, resource>
 */
function silentPeers(): ArrayObject
{
    static $peers = new ArrayObject;

    return $peers;
}

/** Starts a stand-in peer and points the Gateway's bus at it. */
function silentPeer(string $mode = ''): void
{
    $process = proc_open([PHP_BINARY, base_path('tests/Fixtures/nats-silent-peer.php'), $mode], [1 => ['pipe', 'w'], 2 => ['pipe', 'w']], $pipes);
    if ($process === false) {
        throw new RuntimeException('The stand-in peer did not start.');
    }
    silentPeers()->append($process);
    $port = (int) trim((string) fgets($pipes[1]));
    expect($port)->toBeGreaterThan(0);
    $gateway = Node::withoutEvents(fn (): Node => Node::query()->create([
        'name' => 'gateway', 'status' => 'active', 'platform' => 'linux', 'wireguard_ip' => '127.0.0.1', 'public_ssh_host' => '127.0.0.1', 'user' => 'orbit',
    ]));
    $gateway->roles()->create(['role' => RoleName::Gateway, 'status' => 'active']);
    config(['orbit.engine.nats.seed' => NatsCredentials::newSeed(), 'orbit.engine.nats.port' => $port]);
}

function silentOrder(): SignedExecutorOrder
{
    return new SignedExecutorOrder('e30=.c2ln', 'read:12', str_repeat('0', 32), 0);
}

afterEach(function (): void {
    foreach (silentPeers() as $process) {
        proc_terminate($process);
        proc_close($process);
    }
    silentPeers()->exchangeArray([]);
});

it('gives up on a silent peer at the deadline, not at the client timeout', function (): void {
    silentPeer();
    $started = hrtime(true) / 1e9;
    $line = (new EngineBus)->read(7, silentOrder(), $started + 0.8);
    $took = hrtime(true) / 1e9 - $started;

    expect($line)->toBeNull()->and($took)->toBeGreaterThan(0.7)->toBeLessThan(1.0);
    $started = hrtime(true) / 1e9;
    expect((new EngineBus)->capabilities(7, $started + 0.3))->toBe(['actions' => [], 'features' => []])
        ->and(hrtime(true) / 1e9 - $started)->toBeLessThan(0.5);
});

it('counts a connection that closed after the order went out as a lost reply, not a failure to send', function (): void {
    silentPeer('close');
    $started = hrtime(true) / 1e9;
    expect((new EngineBus)->read(7, silentOrder(), $started + 2.0))->toBeNull()
        ->and(hrtime(true) / 1e9 - $started)->toBeLessThan(1.5);
});

it('ends a late greeting and a missing PONG by the one deadline, as a request that was never sent', function (): void {
    silentPeer('stall');
    $started = hrtime(true) / 1e9;
    expect(fn () => (new EngineBus)->read(7, silentOrder(), $started + 1.0))->toThrow(RuntimeException::class, 'engine.read_failed');
    expect(hrtime(true) / 1e9 - $started)->toBeGreaterThan(0.9)->toBeLessThan(1.1);
});

it('reports a request nobody subscribes to as not sent', function (): void {
    silentPeer('nobody');
    $started = hrtime(true) / 1e9;
    expect(fn () => (new EngineBus)->read(7, silentOrder(), $started + 2.0))->toThrow(RuntimeException::class, 'engine.read_failed');
    expect(hrtime(true) / 1e9 - $started)->toBeLessThan(1.0);
});

it('returns no acknowledgement for content that went out unanswered', function (): void {
    silentPeer();
    $started = hrtime(true) / 1e9;
    expect((new EngineBus)->content(7, '{"baseline":null}', $started + 0.5))->toBeNull()
        ->and(hrtime(true) / 1e9 - $started)->toBeLessThan(0.7);
});

it('reports a request the peer did not take whole, or refused, as not sent', function (string $mode, string $payload): void {
    silentPeer($mode);
    $order = new SignedExecutorOrder($payload, 'read:12', str_repeat('0', 32), 0);
    $started = hrtime(true) / 1e9;
    expect(fn () => (new EngineBus)->read(7, $order, $started + 2.0))->toThrow(RuntimeException::class, 'engine.read_failed');
    expect(hrtime(true) / 1e9 - $started)->toBeLessThan(1.5);
    expect(fn () => (new EngineBus)->content(7, $payload, hrtime(true) / 1e9 + 2.0))->toThrow(RuntimeException::class, 'engine.publish_failed');
})->with([
    'closed part way through the publication' => ['partial', str_repeat('x', 8_000_000)],
    'refused by the server' => ['refuse', 'e30=.c2ln'],
]);

it('takes a reply that is whole by the deadline and drops one that completes after it', function (): void {
    silentPeer('trickle');
    expect((new EngineBus)->read(7, silentOrder(), hrtime(true) / 1e9 + 0.8))->toBe(['a' => 1])
        ->and((new EngineBus)->read(7, silentOrder(), hrtime(true) / 1e9 + 0.2))->toBeNull();
});

it('sends nothing once the deadline has passed', function (): void {
    silentPeer();
    expect(fn () => (new EngineBus)->read(7, silentOrder(), hrtime(true) / 1e9 - 0.1))->toThrow(RuntimeException::class, 'engine.read_failed');
});

it('reads a Node\'s report on a connection of its own, where the engine\'s shared connection, closed by the server, answered no features (instance:destroy 2243)', function (): void {
    silentPeer('report');
    $bus = new EngineBus;

    // The long-running engine's one connection answers once; the server then drops it, and inside the idle window nothing checks it.
    expect($bus->nodeFeatures(9))->toBe(['file.read_content'])
        ->and($bus->nodeFeatures(9))->toBe([])
        // Each read of its own answers the report, however the last one ended.
        ->and($bus->features(9, hrtime(true) / 1e9 + 1.0))->toBe(['file.read_content'])
        ->and($bus->features(9, hrtime(true) / 1e9 + 1.0))->toBe(['file.read_content']);
});

it('tells a report that is missing or not answered from one without the feature', function (): void {
    silentPeer('missing');
    $bus = new EngineBus;

    expect($bus->features(9, hrtime(true) / 1e9 + 1.0))->toBeNull()
        ->and($bus->features(9, hrtime(true) / 1e9 + 1.0))->toBe(['file.read_content']);
});

it('answers no report from a bus that does not reply by the deadline', function (): void {
    silentPeer();
    $started = hrtime(true) / 1e9;

    expect((new EngineBus)->features(9, $started + 0.3))->toBeNull()
        ->and(hrtime(true) / 1e9 - $started)->toBeLessThan(0.5);
});
