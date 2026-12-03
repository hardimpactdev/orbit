<?php

declare(strict_types=1);

namespace App\Domain\Operations;

use App\Models\Operation;
use Illuminate\Support\Facades\DB;

/** Settles historical Operations that the current registry no longer admits. */
final readonly class RetiredOperationSettlement
{
    public const string Restart = 'conn.environment_restart';

    // These kinds left Orbit at version 1. Unknown names may belong to a newer Gateway.
    private const array HistoricalKinds = [
        'fleet.recipe_pr', 'task_vm.image_refresh', 'task_vm.hub_converge', 'task_vm.resume', 'task_vm.slot_release',
        'tasks.prep', 'tasks.prep_fix', 'tasks.build', 'tasks.review_round', 'tasks.maintenance', 'tasks.package',
        'tasks.script', 'tasks.idle_save', 'tasks.turn',
        'conn.launch', 'conn.launch_inspect', 'conn.launch_dispatch', self::Restart,
    ];

    public function __construct(private OperationStore $store) {}

    public static function retired(Operation $operation): bool
    {
        return OperationVersions::pinned($operation) === 1 && in_array($operation->kind, self::HistoricalKinds, true)
            && ! array_key_exists($operation->kind, OperationKinds::definitions());
    }

    public static function restartRun(Operation $operation): ?string
    {
        $run = $operation->state['swamp_run_id'] ?? null;

        return $operation->kind === self::Restart && is_string($run) && self::retired($operation) ? $run : null;
    }

    /** A bound restart follows its verified native end. Other retired Operations end on cancellation or expiry. */
    public function settle(Operation $operation, ?OperationStatus $runStatus = null): Operation
    {
        return DB::transaction(function () use ($operation, $runStatus): Operation {
            $current = Operation::query()->lockForUpdate()->findOrFail($operation->id);
            if ($current->status->terminal() || ! self::retired($current)) {
                return $current;
            }
            if (($run = self::restartRun($current)) !== null) {
                if ($runStatus?->terminal() && $run === ($operation->state['swamp_run_id'] ?? null)) {
                    $this->store->change($current, ['status' => $runStatus, 'finished_at' => now(), 'lock_key' => null,
                        'current_step' => null, 'failed_step' => null, 'error_code' => in_array($runStatus, [OperationStatus::Failed, OperationStatus::Interrupted], true)
                            ? 'operation.native_failed' : null]);
                }

                return $current;
            }
            if ($current->cancel_requested_at !== null) {
                $this->store->change($current, ['status' => OperationStatus::Cancelled, 'finished_at' => now(), 'error_code' => null,
                    'current_step' => null, 'failed_step' => null, 'lock_key' => null]);

                return $current;
            }
            $deadline = OperationRunBudgets::deadline($current);
            if ($deadline === null || $deadline->isFuture()) {
                return $current;
            }
            $this->store->change($current, ['status' => OperationStatus::Failed, 'finished_at' => now(), 'error_code' => 'operation.timed_out',
                'current_step' => null, 'lock_key' => null, 'result' => [...($current->result ?? []), 'error_code' => 'operation.timed_out']]);

            return $current;
        });
    }

    /** Settles every open Operation of a retired kind that is ready. Returns how many it ended. */
    public function sweep(): int
    {
        $ended = 0;
        $open = [OperationStatus::Queued, OperationStatus::Running, OperationStatus::Waiting];
        foreach (Operation::query()->whereIn('status', $open)->where('operation_version', 1)->whereIn('kind', self::HistoricalKinds)
            ->where(fn ($query) => $query->where('kind', '!=', self::Restart)->orWhereNull('state->swamp_run_id'))->lazyById() as $operation) {
            if ($this->settle($operation)->status->terminal()) {
                $ended++;
            }
        }

        return $ended;
    }
}
