<?php

declare(strict_types=1);

use App\Domain\Engine\MachineBus;
use App\Infrastructure\Engine\RustReceiptPlan;
use App\Infrastructure\Engine\RustReceiptSettlement;
use App\Infrastructure\Processes\CommandResult;
use App\Infrastructure\Ssh\KnownHostsStore;
use App\Infrastructure\Ssh\RemoteCommand;
use App\Infrastructure\Ssh\SshConnection;
use App\Infrastructure\Ssh\SshExecutor;
use App\Infrastructure\Ssh\SshKeyProvider;
use App\Models\Node;
use App\Models\Operation;
use App\Models\OperationEngineStep;
use Illuminate\Foundation\Testing\LazilyRefreshDatabase;

uses(LazilyRefreshDatabase::class);

beforeEach(function (): void {
    $bus = Mockery::mock(MachineBus::class);
    $bus->shouldReceive('publishStart')->atMost()->once();
    app()->instance(MachineBus::class, $bus);
    $node = fn (string $name, string $address): Node => Node::withoutEvents(fn (): Node => Node::query()->create([
        'name' => $name, 'wireguard_ip' => $address, 'public_ssh_host' => $address,
        'status' => 'active', 'platform' => 'linux', 'user' => 'orbit',
    ]));
    $this->owner = $node('owner', '192.0.2.10');
    $this->witness = $node('witness', '192.0.2.11');
    $this->operation = Operation::query()->create([
        'kind' => 'ai_router.task_guard', 'target_type' => 'node', 'target_id' => $this->owner->id,
        'node_id' => $this->owner->id, 'status' => 'queued', 'input' => [],
        'lock_key' => 'ai-router-guard:'.$this->owner->id,
    ]);
});

it('freezes each admitted Node and resource target across the ordered receipt graph', function (): void {
    $target = $this->witness->id.':ai-router-forwarder';
    app(RustReceiptPlan::class)->bindAcrossNodes($this->operation, [
        'owner' => ['action' => 'file.ensure', 'input' => []],
        'witness' => ['node' => $this->witness->id, 'target' => $target,
            'action' => 'nft.counter.read', 'input' => ['table' => 'orbit_ai_router_forwarder'], 'expect' => []],
    ], [$this->witness->id]);

    $plan = $this->operation->refresh()->state['engine']['receipt_plan'];
    expect($plan['participants'])->toBe([$this->owner->id, $this->witness->id])
        ->and($plan['steps']['owner']['node'])->toBe($this->owner->id)
        ->and($plan['steps']['witness']['target'])->toBe($target);
    $step = OperationEngineStep::query()->where('operation_id', $this->operation->id)->where('name', 'witness')->sole();
    expect($step->node_id)->toBe($this->witness->id)->and($step->target)->toBe($target)->and($step->after)->toBe(['owner']);
});

it('refuses an unadmitted Node before binding any steps', function (): void {
    expect(fn () => app(RustReceiptPlan::class)->bindAcrossNodes($this->operation, [
        'owner' => ['action' => 'file.ensure', 'input' => []],
        'witness' => ['node' => $this->witness->id, 'action' => 'file.ensure', 'input' => []],
    ], []))->toThrow(RuntimeException::class, 'engine.plan_node_invalid');

    expect(OperationEngineStep::query()->where('operation_id', $this->operation->id)->exists())->toBeFalse();
    expect($this->operation->refresh()->state['engine'] ?? null)->toBeNull();
});

it('recovers an expired order only on its bound witness Node', function (bool $matching): void {
    $this->freezeTime();
    $node = $this->witness->id;
    $action = 'file.ensure';
    $target = (string) $node;
    app(RustReceiptPlan::class)->bindAcrossNodes($this->operation, [
        'witness' => ['node' => $node, 'action' => $action, 'input' => []],
    ], [$node]);
    $expires = now()->getTimestampMs() - 1;
    $publication = ['step' => 'witness', 'expires_ms' => $expires, 'sends' => 1,
        'node' => $matching ? $node : $this->owner->id, 'target' => $target];
    $state = $this->operation->state;
    $state['engine']['receipt_publication'] = $publication;
    $this->operation->update(['status' => 'running', 'cancel_requested_at' => now(), 'state' => $state]);
    OperationEngineStep::query()->where('operation_id', $this->operation->id)->where('name', 'witness')->sole()->update([
        'status' => 'sent', 'first_sent_ms' => $expires - 8000, 'first_order_expires_ms' => $expires,
    ]);

    $ssh = Mockery::mock(SshExecutor::class);
    app()->instance(SshExecutor::class, $ssh);
    if (! $matching) {
        $ssh->shouldNotReceive('execute');
        app(RustReceiptSettlement::class)->observeJournal($this->operation);
        expect($this->operation->refresh()->state['engine']['receipt_journal'] ?? null)->toBeNull();

        return;
    }

    $identity = $this->operation->id.':witness';
    $record = ['record' => 'done', 'operation' => $identity, 'action' => $action, 'target' => $target, 'outcome' => ['status' => 'applied', 'changes' => 1]];
    $keys = Mockery::mock(SshKeyProvider::class);
    $keys->shouldReceive('privateKeyPath')->once()->andReturn('/fixture/key');
    app()->instance(SshKeyProvider::class, $keys);
    $hosts = Mockery::mock(KnownHostsStore::class);
    $hosts->shouldReceive('path')->once()->andReturn('/fixture/known_hosts');
    app()->instance(KnownHostsStore::class, $hosts);
    $address = $this->witness->wireguard_ip;
    $ssh->shouldReceive('execute')->once()->withArgs(static function (SshConnection $connection, RemoteCommand $command) use ($address, $identity, $action, $target): bool {
        expect($connection->host)->toBe($address)
            ->and($command->arguments)->toContain(sprintf('"operation":"%s","action":"%s","target":"%s"', $identity, $action, $target));

        return true;
    })->andReturn(new CommandResult(0, now()->getTimestampMs()."\naccepts\n0\n".json_encode($record, JSON_THROW_ON_ERROR), '', 1, false));

    app(RustReceiptSettlement::class)->observeJournal($this->operation);

    $journal = $this->operation->refresh()->state['engine']['receipt_journal'];
    expect($journal['publication'])->toBe($publication)
        ->and($journal['result'])->toMatchArray(['status' => 'applied', 'operation' => $identity, 'target' => $target]);
})->with(['pinned publication' => true, 'wrong Node in publication' => false]);
