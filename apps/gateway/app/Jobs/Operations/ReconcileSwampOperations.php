<?php

declare(strict_types=1);

namespace App\Jobs\Operations;

use App\Actions\Operations\ExpireOperationAction;
use App\Domain\Engine\Engine;
use App\Domain\Engine\RustLocalOperation;
use App\Domain\Gateway\GatewayQueue;
use App\Domain\InstanceMigration\InstanceMigrateProjection;
use App\Domain\Instances\RustInstanceAdmission;
use App\Domain\Operations\DirectOperation;
use App\Domain\Operations\NativeRunCancellation;
use App\Domain\Operations\OperationReconcileHealth;
use App\Domain\Operations\OperationRecordCoordinator;
use App\Domain\Operations\OperationRunBudgets;
use App\Domain\Operations\OperationStatus;
use App\Domain\Operations\RetiredOperationSettlement;
use App\Domain\Operations\RoutePublicationHolds;
use App\Domain\Projects\ProjectRustSettlement;
use App\Domain\Proof\ProofRunWatch;
use App\Domain\Proof\ProofWarmPool;
use App\Domain\Tasks\TaskEnd;
use App\Domain\Tasks\TaskRustPublish;
use App\Infrastructure\Engine\RustReceiptPlan;
use App\Infrastructure\Swamp\SwampCommandStep;
use App\Infrastructure\Swamp\SwampDispatch;
use App\Infrastructure\Swamp\SwampTerminalOutputUnavailable;
use App\Infrastructure\Swamp\SwampTerminalReadUnavailable;
use App\Models\Operation;
use Carbon\CarbonImmutable;
use Closure;
use Illuminate\Contracts\Queue\ShouldBeUnique;
use Illuminate\Contracts\Queue\ShouldQueue;
use Illuminate\Database\Eloquent\Builder;
use Illuminate\Foundation\Queue\Queueable;
use Illuminate\Support\Facades\Log;
use Throwable;

/**
 * The one place that settles an Operation with its Swamp run. Every pass reads each open Operation against Swamp and projects
 * the ones whose run ended. It also expires an Operation at its budget, finds a run whose start confirmation was lost,
 * forwards a recorded cancel, and frees the target of a run that nothing proves ended. A failed read changes nothing; the
 * next pass reads again. The scheduler runs it every minute, and the event observer asks for a pass when a run ends. A root run's end also queues the prompt projection of its Operation
 * ({@see ProjectEndedNativeRun}), which runs this same settlement for that Operation at once.
 */
final class ReconcileSwampOperations implements ShouldBeUnique, ShouldQueue
{
    use Queueable;

    public int $tries = 1;

    public int $timeout = 240;

    public int $uniqueFor = 300;

    /** Forwarding cancels stops after this many seconds, so a slow Swamp cannot starve the reads of the pass. */
    private const int CancelSeconds = 150;

    public function __construct()
    {
        $this->onConnection(GatewayQueue::Connection)->onQueue(GatewayQueue::Operations->value);
    }

    public function handle(SwampCommandStep $step, ExpireOperationAction $expire): void
    {
        $started = hrtime(true);
        $health = new OperationReconcileHealth;
        $operations = $this->pass($step, $expire, $health);
        $health->record($started, $operations);
    }

