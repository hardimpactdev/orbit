<?php

declare(strict_types=1);

namespace Tests\Support;

use App\Infrastructure\Engine\EngineBus;
use App\Infrastructure\Engine\NatsCredentials;
use Basis\Nats\Client;
use Basis\Nats\Message\Payload;
use RuntimeException;

final class NatsTestClient extends Client
{
    /** @var array<string, mixed> */
    public array $requests = [];

    /** @var list<string> Every subject dispatched, in order, repeats included. */
    public array $published = [];

    public bool $unreachable = false;

    public bool $alive = true;

    public bool $throwOnPing = false;

    public int $pings = 0;

    public static function install(): self
    {
        $client = new self;
        config(['orbit.engine.nats.seed' => NatsCredentials::newSeed()]);
        app()->instance(EngineBus::class, new EngineBus(static fn (): Client => $client));

        return $client;
    }

    public function ping(): bool
    {
        $this->pings++;
        if ($this->throwOnPing) {
            throw new RuntimeException('closed socket');
        }

        return $this->alive && ! $this->unreachable;
    }

    public function dispatch(string $name, mixed $payload, ?float $timeout = null): mixed
    {
        $this->requests[$name] = $payload;
        $this->published[] = $name;
        if ($this->unreachable) {
            throw new RuntimeException('fixture unreachable');
        }

        return new Payload('{"seq":1}');
    }
}
