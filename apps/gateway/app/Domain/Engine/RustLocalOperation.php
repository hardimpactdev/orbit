<?php

declare(strict_types=1);

namespace App\Domain\Engine;

use App\Domain\Instances\InstanceCompleteLocalPlan;
use App\Domain\Operations\DirectOperation;
use App\Domain\Operations\OperationRunBudgets;
use App\Domain\Operations\OperationStore;
use App\Models\Operation;
use App\Support\ValidatedData;
use Illuminate\Support\Facades\DB;
use LogicException;
use Throwable;

/** A Rust-owned Operation whose admitted plan has no engine steps. */
final readonly class RustLocalOperation
{
    public const string MetricsExporter = 'metrics.exporter_preference';

    public const array MetricsKinds = ['metrics.exporter_enable', 'metrics.exporter_disable'];

    private const int NudgeGraceMs = 30_000;

    public function __construct(private MachineBus $bus, private OperationStore $store) {}

    /**
     * @param  array<string, mixed>  $input
     * @param  array<string, mixed>  $plan
     */
    public function admit(string $kind, string $targetType, int $targetId, int $nodeId, array $input, ?string $requestId, string $name, array $plan, string $triggeredBy = 'operator', ?string $lockKey = null): Operation
    {
        if (DB::transactionLevel() === 0) {
            throw new LogicException('A local Operation requires an admission transaction.');
        }
        app(DirectOperation::class)->writer($kind);
        $operation = $this->store->create($kind, $targetType, $targetId, $nodeId, $input, $triggeredBy, $requestId, $lockKey, prepareNativeStart: false);
        if (! $operation->wasRecentlyCreated) {
            return $operation;
        }

        $deadline = OperationRunBudgets::deadline($operation);
        if ($deadline === null) {
            throw new LogicException('A local Operation requires an admission deadline.');
        }
        $operation->forceFill(['state' => [...($operation->state ?? []), 'engine' => [
            ...$plan, 'owner' => 'rust', 'local_plan' => $name, 'deadline_ms' => (int) $deadline->getTimestampMs(),
            'budget_seconds' => OperationRunBudgets::seconds($operation), 'start_pending' => true,
        ], 'swamp_run_id' => EngineRun::runIdOf($operation->id)]]);
        if (! self::owns($operation)) {
            throw new LogicException('The local Operation does not match its admitted plan.');
        }
        $operation->save();
        $id = $operation->id;
        DB::afterCommit(fn () => $this->publish($id));

        return $operation;
    }

    public static function owns(Operation $operation): bool
    {
        return self::binding($operation) !== null;
    }

    /** @return array{plan: string, deadline_ms: int, budget_seconds: int, start_pending: bool}|null */
    public static function binding(Operation $operation): ?array
    {
        $engine = $operation->state['engine'] ?? null;
        if (! is_array($engine) || ($engine['owner'] ?? null) !== 'rust' || ! Engine::owns($operation)
            || ! is_int($engine['deadline_ms'] ?? null) || $engine['deadline_ms'] <= 0
            || ! is_int($engine['budget_seconds'] ?? null) || $engine['budget_seconds'] <= 0
            || ! is_bool($engine['start_pending'] ?? null)) {
            return null;
        }

        $plan = $engine['local_plan'] ?? null;
        $valid = match ($plan) {
            self::MetricsExporter => self::ownsMetricsExporter($operation, $engine['observed_preference'] ?? null),
            InstanceCompleteLocalPlan::Name => InstanceCompleteLocalPlan::matches($operation, $engine),
            default => false,
        };

        return $valid ? ['plan' => $plan, 'deadline_ms' => $engine['deadline_ms'],
            'budget_seconds' => $engine['budget_seconds'], 'start_pending' => $engine['start_pending']] : null;
    }

    /** @return array<string, mixed> */
    public static function endedState(Operation $operation): array
    {
        return [...($operation->state ?? []), 'engine' => [...ValidatedData::object($operation->state['engine'] ?? []), 'start_pending' => false]];
    }

    private static function ownsMetricsExporter(Operation $operation, mixed $observed): bool
    {
        $enabled = $operation->kind === 'metrics.exporter_enable';
        $input = $operation->input;

        return in_array($operation->kind, self::MetricsKinds, true)
            && $operation->operation_version === 1 && $operation->parent_operation_id === null
            && $operation->target_type === 'metrics' && $operation->node_id !== null && $operation->target_id === $operation->node_id
            && ($input['exporter_node_id'] ?? null) === $operation->node_id && ($input['enabled'] ?? null) === $enabled
            && array_key_exists('metrics_address', $input) && $input['metrics_address'] === null
            && array_key_exists('runtime', $input) && $input['runtime'] === null
            && array_key_exists('service', $input) && $input['service'] === null
            && $observed === ($enabled ? 'enabled' : 'disabled');
    }

    public function recover(Operation $operation): void
    {
        $binding = self::binding($operation);
        if ($operation->status->terminal() || $binding === null || ! $binding['start_pending']) {
            return;
        }
        $now = Engine::nowMs();
        if ($operation->cancel_requested_at !== null || $now >= $binding['deadline_ms']
            || ($binding['plan'] === InstanceCompleteLocalPlan::Name && $operation->started_at !== null)) {
            $this->wake($operation);
        } elseif ($operation->created_at !== null && $now - $operation->created_at->getTimestampMs() >= self::NudgeGraceMs) {
            $this->publish($operation->id);
        }
    }

    public function wake(Operation $operation): void
    {
        try {
            $this->bus->nudge($operation->id, 'nudge-'.intdiv(Engine::nowMs(), 60_000));
        } catch (Throwable $exception) {
            report($exception);
        }
    }

    private function publish(int $operation): void
    {
        try {
            $this->bus->publishStart($operation);
        } catch (Throwable $exception) {
            report($exception);
        }
    }
}
