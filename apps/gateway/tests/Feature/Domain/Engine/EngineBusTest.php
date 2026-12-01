<?php

declare(strict_types=1);

use App\Domain\Executor\SignedExecutorOrder;
use App\Infrastructure\Engine\EngineBus;
use App\Infrastructure\Engine\NatsCredentials;
use Basis\Nats\Client;
use Basis\Nats\Message\Payload;
use Illuminate\Foundation\Testing\LazilyRefreshDatabase;
use Illuminate\Support\Facades\DB;
use Illuminate\Support\Facades\Log;
use Tests\Support\RelayTestClient;

uses(LazilyRefreshDatabase::class);

/** A connection that never touches the network and answers pings and dispatches as told. */
final class IdleTestClient extends Client
{
    public bool $alive = true;

    public bool $throwOnPing = false;

    public int $pings = 0;

    public ?Payload $dispatched = null;

    public bool $refuseDispatch = false;

    /** @var array<string, callable> */
    public array $handlers = [];

    /** @var list<string> */
    public array $log = [];

    public function subscribe(string $name, ?callable $handler = null): self
    {
        $this->handlers[$name] = $handler;

        return $this;
    }

    /** Delivers one queued engine event on the first read, then ends the consumer's loop. */
    public function process(null|int|float $timeout = 0, bool $reply = true): mixed
    {
        $this->log[] = 'process';
        if (count(array_keys($this->log, 'process', true)) > 1) {
            throw new LogicException('end of the fixture');
        }

        if (isset($this->handlers['relay.open.>'])) {
            throw new LogicException('end of the fixture');
        }

        return ($this->handlers[EngineBus::EventsDeliver])(new Payload('{"queued":true}'));
    }

    public array $requests = [];

    public function ping(): bool
    {
        $this->pings++;
        if ($this->throwOnPing) {
            throw new RuntimeException('closed socket');
        }

        return $this->alive;
    }

    public function dispatch(string $name, mixed $payload, ?float $timeout = null): mixed
    {
        $this->requests[$name][] = $payload;
        if ($this->refuseDispatch) {
            throw new RuntimeException('consumer create refused');
        }

        return $this->dispatched;
    }
}

it('answers a message its work handled with an acknowledgement', function (): void {
    $handler = EngineBus::settle(static function (Payload $payload): void {});

    expect($handler(new Payload('{}')))->toBe(EngineBus::Ack);
});

it('answers a message whose work threw with a delayed negative acknowledgement, the only reply it sends', function (): void {
    $handler = EngineBus::settle(static fn (Payload $payload) => throw new RuntimeException('engine.publish_failed'));

    expect($handler(new Payload('{}')))->toBe('-NAK {"delay": 1000000000}');
});

it('replaces a connection that sat idle and no longer answers a ping', function (): void {
    $made = [];
    $bus = new EngineBus(function () use (&$made): Client {
        return $made[] = new IdleTestClient;
    });

    $first = $bus->client();
    $this->travel(5)->seconds();
    expect($bus->client())->toBe($first)->and($first->pings)->toBe(0);

    $this->travel(11)->seconds();
    expect($bus->client())->toBe($first)->and($first->pings)->toBe(1);

    $first->alive = false;
    $this->travel(11)->seconds();
    expect($bus->client())->not->toBe($first)->and($made)->toHaveCount(2);

    $second = $made[1];
    $second->throwOnPing = true;
    $this->travel(11)->seconds();
    expect($bus->client())->not->toBe($second)->and($made)->toHaveCount(3);
});

it('still sets up the consumer once and publishes orders from callers without a claim', function (): void {
    $client = new IdleTestClient;
    $client->dispatched = new Payload('{"seq":1}');
    $bus = new EngineBus(static fn (): Client => $client);

    $bus->publishOrder(3, new SignedExecutorOrder('first.fixture', '7:first', 'nonce-first', 1000));
    $bus->publishOrder(3, new SignedExecutorOrder('second.fixture', '7:second', 'nonce-second', 1000));

    expect(array_keys($client->requests))->toBe(['$JS.API.CONSUMER.CREATE.ORDERS.node-3', 'orbit.node.3.orders'])
        ->and($client->requests['$JS.API.CONSUMER.CREATE.ORDERS.node-3'])->toHaveCount(1);
    $orders = $client->requests['orbit.node.3.orders'];
    expect(array_map(static fn (Payload $order): string => $order->body, $orders))->toBe(['first.fixture', 'second.fixture'])
        ->and(array_map(static fn (Payload $order): string => $order->getHeader('Nats-Msg-Id'), $orders))->toBe(['nonce-first', 'nonce-second']);
});

it('reads node_targets from the Node capability report and defaults to empty for older executors', function (): void {
    $client = new IdleTestClient;
    $bus = new EngineBus(static fn (): Client => $client);

    $client->dispatched = new Payload('{"actions":["instance.club_key","instance.checkout"],"node_targets":["instance.club_key"]}');
    expect($bus->nodeTargetActions(3))->toBe(['instance.club_key']);

    $client->dispatched = new Payload('{"actions":["instance.club_key"]}');
    expect($bus->nodeTargetActions(3))->toBe([]);
});

