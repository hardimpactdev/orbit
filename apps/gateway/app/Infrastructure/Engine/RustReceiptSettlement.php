<?php

declare(strict_types=1);

namespace App\Infrastructure\Engine;

use App\Domain\Engine\EngineRun;
use App\Domain\Executor\ExecutorOrderSigner;
use App\Domain\Operations\DirectOperation;
use App\Domain\Tools\AptRepositoryProjection;
use App\Domain\Tools\ReleaseToolProjection;
use App\Infrastructure\Executor\ExecutorJournalLookup;
use App\Models\Operation;
use App\Models\OperationEngineStep;
use Illuminate\Support\Facades\DB;
use RuntimeException;

/** Projects the saved worker result before the durable delivery is acknowledged. */
final readonly class RustReceiptSettlement
{
    public function __construct(private DirectOperation $direct) {}

    public function observeJournal(Operation $operation): void
    {
        $engine = $operation->state['engine'];
        $publication = $engine['receipt_publication'] ?? null;
        $now = now()->getTimestampMs();
        if (! is_array($publication) || isset($engine['finished_ms'])
            || $now < $publication['expires_ms']
            || ($now < $engine['deadline_ms'] && $operation->cancel_requested_at === null)) {
            return;
        }
        $step = OperationEngineStep::query()->where('operation_id', $operation->id)
            ->where('name', $publication['step'])->where('status', 'sent')->first();
        if ($step === null || $step->first_order_expires_ms === null) {
            return;
        }
        try {
            $result = app(ExecutorJournalLookup::class)->find($operation, $step->action,
                $publication['expires_ms'] - ExecutorOrderSigner::ExpiresAfterMs, $step->first_sent_ms,
                identity: $operation->id.':'.$step->name, target: $step->target);
        } catch (RuntimeException) {
            return;
        }
        if ($result === ExecutorJournalLookup::Open) {
            return;
        }
        DB::transaction(static function () use ($operation, $publication, $result): void {
            $current = Operation::query()->lockForUpdate()->findOrFail($operation->id);
            $state = $current->state;
            if (($state['engine']['receipt_publication'] ?? null) !== $publication || isset($state['engine']['finished_ms'])) {
                return;
            }
            $state['engine']['receipt_journal'] = ['publication' => $publication, 'result' => $result];
            $current->forceFill(['state' => $state])->save();
        });
    }

    public function apply(int $id): void
    {
        DB::transaction(function () use ($id): void {
            $operation = Operation::query()->lockForUpdate()->findOrFail($id);
            if ($operation->status->terminal() || ! RustReceiptPlan::owns($operation)) {
                return;
            }
            $engine = $operation->state['engine'];
            $outcome = $engine['receipt_outcome'] ?? null;
            if ($outcome === null) {
                return;
            }
            $status = $outcome['status'];
            if (! in_array($status, ['succeeded', 'failed', 'cancelled'], true)
                || ! is_int($engine['started_ms'] ?? null) || ! is_int($engine['finished_ms'] ?? null)) {
                throw new RuntimeException('engine.receipt_outcome_invalid');
            }
            $projection = $this->direct->projection($operation);
            $succeeded = $status === 'succeeded';
            $step = $outcome['failed_step'];
            $code = $succeeded ? null : match ($operation->kind) {
                'tool.apt_repository_add' => $step === 'refresh-index' ? 'tool.repository_unavailable' : 'tool.repository_failed',
                'tool.apt_repository_remove' => 'tool.repository_remove_failed',
                'tool.release' => match ($step) {
                    'check-link' => 'tool.release_destination_unmanaged',
                    'check-binary' => 'tool.release_layout_mismatch',
                    'publish-link', 'verify-link' => 'tool.release_link_failed',
                    default => 'tool.release_failed',
                },
                'cluster.router_set' => 'cluster.router_prepare_failed',
            };
            $data = [...(new EngineRun($id, [], $engine['started_ms'], $engine['finished_ms']))->times(),
                'status' => $status, 'error_code' => $code];
            if ($projection instanceof AptRepositoryProjection) {
                if ($status === 'cancelled' || $outcome['timed_out']) {
                    $ended = $this->direct->project($operation, [...$data, 'error_code' => $outcome['timed_out'] ? 'operation.timed_out' : ($outcome['published'] ? $code : null)], []);
                    if (! $outcome['published']) {
                        $projection->neverRan($ended);
                    } else {
                        $projection->timedOut($ended);
                    }

                    return;
                }
                $data['result'] = ['succeeded' => $succeeded, 'cleanup_complete' => true, 'repositories' => [[
                    'name' => $operation->input['name'], 'status' => $succeeded
                        ? ($operation->kind === 'tool.apt_repository_remove' ? 'removed' : 'ready') : 'failed',
                    'error_code' => $code,
                ]]];
            } elseif ($projection instanceof ReleaseToolProjection) {
                if ($outcome['timed_out']) {
                    $ended = $this->direct->project($operation, [...$data, 'error_code' => 'operation.timed_out'], ['error_code' => 'operation.timed_out']);
                    $projection->refused($ended);

                    return;
                }
                $data['result'] = ['outcome' => $succeeded ? 'installed' : 'failed',
                    'installed_version' => $succeeded ? $operation->input['desired_version'] : null, 'error_code' => $code];
            } elseif ($outcome['timed_out']) {
                $data['error_code'] = 'operation.timed_out';
            } elseif (! $succeeded) {
                $data['failure'] = ['failed_step' => 'Prepare the Router', 'stderr_recorded' => false];
            }
            $projection->apply($operation, $data);
        });
    }
}
