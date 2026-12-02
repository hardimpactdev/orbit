<?php

declare(strict_types=1);

use App\Domain\Engine\Engine;
use App\Domain\Nodes\RustNodeSshPlan;
use App\Domain\Operations\OperationStatus;
use App\Domain\Operations\OperationStore;
use App\Models\Node;
use Illuminate\Foundation\Testing\LazilyRefreshDatabase;

uses(LazilyRefreshDatabase::class);

it('settles an expired Rust enrollment through the stock projection and releases its hold', function (bool $existed): void {
    $node = Node::withoutEvents(static fn (): Node => Node::query()->create([
        'name' => 'mac-fixture', 'platform' => 'macos', 'user' => 'orbit', 'wireguard_ip' => '10.44.0.30', 'public_ssh_host' => 'mac.example.test',
        'status' => $existed ? 'active' : 'provisioning',
    ]));
    $plan = app(RustNodeSshPlan::class);
    $store = app(OperationStore::class);
    $operation = $plan->createEnrollment($store, $node, null);
    $plan->bind($store, $operation, [...$operation->input,
        '_node_enrollment' => ['existed' => $existed, 'role_snapshots' => []],
    ]);
    expect(Engine::requiresReceipt($operation))->toBeTrue()
        ->and($operation->state)->not->toHaveKey('swamp_start')
        ->and($operation->lock_key)->toBe('node:'.$node->id);
    $state = $operation->state;
    $deadline = $state['engine']['deadline_ms'];
    $state['engine'] += ['started_ms' => $deadline - 1000, 'finished_ms' => $deadline,
        'node_outcome' => ['status' => 'failed', 'error_code' => 'operation.timed_out']];
    $store->change($operation, ['state' => $state]);

    $plan->settle($operation->id);
    $plan->settle($operation->id);

    $operation->refresh();
    expect($operation->status)->toBe(OperationStatus::Failed)
        ->and($operation->error_code)->toBe('operation.timed_out')
        ->and($operation->lock_key)->toBeNull()
        ->and($operation->result)->toBe(['id' => $node->id, 'enrolled' => false, 'failed_step' => 'enrollment'])
        ->and($operation->state['engine'])->not->toHaveKey('node_outcome')
        ->and($node->refresh()->status->value)->toBe($existed ? 'active' : 'failed');
})->with(['new' => false, 'existing' => true]);