it('reads the optional inputs a Node executor takes from its report, and none from an older executor', function (): void {
    $client = new IdleTestClient;
    $bus = new EngineBus(static fn (): Client => $client);

    $client->dispatched = new Payload('{"actions":["instance.t3"],"features":["instance.t3_pairing"]}');
    expect($bus->nodeFeatures(3))->toBe(['instance.t3_pairing']);

    $client->dispatched = new Payload('{"actions":["instance.t3"],"node_targets":[]}');
    expect($bus->nodeFeatures(3))->toBe([]);
});

it('takes a receipt\'s Node from its subject and ignores the Node its body names', function (): void {
    $payload = new Payload('{"node": 9, "line": {"operation": "5:ensure-0", "status": "applied"}}');
    $payload->subject = 'orbit.receipts.3';

    expect(EngineBus::receipt($payload))->toBe(['node' => 3, 'line' => ['operation' => '5:ensure-0', 'status' => 'applied']]);
});

it('terminates a message it cannot read, so it never comes back', function (): void {
    $unreadable = new Payload('not json');
    $unreadable->subject = 'orbit.receipts.3';
    $elsewhere = new Payload('{"line": {}}');
    $elsewhere->subject = 'orbit.receipts.x';
    $handler = EngineBus::settle(static fn (Payload $payload) => EngineBus::receipt($payload));

    expect($handler($unreadable))->toBe(EngineBus::Term)
        ->and($handler($elsewhere))->toBe(EngineBus::Term);
});

it('reports the consumer ready only after its durable consumers were created', function (): void {
    $client = new IdleTestClient;
    $client->refuseDispatch = true;
    $bus = new EngineBus(static fn (): Client => $client);
    $ready = false;

    expect(fn () => $bus->consume(static fn () => null, static fn () => null, static fn (): string => '', function () use (&$ready): void {
        $ready = true;
    }))->toThrow(RuntimeException::class, 'engine.consumer_failed')
        ->and($ready)->toBeFalse();
});

it('reports ready once it subscribed, also when a queued delivery arrives first', function (): void {
    $client = new IdleTestClient;
    $bus = new EngineBus(static fn (): Client => $client);

    expect(fn () => $bus->consume(static fn () => null, function (string $subject, array $event) use ($client): void {
        $client->log[] = 'event '.json_encode($event);
    }, static fn (): string => '', function () use ($client): void {
        $client->log[] = 'ready';
    }))->toThrow(LogicException::class, 'end of the fixture')
        ->and($client->log)->toBe(['ready', 'process', 'event {"queued":true}', 'process'])
        ->and($client->pings)->toBe(0);
});

it('provisions bounded replay streams and publishes the committed revocation envelope', function (): void {
    $client = RelayTestClient::install();
    $bus = app(EngineBus::class);
    $bus->setup();
    foreach (['EVENTS' => ['orbit.events.>', 3600], 'TARGET_NOTICES' => ['orbit.conn.target.>', 600]] as $stream => [$subject, $age]) {
        $config = json_decode($client->requests['$JS.API.STREAM.CREATE.'.$stream], true);
        expect($config['subjects'])->toBe([$subject])->and($config['retention'])->toBe('limits')
            ->and($config['max_age'])->toBe($age * 1_000_000_000)->and($config['duplicate_window'])->toBe(120_000_000_000)
            ->and($config['max_bytes'])->toBe(256 * 1024 * 1024);
    }
    expect($bus->publishTargetRevocation('lab', 2, 7, [11, 12]))->toBeTrue()
        ->and(json_decode($client->requests['orbit.conn.target.a51146d38077ff992eba84cf1d5e9b249073503eb74868699016153b031a38f7.2.revoked']->body, true))->toBe([
            'environment_id' => 'lab', 'generation' => 2, 'revision' => 7, 'edge_ids' => [11, 12],
        ]);
});

it('skips a disabled relay quietly without opening a connection', function (): void {
    $client = RelayTestClient::install();
    Log::spy();
    config(['orbit.engine.nats.seed' => null]);
    expect(app(EngineBus::class)->publishTargetRevocation('lab', 1, 2, [3]))->toBeFalse()
        ->and($client->requests)->toBe([]);
    Log::shouldNotHaveReceived('warning');
});

it('provisions every machine stream before connecting to an unavailable relay account', function (): void {
    $core = new RelayTestClient;
    $attempts = 0;
    $bus = new EngineBus(function () use ($core, &$attempts): Client {
        if (++$attempts === 1) {
            return $core;
        }
        throw new RuntimeException('Relay account unavailable');
    });
    Log::spy();
    $bus->setup();

    expect($attempts)->toBe(2)->and(array_keys($core->requests))->toBe(array_map(
        static fn (string $name): string => '$JS.API.STREAM.CREATE.'.$name,
        ['ORDERS', 'RECEIPTS', 'ENGINE', 'KV_CONTENT', 'KV_NODES'],
    ));
    Log::shouldHaveReceived('warning')->with('engine.relay_setup_failed', ['exception' => RuntimeException::class])->once();
});

