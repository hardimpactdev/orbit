<?php

declare(strict_types=1);

use App\Domain\Nodes\RoleName;
use App\Infrastructure\Engine\NatsCredentials;
use App\Models\Node;
use Illuminate\Foundation\Testing\LazilyRefreshDatabase;

// The proof batch setup's bus preflight (tools/swamp-proof-guest/executor-order.php `bus`): whether the nested Gateway runs the
// engine, and the bus URL its converge gives an executor. The runner refuses an engine without a URL before it installs anything.

uses(LazilyRefreshDatabase::class);

beforeEach(function (): void {
    require_once base_path('../../tools/swamp-proof-guest/executor-order.php');
    $this->gateway = Node::withoutEvents(fn (): Node => Node::query()->create([
        'name' => 'gateway', 'status' => 'active', 'platform' => 'linux', 'wireguard_ip' => '10.44.0.1', 'public_ssh_host' => '10.44.0.1', 'user' => 'orbit',
    ]));
    $this->gateway->roles()->create(['role' => RoleName::Gateway, 'status' => 'active']);
    config(['orbit.engine.nats.seed' => NatsCredentials::newSeed(), 'orbit.engine.nats.port' => 4222]);
});

it('gives the engine and its bus URL', function (): void {
    expect(proofBus())->toBe(['engine' => true, 'url' => 'nats://10.44.0.1:4222']);
});

it('says the engine runs without a URL when the Gateway Node has no WireGuard address', function (): void {
    $this->gateway->forceFill(['wireguard_ip' => ''])->saveQuietly();

    expect(proofBus())->toBe(['engine' => true, 'url' => null]);
});

it('says no engine runs without the engine key', function (): void {
    config(['orbit.engine.nats.seed' => null]);

    expect(proofBus())->toBe(['engine' => false, 'url' => null]);
});
