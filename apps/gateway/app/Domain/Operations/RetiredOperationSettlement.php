<?php

declare(strict_types=1);

namespace App\Domain\Operations;

use App\Actions\Operations\ExpireOperationAction;
use App\Domain\Engine\Engine;
use App\Infrastructure\Engine\RustReceiptPlan;
use App\Infrastructure\Swamp\SwampScheduleWorkflows;
use App\Models\Operation;
use App\Models\OperationEngineStep;
use Carbon\CarbonImmutable;
use Illuminate\Support\Facades\DB;
use Illuminate\Support\Facades\Log;
use Throwable;

/** Settles historical Operations that the current registry no longer admits. */
final readonly class RetiredOperationSettlement
{
    public const string Restart = 'conn.environment_restart';

    public const string RestartWorkflow = 'operation-conn-environment-restart';

    public const array PrivateLaunchKinds = ['conn.launch', 'conn.launch_inspect', 'conn.launch_dispatch'];

    // These kinds left Orbit at version 1. Unknown names may belong to a newer Gateway.
    private const array HistoricalKinds = [
        'fleet.recipe_pr', 'task_vm.image_refresh', 'task_vm.hub_converge', 'task_vm.resume', 'task_vm.slot_release',
        'tasks.prep', 'tasks.prep_fix', 'tasks.build', 'tasks.review_round', 'tasks.maintenance', 'tasks.package',
        'tasks.script', 'tasks.idle_save', 'tasks.turn',
        ...self::PrivateLaunchKinds, self::Restart,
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

        return $operation->kind === self::Restart && is_string($run) && ! Engine::owns($operation) && self::retired($operation) ? $run : null;
    }

    /** A running start may have reached Swamp before its binding was recorded. */
    public static function awaitsRestartStart(Operation $operation): bool
    {
        return $operation->kind === self::Restart && self::retired($operation) && ! isset($operation->state['swamp_run_id'])
            && data_get($operation->state, 'native_timeout.no_run_verified_at') === null
            && ($operation->error_code === 'swamp.start_uncertain' || (isset($operation->state['swamp_start'])
                && ($operation->status === OperationStatus::Running || ExpireOperationAction::needsTerminalReceipt($operation))));
    }

    /** The caller supplies native status only after verifying the bound history, or absence after verifying the start key. */
    public function settle(Operation $operation, ?OperationStatus $runStatus = null, bool $verifiedAbsent = false): Operation
    {
        return DB::transaction(function () use ($operation, $runStatus, $verifiedAbsent): Operation {
            $current = Operation::query()->lockForUpdate()->findOrFail($operation->id);
            if ($current->status->terminal() || ! self::retired($current)) {
                return $current;
            }
            if (($run = self::restartRun($current)) !== null) {
                if ($runStatus?->terminal() && $run === ($operation->state['swamp_run_id'] ?? null)) {
                    $this->finish($current, $runStatus);
                }

                return $current;
            }
            if (self::awaitsRestartStart($current) && ! $verifiedAbsent) {
                return $current;
            }

            $engineRestart = $current->kind === self::Restart && Engine::owns($current);
            $engine = $engineRestart ? ($current->state['engine'] ?? []) : [];
            $finished = data_get($engine, 'finished_ms');
            $outcome = data_get($engine, 'receipt_outcome.status');
            if (is_int($finished) && is_string($outcome) && ($status = OperationStatus::tryFrom($outcome))?->terminal()) {
                $error = data_get($engine, 'receipt_outcome.timed_out') === true ? 'operation.timed_out' : null;
                $result = data_get($engine, 'restart_result');
                $this->finish($current, $status, $error, CarbonImmutable::createFromTimestampMs($finished), is_array($result) ? $result : []);

                return $current;
            }

            $deadlineMs = data_get($engine, 'deadline_ms');
            $deadline = is_int($deadlineMs) ? CarbonImmutable::createFromTimestampMs($deadlineMs) : OperationRunBudgets::deadline($current);
            if ($current->cancel_requested_at === null && ($deadline === null || $deadline->isFuture())) {
                return $current;
            }
            if ($engineRestart && $this->orderCanStillRun($current)) {
                return $current;
            }
            if ($current->cancel_requested_at !== null) {
                $this->finish($current, OperationStatus::Cancelled);
            } else {
                $this->finish($current, OperationStatus::Failed, 'operation.timed_out');
            }

            return $current;
        });
    }

    /** The last signed order may start at its expiry and run for the step budget. */
    private function orderCanStillRun(Operation $operation): bool
    {
        $publication = data_get($operation->state, 'engine.receipt_publication.expires_ms');
        $sent = OperationEngineStep::query()->where('operation_id', $operation->id)->where('status', 'sent')
            ->whereNotNull('first_order_expires_ms')->get();

        return $sent->contains(static fn (OperationEngineStep $step): bool => now()->getTimestampMs() < max($step->first_order_expires_ms, is_int($publication) ? $publication : 0) + $step->budget_ms);
    }

    /** @param array<array-key, mixed> $result */
    private function finish(Operation $operation, OperationStatus $status, ?string $error = null, ?CarbonImmutable $at = null, array $result = []): void
    {
        $error ??= in_array($status, [OperationStatus::Failed, OperationStatus::Interrupted], true) ? 'operation.native_failed' : null;
        if ($error === 'operation.timed_out') {
            $result['error_code'] = $error;
        }
        $this->store->change($operation, ['status' => $status, 'finished_at' => $at ?? now(), 'error_code' => $error,
            'current_step' => null, 'failed_step' => null, 'lock_key' => null,
            ...($result === [] ? [] : ['result' => [...($operation->result ?? []), ...$result]])]);
    }

    /** A dispatch owns the copy. Its parent can also outlive a dispatch whose cleanup never ran. */
    public static function removeDispatchCopyAfterCommit(Operation $operation): void
    {
        if (! self::retired($operation)) {
            return;
        }
        $dispatch = $operation;
        if ($operation->kind === 'conn.launch') {
            $id = $operation->state['launch_dispatch_operation_id'] ?? null;
            if (! is_int($id) || ($operation->state['launch_dispatch_copy_removed'] ?? null) === $id) {
                return;
            }
            $dispatch = Operation::query()->where('kind', 'conn.launch_dispatch')->where('operation_version', 1)
                ->where('node_id', $operation->node_id)->where('input->launch_operation_id', $operation->id)
                ->whereIn('status', OperationStatus::terminalValues())->find($id);
        }
        if ($dispatch === null || $dispatch->kind !== 'conn.launch_dispatch' || RustReceiptPlan::owns($dispatch)) {
            return;
        }
        DB::afterCommit(static function () use ($dispatch): void {
            try {
                app(SwampScheduleWorkflows::class)->deleteSecret('orbit-control-inputs', 'conn-launch-dispatch-'.$dispatch->id);
            } catch (Throwable $exception) {
                Log::warning('The retired Conn dispatch execution copy could not be deleted.', ['operation_id' => $dispatch->id, 'exception_type' => $exception::class]);
            }
        });
    }

    /** Settles every open Operation of a retired kind that is ready. Returns how many it ended. */
    public function sweep(): int
    {
        $ended = 0;
        $open = [OperationStatus::Queued, OperationStatus::Running, OperationStatus::Waiting];
        foreach (Operation::query()->whereIn('status', $open)->where('operation_version', 1)->whereIn('kind', self::HistoricalKinds)
            ->where('kind', '!=', self::Restart)->lazyById() as $operation) {
            if ($this->settle($operation)->status->terminal()) {
                $ended++;
            }
        }

        return $ended;
    }
}
