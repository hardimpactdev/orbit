<?php

declare(strict_types=1);

use App\Domain\Engine\Engine;
use App\Domain\Executor\SignedExecutorOrder;
use App\Infrastructure\Engine\EngineBus;
use App\Infrastructure\Engine\NatsCredentials;
use App\Models\Operation;
use Basis\Nats\Client;
use Basis\Nats\Message\Msg;
use Basis\Nats\Message\Payload;
use Illuminate\Foundation\Testing\LazilyRefreshDatabase;
use Illuminate\Support\Facades\DB;
use Illuminate\Support\Facades\Http;
use Illuminate\Support\Facades\Log;
use Tests\Support\NatsTestClient;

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

        if (isset($this->handlers['nats.open.>'])) {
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

/** Parse a push delivery using the same HMSG decoder as the live Basis client.
 *
 * @param  array<string, mixed>  $body
 */
function engineReceiptFromWire(array $body, string $messageId): Payload
{
    $headers = "NATS/1.0\r\nNats-Msg-Id: {$messageId}\r\n\r\n";
    $content = $headers.json_encode($body, JSON_THROW_ON_ERROR);
    $framing = 'orbit.receipts.3 1 $JS.ACK.RECEIPTS.gateway-receipts.1.1.1.0.0 '.strlen($headers).' '.strlen($content);

    return Msg::create($framing)->parse($content)->payload;
}

it('relays the wire message ID and intact line only for a Rust owner, acknowledging after worker confirmation', function (): void {
    config(['orbit.rust_engine_socket' => '/test/engine.sock']);
    DB::table('nodes')->insert(['id' => 3, 'name' => 'receipt-fixture', 'status' => 'active', 'public_ssh_host' => '127.0.0.3']);
    $operation = Operation::query()->create(['kind' => 'instance.sleep', 'target_type' => 'instance',
        'target_id' => 7, 'node_id' => 3, 'input' => [], 'status' => 'running', 'state' => ['engine' => ['owner' => 'rust']]]);
    Http::fake(['http://127.0.0.1/engine/receipt' => Http::sequence()->pushStatus(503)->pushStatus(204)]);
    $line = ['operation' => $operation->id.':sleep', 'action' => 'sleep', 'target' => '7',
        'status' => 'done', 'message_id' => 'body-value', 'receipt' => ['sleep' => 'frozen']];
    $body = ['node' => 29, 'message_id' => 'body-envelope-value', 'line' => $line];
    $payload = engineReceiptFromWire($body, 'wire-value');
    $handle = EngineBus::settle(static fn (Payload $payload) => app(Engine::class)->onReceipt(EngineBus::receipt($payload)));

    expect($handle($payload))->toBe(EngineBus::Nak)
        ->and($handle($payload))->toBe(EngineBus::Ack);
    Http::assertSentCount(2);
    foreach (Http::recorded() as [$request]) {
        expect($request->data())->toBe(['node' => 3, 'line' => $line, 'message_id' => 'wire-value']);
    }

    $operation->update(['state' => []]);
    expect($handle($payload))->toBe(EngineBus::Ack);
    Http::assertSentCount(2);
});

it('rejects a receipt body that would replace the wire header through the NATS client', function (): void {
    $payload = engineReceiptFromWire(['line' => ['operation' => '5:sleep'],
        'message' => ['hdrs' => base64_encode("NATS/1.0\r\nNats-Msg-Id: body-value\r\n\r\n")]], 'wire-value');
    $handle = EngineBus::settle(static function (Payload $payload): void {
        EngineBus::receipt($payload);
    });

    expect($handle($payload))->toBe(EngineBus::Term);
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
    $client = NatsTestClient::install();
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

it('skips a disabled realtime bus quietly without opening a connection', function (): void {
    $client = NatsTestClient::install();
    Log::spy();
    config(['orbit.engine.nats.seed' => null]);
    expect(app(EngineBus::class)->publishTargetRevocation('lab', 1, 2, [3]))->toBeFalse()
        ->and($client->requests)->toBe([]);
    Log::shouldNotHaveReceived('warning');
});

it('provisions every machine stream before connecting to an unavailable realtime account', function (): void {
    $core = new NatsTestClient;
    $attempts = 0;
    $bus = new EngineBus(function () use ($core, &$attempts): Client {
        if (++$attempts === 1) {
            return $core;
        }
        throw new RuntimeException('Realtime account unavailable');
    });
    Log::spy();
    $bus->setup();

    expect($attempts)->toBe(2)->and(array_keys($core->requests))->toBe(array_map(
        static fn (string $name): string => '$JS.API.STREAM.CREATE.'.$name,
        ['ORDERS', 'RECEIPTS', 'ENGINE', 'KV_CONTENT', 'KV_NODES'],
    ));
    Log::shouldHaveReceived('warning')->with('engine.realtime_setup_failed', ['exception' => RuntimeException::class])->once();
});

it('replaces an idle realtime connection before publishing the next event', function (): void {
    config(['orbit.engine.nats.seed' => NatsCredentials::newSeed()]);
    $made = [];
    $bus = new EngineBus(function () use (&$made): Client {
        return $made[] = new NatsTestClient;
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
        $client = new NatsTestClient;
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

it('replaces an idle realtime socket before the first consumer open, on the canonical and the conn-server 0.6.6 prefix', function (string $prefix): void {
    config(['orbit.engine.nats.seed' => NatsCredentials::newSeed()]);
    $old = new NatsTestClient;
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
        $bus->serveClientConsumers();
    } catch (LogicException $exception) {
        expect($exception->getMessage())->toBe('end of the fixture');
    }
    $request = new Payload('{}');
    $request->subject = "{$prefix}.open.EVENTS.{$name}.events";
    expect(array_keys($listener->handlers))->toBe(['nats.open.>', 'relay.open.>'])
        ->and(($listener->handlers["{$prefix}.open.>"])($request))->toBe(json_encode(['name' => $name]))
        ->and($fresh->requests)->toHaveKey("\$JS.API.CONSUMER.CREATE.EVENTS.{$name}")
        ->and($old->pings)->toBe(1);
})->with(['nats', 'relay']);

it('opens no consumer for a subject outside a client prefix or its open verb', function (string $subject): void {
    config(['orbit.engine.nats.seed' => NatsCredentials::newSeed()]);
    $listener = new IdleTestClient;
    $broker = new IdleTestClient;
    $name = 'conn-c-NSERVER-42';
    $broker->dispatched = new Payload(json_encode(['name' => $name, 'stream_name' => 'EVENTS', 'config' => ['filter_subject' => 'orbit.events.>']], JSON_THROW_ON_ERROR));
    $connections = [$listener, $broker];
    $bus = new EngineBus(function () use (&$connections): Client {
        return array_shift($connections);
    });
    try {
        $bus->serveClientConsumers();
    } catch (LogicException $exception) {
        expect($exception->getMessage())->toBe('end of the fixture');
    }
    $open = static function (string $subject) use ($listener): mixed {
        $request = new Payload('{}');
        $request->subject = $subject;

        return ($listener->handlers['nats.open.>'])($request);
    };

    expect($open(sprintf($subject, $name)))->toBe('{}')
        ->and($connections)->toBe([$broker])
        ->and($broker->requests)->toBe([])
        // The same handler opens a well-formed request, so the refusal above is the prefix or verb alone.
        ->and($open("nats.open.EVENTS.{$name}.events"))->toBe(json_encode(['name' => $name]))
        ->and($broker->requests)->toHaveKey("\$JS.API.CONSUMER.CREATE.EVENTS.{$name}");
})->with([
    'another prefix' => 'other.open.EVENTS.%s.events',
    'an empty prefix' => '.open.EVENTS.%s.events',
    'a prefix that only starts like one' => 'natsx.open.EVENTS.%s.events',
    'another verb' => 'nats.close.EVENTS.%s.events',
    'a pull verb' => 'relay.INFO.EVENTS.%s.events',
    'an uppercase verb' => 'nats.OPEN.EVENTS.%s.events',
]);

it('opens a consumer through a fresh connection when nats-server restarted under the cached one', function (): void {
    config(['orbit.engine.nats.seed' => NatsCredentials::newSeed()]);
    $listener = new IdleTestClient;
    $stale = new IdleTestClient;
    $fresh = new IdleTestClient;
    $name = 'conn-c-NSERVER-42';
    $created = new Payload(json_encode(['name' => $name, 'stream_name' => 'EVENTS', 'config' => ['filter_subject' => 'orbit.events.>']], JSON_THROW_ON_ERROR));
    $stale->dispatched = $created;
    $fresh->dispatched = $created;
    $connections = [$listener, $stale, $fresh];
    $bus = new EngineBus(function () use (&$connections): Client {
        return array_shift($connections);
    });
    try {
        $bus->serveClientConsumers();
    } catch (LogicException $exception) {
        expect($exception->getMessage())->toBe('end of the fixture');
    }
    $open = static function () use ($listener, $name): mixed {
        $request = new Payload('{}');
        $request->subject = "relay.open.EVENTS.{$name}.events";

        return ($listener->handlers['relay.open.>'])($request);
    };
    expect($open())->toBe(json_encode(['name' => $name]));

    // The broker restarts within the idle window, so the cached socket is used without a ping and fails.
    $stale->refuseDispatch = true;
    expect($open())->toBe(json_encode(['name' => $name]))
        ->and($stale->requests["\$JS.API.CONSUMER.CREATE.EVENTS.{$name}"])->toHaveCount(2)
        ->and($fresh->requests["\$JS.API.CONSUMER.CREATE.EVENTS.{$name}"])->toHaveCount(1)
        ->and($connections)->toBe([])
        ->and($stale->pings)->toBe(0);
});

it('answers a failed consumer open on a fresh connection once, without another connection', function (): void {
    config(['orbit.engine.nats.seed' => NatsCredentials::newSeed()]);
    $listener = new IdleTestClient;
    $down = new IdleTestClient;
    $down->refuseDispatch = true;
    $spare = new IdleTestClient;
    $connections = [$listener, $down, $spare];
    $bus = new EngineBus(function () use (&$connections): Client {
        return array_shift($connections);
    });
    try {
        $bus->serveClientConsumers();
    } catch (LogicException $exception) {
        expect($exception->getMessage())->toBe('end of the fixture');
    }
    $request = new Payload('{}');
    $request->subject = 'nats.open.EVENTS.conn-c-NSERVER-42.events';

    expect(($listener->handlers['nats.open.>'])($request))->toBe('{}')
        ->and($down->requests['$JS.API.CONSUMER.CREATE.EVENTS.conn-c-NSERVER-42'])->toHaveCount(1)
        ->and($connections)->toBe([$spare]);
});

it('answers a failed consumer open on the socket that replaced an idle one, without another connection', function (): void {
    config(['orbit.engine.nats.seed' => NatsCredentials::newSeed()]);
    $listener = new IdleTestClient;
    $idle = new IdleTestClient;
    $replacement = new IdleTestClient;
    $replacement->refuseDispatch = true;
    $spare = new IdleTestClient;
    $name = 'conn-c-NSERVER-42';
    $idle->dispatched = new Payload(json_encode(['name' => $name, 'stream_name' => 'EVENTS', 'config' => ['filter_subject' => 'orbit.events.>']], JSON_THROW_ON_ERROR));
    $connections = [$listener, $idle, $replacement, $spare];
    $bus = new EngineBus(function () use (&$connections): Client {
        return array_shift($connections);
    });
    try {
        $bus->serveClientConsumers();
    } catch (LogicException $exception) {
        expect($exception->getMessage())->toBe('end of the fixture');
    }
    $open = static function () use ($listener, $name): mixed {
        $request = new Payload('{}');
        $request->subject = "nats.open.EVENTS.{$name}.events";

        return ($listener->handlers['nats.open.>'])($request);
    };
    expect($open())->toBe(json_encode(['name' => $name]));

    // Past the idle window the cached socket is pinged, fails the ping and is replaced before the request.
    $idle->alive = false;
    $this->travel(11)->seconds();
    expect($open())->toBe('{}')
        ->and($idle->pings)->toBe(1)
        ->and($replacement->requests["\$JS.API.CONSUMER.CREATE.EVENTS.{$name}"])->toHaveCount(1)
        ->and($connections)->toBe([$spare]);
});