    private function pass(SwampCommandStep $step, ExpireOperationAction $expire, OperationReconcileHealth $health): int
    {
        $kinds = array_keys(app(DirectOperation::class)->definitions());
        if ($kinds === []) {
            return 0;
        }
        $operations = 0;
        $started = microtime(true);
        $cancellation = app(NativeRunCancellation::class);
        OperationRunBudgets::duringTick(function () use ($kinds, $step, $expire, $cancellation, $started, $health, &$operations): void {
            $forward = [];
            foreach (self::open([...$kinds, RetiredOperationSettlement::Restart])->lazyById() as $operation) {
                $operations++;
                if (RustLocalOperation::owns($operation)) {
                    app(RustLocalOperation::class)->recover($operation);

                    continue;
                }
                $operation = $this->settle($operation, $step, $expire, $health);
                if ($cancellation->awaitsForwarding($operation)) {
                    $forward[] = $operation;
                }
            }
            // Reads first: a cancel can wait for Swamp's reply for half a minute.
            foreach ($forward as $operation) {
                if (microtime(true) - $started > self::CancelSeconds) {
                    break;
                }
                try {
                    $cancellation->forward($operation);
                } catch (Throwable $exception) {
                    $this->warn($operation, $exception);
                }
            }
        });
        $expire->releaseStaleHolds();
        // Retired Operations without a live restart run end on a cancel request or at their budget.
        try {
            app(RetiredOperationSettlement::class)->sweep();
        } catch (Throwable $exception) {
            Log::warning('The Operations of retired kinds could not be settled; the next pass tries again.', ['exception_type' => $exception::class]);
        }
        // A proof.run has no Swamp run, so no budget of its own: this ends one whose request stopped, and closes one whose runs have ended.
        try {
            app(ProofRunWatch::class)->sweep();
        } catch (Throwable $exception) {
            Log::warning('The proof runs could not be watched; the next pass tries again.', ['exception_type' => $exception::class]);
        }
        // A task copy's cancel has no run either: this ends one whose destroy a worker without its follow-up recorded.
        try {
            app(TaskEnd::class)->sweep();
        } catch (Throwable $exception) {
            Log::warning('The task copy cancels could not be settled; the next pass tries again.', ['exception_type' => $exception::class]);
        }
        // After a warm copy is taken or dropped, and after a seed refresh, the pool replaces and refills its warm copies.
        try {
            app(ProofWarmPool::class)->keep();
        } catch (Throwable $exception) {
            Log::warning('The warm proof copies could not be kept; the next pass tries again.', ['exception_type' => $exception::class]);
        }
        app(RoutePublicationHolds::class)->sweep();

        foreach (app()->tagged(OperationRecordCoordinator::class) as $coordinator) {
            try {
                $coordinator->sweep();
            } catch (Throwable $exception) {
                Log::warning('A record coordinator could not advance its Operations.', ['exception_type' => $exception::class]);
            }
        }

        return $operations;
    }

    /**
     * The prompt settlement of one Operation whose run ended ({@see ProjectEndedNativeRun}): the same read and projection as a pass,
     * for this Operation only, then its recorded cancel if one waits. An Operation that a pass would not read is left alone.
     */
    public function settleOne(int $operationId, SwampCommandStep $step, ExpireOperationAction $expire): void
    {
        $kinds = array_keys(app(DirectOperation::class)->definitions());
        $operation = $kinds === [] ? null : self::open([...$kinds, RetiredOperationSettlement::Restart], includeReleasedTimeouts: true)->whereKey($operationId)->first();
        if (! $operation instanceof Operation || RustLocalOperation::owns($operation)) {
            return;
        }
        OperationRunBudgets::duringTick(function () use ($operation, $step, $expire): void {
            $operation = $this->settle($operation, $step, $expire, new OperationReconcileHealth);
            $cancellation = app(NativeRunCancellation::class);
            if ($cancellation->awaitsForwarding($operation)) {
                try {
                    $cancellation->forward($operation);
                } catch (Throwable $exception) {
                    $this->warn($operation, $exception);
                }
            }
        });
    }

    /**
     * One Operation of a pass: reads it against its run and projects its end. A failure is logged and changes nothing; the next
     * pass reads again. Only the row lock and terminal checks of the projection decide that an end is projected once.
     */
    private function settle(Operation $operation, SwampCommandStep $step, ExpireOperationAction $expire, OperationReconcileHealth $health): Operation
    {
        $completedAt = null;
        $settled = true;
        $onTerminal = static function (CarbonImmutable $at) use (&$completedAt): void {
            $completedAt = $at;
        };
        try {
            if (RetiredOperationSettlement::awaitsRestartStart($operation)) {
                $step->recoverUnbound($operation);
                $operation->refresh();
            }
            if (($run = RetiredOperationSettlement::restartRun($operation)) !== null
                && (! $operation->status->terminal() || ExpireOperationAction::needsTerminalReceipt($operation))) {
                if ($operation->cancel_requested_at !== null || OperationRunBudgets::deadline($operation)?->isPast()) {
                    app(NativeRunCancellation::class)->request($operation, reconcile: false);
                }
                $history = $step->boundHistory($operation, $run, RetiredOperationSettlement::RestartWorkflow);
                $status = is_string($history['status'] ?? null) ? OperationStatus::tryFrom($history['status']) : null;

                if ($status?->terminal() && ExpireOperationAction::needsTerminalReceipt($operation)) {
                    return $expire->settle($operation, $run, $status->value);
                }

                return app(RetiredOperationSettlement::class)->settle($operation, $status);
            }
            if ($operation->kind === RetiredOperationSettlement::Restart && RetiredOperationSettlement::retired($operation)) {
                return app(RetiredOperationSettlement::class)->settle($operation);
            }
            if (app(DirectOperation::class)->definition($operation) === null) {
                return $operation;
            }
            if (InstanceMigrateProjection::unsettled($operation)) {
                app(InstanceMigrateProjection::class)->rememberSettlementLimit($operation);
            }
            $operation = $this->reconcile($operation, $step, $expire, $onTerminal);
        } catch (Throwable $exception) {
            $settled = false;
            $this->warn($operation, $exception);
        } finally {
            if ($operation->kind === 'instance.migrate' && InstanceMigrateProjection::unsettled($operation->refresh())) {
                app(InstanceMigrateProjection::class)->rememberSettlementLimit($operation);
                app(InstanceMigrateProjection::class)->endUnavailable($operation);
            }
            if ($completedAt !== null) {
                $health->observe($operation, $completedAt, $settled);
            }
        }

        return $operation;
    }

