<?php

declare(strict_types=1);

namespace App\Infrastructure\Engine;

use App\Domain\Engine\EngineRun;
use App\Domain\Engine\MachineBus;
use App\Domain\Executor\ExecutorOrderSigner;
use App\Domain\Operations\OperationRunBudgets;
use App\Domain\Operations\OperationStore;
use App\Models\Operation;
use App\Models\OperationEngineStep;
use App\Support\ValidatedData;
use Illuminate\Support\Facades\DB;
use RuntimeException;
use Throwable;

/** Binds a private, ordered graph under the lock already acquired by normal admission. */
final readonly class RustReceiptPlan
{
    public function __construct(private EngineBus $bus, private RustEngineWorker $worker, private OperationStore $store) {}

    /** @param list<string> $actions
     * @param  list<string>  $features
     */
    public function available(string $kind, int $node, array $actions, array $features): bool
    {
        if (! in_array($kind, config()->array('orbit.rust_receipt_plans'), true) || ! $this->worker->supportsLocalPlan($kind.'.r1')) {
            return false;
        }

        return $this->bus->supportsNodePlan($node, $actions, $features);
    }

    /** @param array<string, array{0: string, 1: array<string, mixed>}> $requests
     * @return array<string, array<string, mixed>>|null
     */
    public function read(int $node, array $requests): ?array
    {
        try {
            $signer = ExecutorOrderSigner::fromConfig();
            $orders = array_map(static fn (array $r) => $signer->signRead($node, $r[0], (string) $node, $r[1]), array_values($requests));
            $replies = $this->bus->readAll($node, $orders, hrtime(true) / 1e9 + 4);
        } catch (RuntimeException) {
            return null;
        }
        $result = [];
        foreach (array_keys($requests) as $index => $key) {
            $line = $replies[$index] ?? [];
            if (($line['status'] ?? null) !== 'output' || ($line['action'] ?? null) !== $requests[$key][0]
                || ($line['operation'] ?? null) !== $orders[$index]->operation || ($line['target'] ?? null) !== (string) $node
                || ! is_string($line['stdout'] ?? null) || ! is_array($value = json_decode($line['stdout'], true))) {
                return null;
            }
            $result[$key] = ValidatedData::object($value);
        }

        return $result;
    }

    /** @param array<string, array<string, mixed>> $steps */
    public function bind(Operation $operation, array $steps, bool $promoted = false): void
    {
        if (! $operation->wasRecentlyCreated && ! $promoted) {
            return;
        }
        if ($operation->lock_key === null || $steps === []) {
            throw new RuntimeException('engine.fence_missing');
        }
        $after = [];
        foreach ($steps as $name => $spec) {
            $node = ValidatedData::integer($spec['node'] ?? $operation->node_id);
            $steps[$name]['node'] = $node;
            OperationEngineStep::query()->create([
                'operation_id' => $operation->id, 'name' => $name, 'node_id' => $node,
                'action' => $spec['action'], 'target' => $spec['target'] ?? (string) $node, 'after' => $spec['after'] ?? $after,
                'budget_ms' => $spec['budget_ms'] ?? 180_000, 'resend_ms' => $spec['resend_ms'] ?? 10_000,
                'optional' => $spec['optional'] ?? false,
                'success' => isset($spec['expect']) || isset($spec['receipt_expect']) || ($spec['restore'] ?? $spec['clone'] ?? $spec['create'] ?? null) === 'output'
                    || data_get($spec, 'transfer_preparation.mode') === 'output'
                    || in_array($spec['migrate'] ?? null, ['image', 'checkout', 'stage', 'retention-root', 'pack', 'unpack', 'recheck', 'source-git', 'guest-git',
                        'runtime-source', 'runtime-pack', 'runtime-unpack', 'seed-read', 'seed-inventory'], true)
                    || in_array($spec['transfer'] ?? null, ['layout', 'stage', 'pack', 'unpack'], true) ? 'output' : 'applied',
            ]);
            $after = [$name];
        }
        $state = $operation->state ?? [];
        unset($state['swamp_start']);
        $now = now()->getTimestampMs();
        $state['swamp_run_id'] = EngineRun::runIdOf($operation->id);
        $operation->state = $state;
        $seconds = OperationRunBudgets::seconds($operation);
        $state['engine'] = [
            'owner' => 'rust', 'start_pending' => true, 'admitted_ms' => $now, 'budget_seconds' => $seconds,
            'deadline_ms' => $now + 1000 * $seconds,
            'receipt_plan' => ['kind' => $operation->kind, 'fence' => $operation->lock_key, 'steps' => $steps],
        ];
        $this->store->change($operation, ['state' => $state]);
        DB::afterCommit(static function () use ($operation): void {
            try {
                app(MachineBus::class)->publishStart($operation->id);
            } catch (Throwable $exception) {
                report($exception);
            }
        });
    }

    public static function owns(Operation $operation): bool
    {
        return RustEngineWorker::owns($operation) && data_get($operation->state, 'engine.receipt_plan.kind') === $operation->kind;
    }

    /** @return array{action: string, input: array<string, mixed>} */
    public static function createFile(string $path, string $bytes, string $mode = '0644'): array
    {
        return ['action' => 'file.create_if_absent', 'input' => ['path' => $path,
            'content' => ['blob' => ['base64' => base64_encode($bytes)]],
            'owner' => ['user' => 'root', 'group' => 'root', 'mode' => $mode]]];
    }
}
