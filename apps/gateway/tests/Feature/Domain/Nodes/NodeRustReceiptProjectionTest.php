<?php

declare(strict_types=1);

use App\Domain\Engine\EngineRun;
use App\Domain\Nodes\NodeConvergeResult;
use App\Domain\Nodes\RustNodeAgentRekey;
use App\Domain\Operations\OperationStatus;
use App\Domain\Operations\OperationStore;
use App\Infrastructure\Engine\RustReceiptSettlement;
use App\Models\Node;
use App\Models\Operation;
use Illuminate\Foundation\Testing\LazilyRefreshDatabase;
use Illuminate\Support\Facades\DB;

uses(LazilyRefreshDatabase::class);

function nodeReceiptOutcome(Node $node, string $kind, array $input, string $status, ?string $failedStep = null): Operation
{
    $fence = OperationStore::lockKey('node', $node->id);
    $operation = app(OperationStore::class)->create($kind, 'node', $node->id, $node->id, $input, 'operator', null, $fence, prepareNativeStart: false);
    $now = now()->getTimestampMs();
    $operation->forceFill(['status' => OperationStatus::Running, 'started_at' => now(), 'state' => [
        'swamp_run_id' => EngineRun::runIdOf($operation->id),
        'engine' => [
            'owner' => 'rust', 'started_ms' => $now - 100, 'finished_ms' => $now,
            'receipt_plan' => ['kind' => $kind, 'fence' => $fence],
            'receipt_outcome' => ['status' => $status, 'timed_out' => false, 'failed_step' => $failedStep],
        ],
    ]])->save();

    return $operation;
}

function nodeReceiptTarget(): Node
{
    return Node::withoutEvents(fn (): Node => Node::query()->forceCreate([
        'name' => 'receipt-fixture', 'status' => 'active', 'platform' => 'linux', 'architecture' => 'x86_64',
        'wireguard_ip' => '10.44.0.7', 'public_ssh_host' => '10.44.0.7', 'user' => 'orbit', 'agent_secret_hash' => str_repeat('a', 64),
    ]));
}

it('atomically projects rekey and retires the handoff for each terminal outcome', function (string $worker, bool $cancel): void {
    $node = nodeReceiptTarget();
    $next = str_repeat('b', 64);
    $operation = nodeReceiptOutcome($node, 'node.agent_rekey', ['_agent_rekey' => ['verifier_hash' => $next]], $worker, 'verify-key');
    if ($cancel) {
        $operation->forceFill(['cancel_requested_at' => now()])->save();
    }
    DB::table(RustNodeAgentRekey::Transfers)->insert(['operation_id' => $operation->id, 'sealed' => 'sealed-fixture']);
    app(RustReceiptSettlement::class)->apply($operation->id);
    app(RustReceiptSettlement::class)->apply($operation->id);

    $success = $worker === 'succeeded' && ! $cancel;
    expect($node->refresh()->agent_secret_hash)->toBe($success ? $next : str_repeat('a', 64))
        ->and($operation->refresh()->status->value)->toBe($cancel ? 'cancelled' : $worker)
        ->and($operation->lock_key)->toBeNull()
        ->and($operation->result)->toBe(match (true) {
            $success => ['rekeyed' => true, 'restarted' => true],
            $cancel => [],
            default => ['rekeyed' => false, 'error_code' => 'operation.native_failed'],
        })
        ->and(DB::table(RustNodeAgentRekey::Transfers)->count())->toBe(0);
})->with([
    'verified' => ['succeeded', false],
    'check failed' => ['failed', false],
    'cancel before projection' => ['succeeded', true],
]);

it('uses the stock converge result and retains held digests only after the end checks pass', function (string $status, ?string $step): void {
    $node = nodeReceiptTarget();
    $digests = array_fill_keys(NodeConvergeResult::Skippable, str_repeat('c', 64));
    $operation = nodeReceiptOutcome($node, 'node.converge', ['_converge' => [
        'held_digests' => $digests, 'intent' => ['recorded_digests' => $digests, 'tools' => [], 'roles' => []],
    ]], $status, $step);
    app(RustReceiptSettlement::class)->apply($operation->id);

    expect($operation->refresh()->status->value)->toBe($status)
        ->and($operation->lock_key)->toBeNull()
        ->and($operation->result['digests'])->toBe($digests)
        ->and(array_column($operation->result['phases'], 'status'))->toBe(match ($step) {
            'verify-platform' => ['failed', 'skipped', 'skipped', 'skipped', 'skipped', 'skipped', 'skipped'],
            'verify-cli-file' => ['succeeded', 'unchanged', 'unchanged', 'unchanged', 'unchanged', 'unchanged', 'failed'],
            default => ['succeeded', 'unchanged', 'unchanged', 'unchanged', 'unchanged', 'unchanged', 'succeeded'],
        })
        ->and($node->refresh()->converge_digests)->toBe($status === 'succeeded' ? $digests : null);
})->with([
    'verified' => ['succeeded', null],
    'platform failed' => ['failed', 'verify-platform'],
    'CLI check failed' => ['failed', 'verify-cli-file'],
]);
