<?php

declare(strict_types=1);

use App\Domain\Executor\SignedExecutorOrder;
use App\Infrastructure\Engine\EngineBus;
use Basis\Nats\Client;
use Basis\Nats\Message\Payload;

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
