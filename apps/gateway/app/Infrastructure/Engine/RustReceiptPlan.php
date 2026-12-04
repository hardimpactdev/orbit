<?php

declare(strict_types=1);

namespace App\Infrastructure\Engine;

use App\Domain\Engine\EngineRun;
use App\Domain\Engine\MachineBus;
use App\Domain\Engine\NodeReadBus;
use App\Domain\Executor\ExecutorOrderSigner;
use App\Domain\Executor\NftTableAdmission;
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
    public function read(int $node, array $requests, ?float $deadline = null): ?array
    {
        $now = hrtime(true) / 1e9;
        if ($deadline !== null && $now >= $deadline) {
            return null;
        }
        try {
            $signer = ExecutorOrderSigner::fromConfig();
            $orders = array_map(static fn (array $r) => $signer->signRead($node, $r[0], (string) $node, $r[1]), array_values($requests));
            $replies = $this->reads->readAll($node, $orders, min($deadline ?? INF, $now + 4));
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
    public function bind(Operation $operation, array $steps, bool $dynamic = false, bool $promoted = false): void
    {
        if (! $operation->wasRecentlyCreated && ! $promoted) {
            return;
        }
        $this->bindSteps($operation, $steps, null, dynamic: $dynamic);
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

    /**
     * Binds a graph whose caller has already admitted each additional Node.
     *
     * @param  array<string, array<string, mixed>>  $steps
     * @param  list<int>  $participants
     */
    public function bindAcrossNodes(Operation $operation, array $steps, array $participants): void
    {
        if (! $operation->wasRecentlyCreated) {
            return;
        }
        if ($operation->node_id === null || $operation->node_id < 1) {
            throw new RuntimeException('engine.plan_node_invalid');
        }
        foreach ($participants as $node) {
            if ($node < 1) {
                throw new RuntimeException('engine.plan_node_invalid');
            }
        }
        $allowed = array_values(array_unique([$operation->node_id, ...$participants]));
        foreach ($steps as $name => $spec) {
            $node = $spec['node'] ?? $operation->node_id;
            if (! in_array($node, $allowed, true)) {
                throw new RuntimeException('engine.plan_node_invalid');
            }
            $target = $spec['target'] ?? (string) $node;
            $action = $spec['action'] ?? null;
            if (! is_string($target) || ! is_string($action)) {
                throw new RuntimeException('engine.plan_target_invalid');
            }
            if (in_array($action, ['nft.table.ensure', 'nft.counter.read'], true)) {
                NftTableAdmission::admit($action, (string) $node, $target, ValidatedData::object($spec['input'] ?? []));
            } elseif ($target !== (string) $node) {
                throw new RuntimeException('engine.plan_target_invalid');
            }
            $steps[$name] = [...$spec, 'node' => $node, 'target' => $target];
        }
        DB::transaction(fn () => $this->bindSteps($operation, $steps, null, participants: $allowed));
    }

    /** Analytics builds its guarded Route graph from the immutable publication plan in the Rust worker. */
    public function bindAnalyticsPublication(Operation $operation): void
    {
        if ($operation->kind !== 'analytics.enable') {
            throw new RuntimeException('engine.plan_kind_invalid');
        }
        if ($operation->wasRecentlyCreated) {
            $this->bindSteps($operation, [], null, deferred: true);
        }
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

    /** @param array<string, array<string, mixed>> $steps
     * @param  list<int>  $participants
     */
    private function bindSteps(Operation $operation, array $steps, ?string $nativeRun, ?int $providerDeadline = null, bool $deferred = false, array $participants = [], bool $dynamic = false): void
    {
        $hostDeploy = $dynamic && $operation->kind === 'instance.deploy'
            && data_get($operation->input, 'deployment.variant') === 'development'
            && ! array_key_exists('origin', $operation->input);
        if (($operation->lock_key === null && ! $hostDeploy) || ($steps === [] && ! $dynamic && ! $deferred)) {
            throw new RuntimeException('engine.fence_missing');
        }
        foreach (self::stepRows($operation->node_id, $steps) as $row) {
            $steps[$row['name']] = $row['spec'];
            unset($row['spec']);
            OperationEngineStep::query()->create(['operation_id' => $operation->id, ...$row]);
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
            'receipt_plan' => ['kind' => $operation->kind, 'fence' => $operation->lock_key, 'steps' => $steps === [] ? (object) [] : $steps,
                ...($dynamic ? ['dynamic' => true] : []),
                ...($participants === [] ? [] : ['participants' => $participants]),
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

    /**
     * @param  array<string, array<string,mixed>>  $steps
     * @return list<array{name:string,node_id:int,action:mixed,target:mixed,after:mixed,budget_ms:mixed,resend_ms:mixed,optional:mixed,success:string,spec:array<string,mixed>}>
     */
    public static function stepRows(?int $defaultNode, array $steps): array
    {
        $rows = [];
        $after = [];
        foreach ($steps as $name => $spec) {
            $node = ValidatedData::integer($spec['node'] ?? $defaultNode);
            $rows[] = [
                'name' => $name, 'node_id' => $node,
                'action' => $spec['action'], 'target' => $spec['target'] ?? (string) $node, 'after' => $spec['after'] ?? $after,
                'budget_ms' => $spec['budget_ms'] ?? 180_000, 'resend_ms' => $spec['resend_ms'] ?? 10_000,
                'optional' => $spec['optional'] ?? false,
                'success' => isset($spec['expect']) || isset($spec['receipt_expect']) || ($spec['restore'] ?? $spec['clone'] ?? $spec['create'] ?? null) === 'output'
                    || data_get($spec, 'transfer_preparation.mode') === 'output'
                    || in_array($spec['migrate'] ?? null, ['image', 'checkout', 'stage', 'retention-root', 'pack', 'unpack', 'recheck', 'source-git', 'guest-git',
                        'runtime-source', 'runtime-pack', 'runtime-unpack', 'seed-read', 'seed-inventory'], true)
                    || in_array($spec['transfer'] ?? null, ['layout', 'stage', 'pack', 'unpack'], true) ? 'output' : 'applied',
                'spec' => [...$spec, 'node' => $node],
            ];
            $after = [$name];
        }

        return $rows;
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
