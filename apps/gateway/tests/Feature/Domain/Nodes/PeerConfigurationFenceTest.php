<?php

declare(strict_types=1);

use App\Actions\Operations\ExpireOperationAction;
use App\Domain\Nodes\NodeProvisioningException;
use App\Domain\Nodes\PeerConfigurationFence;
use App\Domain\Operations\OperationStatus;
use App\Domain\Operations\OperationStore;
use App\Domain\Shared\ResourceOperationException;
use App\Infrastructure\WireGuard\NativeWireGuardPeerDnsRepairer;
use App\Models\Operation;
use Illuminate\Foundation\Testing\LazilyRefreshDatabase;
use Illuminate\Support\Facades\DB;
use Tests\Support\SwampNodeFixture;

uses(LazilyRefreshDatabase::class);

it('fences occupied peers through terminal settlement', function (string $kind): void {
    $node = SwampNodeFixture::ensure();
    $id = $node->id;
    $operation = Operation::query()->create([
        'kind' => $kind, 'operation_version' => 1, 'target_type' => 'node',
        'target_id' => $id, 'node_id' => $id, 'status' => OperationStatus::Running,
        'lock_key' => OperationStore::lockKey('node', $id), 'input' => ['peer_configuration_nodes' => [$id, 42]],
        'state' => [], 'sequence' => 1, 'attempts' => 0,
    ]);

    $fence = app(PeerConfigurationFence::class);
    expect(fn () => $fence->hold([42], fn () => null))->toThrow(ResourceOperationException::class, 'Another Operation owns');
    expect($fence->hold([43], fn () => 'independent'))->toBe('independent');
    expect(fn () => app(NativeWireGuardPeerDnsRepairer::class)->repair($node))
        ->toThrow(NodeProvisioningException::class, 'Another Operation owns');

    $operation->forceFill(['status' => OperationStatus::Failed, 'error_code' => 'operation.timed_out',
        'finished_at' => now()->subHours(2), 'state' => ['native_timeout' => []]])->save();
    app(ExpireOperationAction::class)->releaseStaleHolds();
    expect(fn () => $fence->hold([42], fn () => null))->toThrow(ResourceOperationException::class, 'Another Operation owns');

    $operation->forceFill(['lock_key' => null, 'state' => ['native_timeout' => ['native_terminal_status' => 'cancelled']]])->save();
    expect($fence->hold([42], fn () => 'settled'))->toBe('settled');
})->with(PeerConfigurationFence::Kinds);

it('holds the peer across synchronous work without keeping a database transaction open', function (): void {
    $id = SwampNodeFixture::ensure()->id;
    $fence = app(PeerConfigurationFence::class);
    $depth = DB::transactionLevel();

    $fence->hold([$id], function () use ($fence, $id, $depth): void {
        expect(DB::transactionLevel())->toBe($depth);
        expect(fn () => $fence->hold([$id], fn () => null))->toThrow(ResourceOperationException::class, 'Another Operation owns');
        expect($fence->hold([$id + 1], fn () => 'independent'))->toBe('independent');
    });

    expect($fence->hold([$id], fn () => 'released'))->toBe('released');
});