    /** Remote text can contain inputs: log identity and type only. */
    private function warn(Operation $operation, Throwable $exception): void
    {
        Log::warning('The Operation could not be reconciled with its Swamp run; the next pass tries again.',
            ['operation_id' => $operation->id, 'exception_type' => $exception::class]);
    }

    /**
     * Unfinished Operations, those the Gateway timed out while Swamp has not proven their run ended (also when their signed-order fence
     * ended them interrupted), timed-out ones whose start Swamp has not yet bound or verified never ran, and timed-out ones with a
     * cancel request Swamp has not confirmed. While a version drains, read released native timeouts as well:
     * a parent can still own work on a closed child version after its own target hold expires.
     *
     * @param  list<string>|null  $kinds
     * @return Builder<Operation>
     */
    public static function open(?array $kinds = null, bool $includeReleasedTimeouts = false): Builder
    {
        return Operation::query()->when($kinds !== null, fn ($query) => $query->whereIn('kind', $kinds ?? []))->where(fn ($query) => $query
            ->whereIn('status', [OperationStatus::Queued, OperationStatus::Running, OperationStatus::Waiting])
            ->orWhere(fn ($query) => $query->where('status', OperationStatus::Failed)->where('error_code', 'operation.timed_out')->whereNotNull('lock_key'))
            ->orWhere(fn ($query) => $query->when(! $includeReleasedTimeouts, fn ($query) => $query->where(fn ($query) => $query
                ->where('kind', 'instance.migrate')->orWhereExists(fn ($closed) => $closed->selectRaw('1')
                ->from('deprecated_operation_versions')->whereNull('eligible_at'))))
                ->whereNotNull('state->native_timeout')->where('status', OperationStatus::Failed)
                ->where('error_code', 'operation.timed_out')->whereNull('state->native_timeout->no_run_verified_at')
                ->where(fn ($query) => $query->whereNull('state->native_timeout->native_terminal_status')
                    ->orWhere('state->native_timeout->native_terminal_status', 'unproven')))
            // Expired before Swamp bound its start to a run: releasing the target hold proves nothing, so the start-key lookup goes on until
            // Swamp answers whether that start became a run (SwampCommandStep::recoverUnbound).
            ->orWhere(fn ($query) => $query->where('status', OperationStatus::Failed)->where('error_code', 'operation.timed_out')
                ->whereNotNull('state->native_timeout')->whereNotNull('state->swamp_start')->whereNull('state->swamp_run_id')
                ->whereNull('state->native_timeout->no_run_verified_at')
                ->where(fn ($query) => $query->whereNull('state->native_timeout->native_terminal_status')
                    ->orWhere('state->native_timeout->native_terminal_status', 'unproven')))
            // Expired under a signed-order fence: only its native end is recorded (ExecutorFence::awaitsRunEnd), and the lock stays.
            ->orWhere(fn ($query) => $query->where('status', OperationStatus::Interrupted)->where('error_code', 'executor.result_unknown')
                ->whereNotNull('lock_key')->whereNotNull('state->native_timeout')->whereNull('state->native_timeout->no_run_verified_at')
                ->where(fn ($query) => $query->whereNull('state->native_timeout->native_terminal_status')
                    ->orWhere('state->native_timeout->native_terminal_status', 'unproven')))
            ->orWhere(fn ($query) => $query->where('status', OperationStatus::Failed)->where('error_code', 'operation.timed_out')
                ->where('state->native_cancel_requested_at', '>', now()->subMinutes(NativeRunCancellation::ForwardMinutes)->toISOString())
                ->whereNull('state->native_cancel_confirmed_at')->whereNull('state->native_timeout->native_terminal_status')));
    }

