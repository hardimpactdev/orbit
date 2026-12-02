<?php

declare(strict_types=1);

use App\Domain\Engine\EngineRun;
use App\Domain\Metrics\MetricsMutationFence;
use App\Domain\Nodes\RoleName;
use App\Domain\Operations\OperationStatus;
use App\Domain\Operations\OperationStore;
use App\Domain\Operations\RoutePublicationHolds;
use App\Domain\Settings\SettingRepository;
use App\Domain\Settings\SettingScope;
use App\Domain\Settings\SettingScopeType;
use App\Domain\Settings\SettingValueProtection;
use App\Domain\Shared\LifecycleStatus;
use App\Infrastructure\Engine\RustReceiptSettlement;
use App\Infrastructure\Metrics\NativeMetricsCredentialManager;
use App\Models\Node;
use Illuminate\Foundation\Testing\LazilyRefreshDatabase;
use Illuminate\Support\Facades\DB;
use Illuminate\Support\Facades\Queue;

uses(LazilyRefreshDatabase::class);

it('projects an owned Metrics removal receipt once and keeps the retained credential', function (bool $successful): void {
    Queue::fake();
    $node = Node::withoutEvents(fn (): Node => Node::query()->create([
        'name' => 'metrics-owner', 'platform' => 'linux', 'status' => 'active', 'wireguard_ip' => '10.44.0.2',
        'public_ssh_host' => '10.44.0.2', 'user' => 'orbit',
    ]));
    $assignment = $node->roles()->create(['role' => RoleName::Metrics, 'status' => LifecycleStatus::Removing]);
    $settings = app(SettingRepository::class);
    $scope = new SettingScope(SettingScopeType::Node, $node->id);
    $key = NativeMetricsCredentialManager::ActivePasswordKey;
    $fixture = bin2hex(random_bytes(16));
    $settings->put($scope, $key, $fixture, SettingValueProtection::Secret);

    $store = app(OperationStore::class);
    $operation = $store->create('metrics.disable', 'metrics', $node->id, $node->id, [
        'enabled' => false,
        'purge_data' => false,
        'assignment_id' => $assignment->id,
        'certificates' => ['leaves' => [], 'withdrawals' => [['node_id' => $node->id, 'scope' => 'role-metrics']]],
        'caddy' => ['node_id' => $node->id],
    ], 'operator', null, lockKey: MetricsMutationFence::LockKey, prepareNativeStart: false);
    expect(app(RoutePublicationHolds::class)->holdRun($operation, [$node->id]))->toBeTrue();
    $now = now()->getTimestampMs();
    $status = $successful ? OperationStatus::Succeeded : OperationStatus::Failed;
    $store->change($operation, [
        'status' => OperationStatus::Running,
        'state' => [
            'swamp_run_id' => EngineRun::runIdOf($operation->id),
            'engine' => [
                'owner' => 'rust',
                'receipt_plan' => ['kind' => 'metrics.disable'],
                'started_ms' => $now,
                'finished_ms' => $now,
                'receipt_outcome' => ['status' => $status->value, 'published' => true],
            ],
        ],
    ]);

    $settlement = app(RustReceiptSettlement::class);
    $settlement->apply($operation->id);
    $operation->refresh();
    expect($operation->status)->toBe($status)
        ->and($operation->lock_key)->toBeNull()
        ->and($settings->get($scope, $key) === $fixture)->toBeTrue()
        ->and(DB::table('route_publication_holds')->where('operation_id', $operation->id)->exists())->toBeFalse();
    if ($successful) {
        expect($assignment->fresh())->toBeNull()
            ->and($operation->result)->toBe(['node_id' => $node->id, 'ready' => true, 'status' => 'removed', 'publication_cleanup' => 'cleaned']);
    } else {
        expect($assignment->refresh()->status)->toBe(LifecycleStatus::Failed)
            ->and($assignment->error_code)->toBe('operation.native_failed');
    }

    $sequence = $operation->sequence;
    $settlement->apply($operation->id);
    expect($operation->refresh()->sequence)->toBe($sequence);
})->with([true, false]);

it('holds Metrics enable through certificate installation and the verified HTTPS check', function (): void {
    Queue::fake();
    $node = Node::withoutEvents(fn (): Node => Node::query()->create([
        'name' => 'metrics-owner', 'platform' => 'linux', 'status' => 'active', 'wireguard_ip' => '10.44.0.2',
        'public_ssh_host' => '10.44.0.2', 'user' => 'orbit',
    ]));
    $assignment = $node->roles()->create(['role' => RoleName::Metrics, 'status' => LifecycleStatus::Provisioning]);
    $store = app(OperationStore::class);
    $operation = $store->create('metrics.enable', 'metrics', $node->id, $node->id, [
        'enabled' => true,
        'purge_data' => false,
        'assignment_id' => $assignment->id,
        'certificates' => ['leaves' => [], 'withdrawals' => []],
        'caddy' => ['node_id' => $node->id],
    ], 'operator', null, lockKey: MetricsMutationFence::LockKey, prepareNativeStart: false);
    expect(app(RoutePublicationHolds::class)->holdRun($operation, [$node->id]))->toBeTrue();
    $now = now()->getTimestampMs();
    $state = [
        'swamp_run_id' => EngineRun::runIdOf($operation->id),
        'engine' => [
            'owner' => 'rust',
            'receipt_plan' => ['kind' => 'metrics.enable'],
            'started_ms' => $now,
            'finished_ms' => $now,
            'receipt_outcome' => ['status' => 'succeeded', 'published' => true],
        ],
    ];
    $held = fn (): bool => DB::table('route_publication_holds')->where('operation_id', $operation->id)->exists();
    $settlement = app(RustReceiptSettlement::class);
    foreach (['prepare', 'publish'] as $phase) {
        $state['engine']['metrics_enable_phase'] = $phase;
        $store->change($operation, ['status' => OperationStatus::Running, 'state' => $state]);
        $settlement->apply($operation->id);
        expect($operation->refresh()->status)->toBe(OperationStatus::Running)
            ->and($operation->lock_key)->toBe(MetricsMutationFence::LockKey)
            ->and($assignment->refresh()->status)->toBe(LifecycleStatus::Provisioning)
            ->and($held())->toBeTrue();
    }

    $state['engine']['metrics_enable_phase'] = 'settled';
    $store->change($operation, ['state' => $state]);
    $settlement->apply($operation->id);
    expect($operation->refresh()->status)->toBe(OperationStatus::Succeeded)
        ->and($operation->lock_key)->toBeNull()
        ->and($assignment->refresh()->status)->toBe(LifecycleStatus::Active)
        ->and($operation->result)->toBe(['node_id' => $node->id, 'ready' => true, 'status' => 'active', 'publication_cleanup' => null])
        ->and($held())->toBeFalse();
});
