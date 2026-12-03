<?php

declare(strict_types=1);

namespace App\Infrastructure\Engine;

use App\Domain\Engine\EngineRun;
use App\Domain\Engine\MachineBus;
use App\Domain\Engine\NodeReadBus;
use App\Domain\Executor\ExecutorOrderSigner;
use App\Domain\Operations\OperationRunBudgets;
use App\Domain\Operations\OperationStatus;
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
    public function __construct(private EngineBus $bus, private RustEngineWorker $worker, private OperationStore $store, private NodeReadBus $reads) {}

    /** @param list<string> $actions
     * @param  list<string>  $features
     */
    public function available(string $kind, int $node, array $actions, array $features, bool $owned = false, int $revision = 1): bool
    {
        if ((! $owned && ! in_array($kind, config()->array('orbit.rust_receipt_plans'), true)) || ! $this->worker->supportsLocalPlan($kind.'.r'.$revision)) {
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
            $replies = $this->reads->readAll($node, $orders, hrtime(true) / 1e9 + 4);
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
    public function bind(Operation $operation, array $steps): void
    {
        if (! $operation->wasRecentlyCreated) {
            return;
        }
        $this->bindSteps($operation, $steps, null);
    }

    /**
     * Continue a verified native boot under its existing Operation fence.
     *
     * @param  array<string, array<string, mixed>>  $steps
     * @param  array<string, mixed>  $result
     */
    public function bindContainerRearm(Operation $operation, array $steps, array $result): void
    {
        $operation->state = [...($operation->state ?? []), 'container_schedule_rearm' => $result,
            'container_schedule_native_run' => $operation->state['swamp_run_id'] ?? null];
        $this->bindSteps($operation, $steps, null);
    }

    /** A native parent remains bound to its Swamp run when its member takes signed steps.
     * @param  array<string, array<string, mixed>>  $steps
     */
    public function bindNativeMember(Operation $operation, array $steps, string $run): void
    {
        if (($operation->state['swamp_run_id'] ?? null) !== $run
            || $operation->status !== OperationStatus::Running
            || $operation->cancel_requested_at !== null || isset($operation->state['engine'])) {
            throw new RuntimeException('engine.native_member_invalid');
        }
        $this->bindSteps($operation, $steps, $run);
    }

    /** Continue under the native provider's fence and deadline once its result has been validated.
     * @param  array<string, array<string, mixed>>  $steps
     */
    public function bindProviderResult(Operation $operation, array $steps, string $providerRun): void
    {
        $deadline = OperationRunBudgets::deadline($operation);
        if (($operation->state['swamp_run_id'] ?? null) !== $providerRun
            || $operation->status !== OperationStatus::Running || $operation->started_at === null
            || $operation->cancel_requested_at !== null || isset($operation->state['engine'])
            || $deadline === null || ! $deadline->isFuture()) {
            throw new RuntimeException('engine.provider_result_invalid');
        }

        $this->bindSteps($operation, $steps, null, $deadline->getTimestampMs());
    }

    /** @param array<string, array<string, mixed>> $steps */
    private function bindSteps(Operation $operation, array $steps, ?string $nativeRun, ?int $providerDeadline = null): void
    {
        if ($operation->lock_key === null || $steps === []) {
            throw new RuntimeException('engine.fence_missing');
        }
        $after = [];
        foreach ($steps as $name => $spec) {
            $node = $spec['node'] ?? $operation->node_id;
            if (! is_int($node)) {
                throw new RuntimeException('engine.plan_mismatch');
            }
            $steps[$name]['node'] = $node;
            OperationEngineStep::query()->create([
                'operation_id' => $operation->id, 'name' => $name, 'node_id' => $node,
                'action' => $spec['action'], 'target' => $spec['target'] ?? (string) $node, 'after' => $after,
                'budget_ms' => 180_000, 'resend_ms' => $spec['resend_ms'] ?? 10_000, 'optional' => $spec['optional'] ?? false,
                'success' => isset($spec['expect']) || isset($spec['receipt_expect']) ? 'output' : 'applied',
            ]);
            $after = [$name];
        }
        $state = $operation->state ?? [];
        $now = now()->getTimestampMs();
        if ($nativeRun === null) {
            unset($state['swamp_start']);
            $state['swamp_run_id'] = EngineRun::runIdOf($operation->id);
        }
        $operation->state = $state;
        $seconds = OperationRunBudgets::seconds($operation);
        $deadline = $providerDeadline ?? ($nativeRun === null ? $now + 1000 * $seconds : (OperationRunBudgets::deadline($operation)?->getTimestampMs() ?? $now));
        $state['engine'] = [
            'owner' => 'rust', 'start_pending' => true, 'admitted_ms' => $now, 'budget_seconds' => $seconds,
            'deadline_ms' => $deadline,
            ...($operation->status === OperationStatus::Running || $nativeRun !== null || $providerDeadline !== null ? ['started_ms' => $operation->started_at?->getTimestampMs() ?? $now] : []),
            'receipt_plan' => ['kind' => $operation->kind, 'fence' => $operation->lock_key, 'steps' => $steps,
                ...($nativeRun === null ? [] : ['native_run' => $nativeRun])],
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

    public static function nativeMember(Operation $operation): bool
    {
        $run = data_get($operation->state, 'engine.receipt_plan.native_run');

        return $operation->kind === 'instance.register'
            && is_string($run) && $run === ($operation->state['swamp_run_id'] ?? null) && self::owns($operation);
    }

    public static function nativeMemberPending(Operation $operation): bool
    {
        return self::nativeMember($operation) && data_get($operation->state, 'engine.finished_ms') === null;
    }

    /** @return array{action: string, input: array<string, mixed>} */
    public static function createFile(string $path, string $bytes, string $mode = '0644'): array
    {
        return ['action' => 'file.create_if_absent', 'input' => ['path' => $path,
            'content' => ['blob' => ['base64' => base64_encode($bytes)]],
            'owner' => ['user' => 'root', 'group' => 'root', 'mode' => $mode]]];
    }
}