    /** @param Closure(CarbonImmutable):void $onTerminal */
    private function reconcile(Operation $operation, SwampCommandStep $step, ExpireOperationAction $expire, Closure $onTerminal): Operation
    {
        $direct = app(DirectOperation::class);
        $definition = $direct->definition($operation);
        $alternates = $definition['alternate_results'] ?? [];
        $selector = $alternates[$direct->workflowFor($operation) ?? ''] ?? $definition['terminal_result'] ?? null;
        if ($selector === null || ! $direct->usesNativeTerminal($operation)) {
            return $expire->execute($operation);
        }
        if (RustReceiptPlan::nativeMemberPending($operation)) {
            app(Engine::class)->nudgeIfStalled($operation);

            return $operation->refresh();
        }
        // An engine Operation has no Swamp run to read (ADR 0271): the engine ends it. Here its run budget is enforced, and an
        // Operation whose start or order was lost before its publish gets a nudge.
        if (Engine::owns($operation)) {
            if (ExpireOperationAction::awaitsSettlement($operation) && RustInstanceAdmission::completeUnclaimed($operation)) {
                $expire->releaseUnclaimedComplete($operation->id);

                return $operation->refresh();
            }
            $deadline = OperationRunBudgets::deadline($operation);
            $expired = $deadline !== null && ! $deadline->isFuture();
            $this->expireAtDeadline($operation, $expired, $expire);
            if (! $expired || Engine::requiresReceipt($operation) || ProjectRustSettlement::hasCompletedProvider($operation)) {
                app(Engine::class)->nudgeIfStalled($operation);
            }

            return $operation->refresh();
        }
        if (! isset($operation->state['swamp_run_id'])) {
            $operation = $expire->execute($operation)->refresh();
            // The handoff can commit before its start job is queued. Only a queued start with no submission can be retried.
            if ($operation->status === OperationStatus::Queued && $operation->started_at === null && TaskRustPublish::stockStartKey($operation) !== null) {
                app(SwampDispatch::class)->retry($operation);
            }
            if ($operation->error_code === 'swamp.start_uncertain' || ExpireOperationAction::needsTerminalReceipt($operation) || InstanceMigrateProjection::unsettled($operation)) {
                $step->recoverUnbound($operation);
                $operation->refresh();
            }
        }
        $run = $operation->state['swamp_run_id'] ?? null;
        if (is_string($run)) {
            if ($operation->cancel_requested_at !== null) {
                app(NativeRunCancellation::class)->request($operation);
            }
            $this->project($operation, $run, $selector, $step, $expire, $onTerminal);
            $operation->refresh();
        }

        return $operation;
    }

    /**
     * @param  Closure(CarbonImmutable):void  $onTerminal
     * @param  array{job:string,step:string,captures?:array<string,array{job:string,step:string,field?:string}>,native?:true,data?:string}  $selector
     */
    private function project(Operation $operation, string $run, array $selector, SwampCommandStep $step, ExpireOperationAction $expire, Closure $onTerminal): void
    {
        $deadline = OperationRunBudgets::deadline($operation);
        $atDeadline = $deadline !== null && ! $deadline->isFuture();
        try {
            $step->projectTerminal($operation, ['id' => $run], $selector, $atDeadline, $onTerminal);
        } catch (SwampTerminalOutputUnavailable $exception) {
            app(InstanceMigrateProjection::class)->missingOutput($operation, $exception->run);
        } catch (SwampTerminalReadUnavailable) {
            // The run has not ended in the history yet, or serve did not answer: the next pass reads again.
            $this->expireAtDeadline($operation, $atDeadline, $expire);
        } catch (Throwable $exception) {
            $this->expireAtDeadline($operation, $atDeadline, $expire);
            throw $exception;
        }
    }

    /** A run that cannot be read at its budget must not hold its Operation open. */
    private function expireAtDeadline(Operation $operation, bool $atDeadline, ExpireOperationAction $expire): void
    {
        if ($atDeadline) {
            $expire->execute($operation->refresh());
        }
    }
}