it('replaces an idle relay connection before publishing the next event', function (): void {
    config(['orbit.engine.nats.seed' => NatsCredentials::newSeed()]);
    $made = [];
    $bus = new EngineBus(function () use (&$made): Client {
        return $made[] = new RelayTestClient;
    });
    Log::spy();

    expect($bus->publishTargetRevocation('lab', 1, 1, [1]))->toBeTrue()
        ->and($made)->toHaveCount(1)
        ->and($made[0]->pings)->toBe(0);

    $this->travel(5)->seconds();
    expect($bus->publishTargetRevocation('lab', 1, 2, [2]))->toBeTrue()
        ->and($made)->toHaveCount(1)
        ->and($made[0]->pings)->toBe(0);

    $this->travel(11)->seconds();
    expect($bus->publishTargetRevocation('lab', 1, 3, [3]))->toBeTrue()
        ->and($made)->toHaveCount(1)
        ->and($made[0]->pings)->toBe(1);

    $made[0]->alive = false;
    $this->travel(11)->seconds();
    expect($bus->publishTargetRevocation('lab', 2, 1, [4]))->toBeTrue()
        ->and($made)->toHaveCount(2)
        ->and($made[0]->pings)->toBe(2)
        ->and($made[0]->requests)->not->toHaveKey(EngineBus::revocationSubject('lab', 2))
        ->and($made[1]->requests)->toHaveKey(EngineBus::revocationSubject('lab', 2));

    $made[1]->throwOnPing = true;
    $this->travel(11)->seconds();
    expect($bus->publishTargetRevocation('lab', 3, 1, [5]))->toBeTrue()
        ->and($made)->toHaveCount(3)
        ->and($made[1]->pings)->toBe(1)
        ->and($made[2]->requests)->toHaveKey(EngineBus::revocationSubject('lab', 3));

    Log::shouldNotHaveReceived('warning');
});

it('backs off after dispatch on a cached connection fails', function (): void {
    config(['orbit.engine.nats.seed' => NatsCredentials::newSeed()]);
    $made = [];
    $outage = false;
    $bus = new EngineBus(function () use (&$made, &$outage): Client {
        $client = new RelayTestClient;
        $client->unreachable = $outage;

        return $made[] = $client;
    });
    Log::spy();

    expect($bus->publishTargetRevocation('lab', 1, 1, [1]))->toBeTrue()
        ->and($made)->toHaveCount(1);

    $made[0]->unreachable = true;
    $outage = true;
    expect($bus->publishTargetRevocation('lab', 2, 1, [2]))->toBeFalse()
        ->and($made)->toHaveCount(1);

    expect($bus->publishTargetRevocation('lab', 3, 1, [3]))->toBeFalse()
        ->and($made)->toHaveCount(1);
    Log::shouldHaveReceived('warning')->once();
});

it('skips publishing quietly when the Gateway has no address', function (): void {
    config(['orbit.engine.nats.seed' => NatsCredentials::newSeed()]);
    Log::spy();
    expect((new EngineBus)->publishTargetRevocation('lab', 1, 1, []))->toBeFalse();
    Log::shouldNotHaveReceived('warning');
});

it('contains a failed address lookup and skips further queries during backoff', function (): void {
    config(['orbit.engine.nats.seed' => NatsCredentials::newSeed()]);
    $attempts = 0;
    DB::connection()->beforeExecuting(function (string $sql) use (&$attempts): void {
        if (str_contains($sql, '"nodes"')) {
            $attempts++;
            throw new RuntimeException('address unavailable');
        }
    });
    Log::spy();
    $bus = new EngineBus;
    expect($bus->publishTargetRevocation('lab', 1, 1, []))->toBeFalse()
        ->and($bus->publishTargetRevocation('lab', 1, 2, []))->toBeFalse()
        ->and($attempts)->toBe(1);
    Log::shouldHaveReceived('warning')->once();
});

it('replaces an idle relay socket before the first consumer open', function (): void {
    config(['orbit.engine.nats.seed' => NatsCredentials::newSeed()]);
    $old = new RelayTestClient;
    $listener = new IdleTestClient;
    $fresh = new IdleTestClient;
    $name = 'conn-c-NSERVER-42';
    $fresh->dispatched = new Payload(json_encode(['name' => $name, 'stream_name' => 'EVENTS', 'config' => ['filter_subject' => 'orbit.events.>']], JSON_THROW_ON_ERROR));
    $connections = [$old, $listener, $fresh];
    $bus = new EngineBus(function () use (&$connections): Client {
        return array_shift($connections);
    });
    expect($bus->publishTargetRevocation('lab', 1, 1, []))->toBeTrue();
    $old->alive = false;
    $this->travel(11)->seconds();
    try {
        $bus->serveRelay();
    } catch (LogicException $exception) {
        expect($exception->getMessage())->toBe('end of the fixture');
    }
    $request = new Payload('{}');
    $request->subject = "relay.open.EVENTS.{$name}.events";
    expect(($listener->handlers['relay.open.>'])($request))->toBe(json_encode(['name' => $name]))
        ->and($old->pings)->toBe(1);
});
