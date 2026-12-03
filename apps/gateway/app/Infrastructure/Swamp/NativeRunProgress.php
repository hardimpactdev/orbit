<?php

declare(strict_types=1);

namespace App\Infrastructure\Swamp;

use App\Domain\Engine\RustLocalOperation;
use App\Domain\Instances\ClonePublication;
use App\Domain\Operations\NativeRunCancellation;
use App\Domain\Operations\OperationStore;
use App\Jobs\Operations\ReconcileSwampOperations;
use App\Models\Operation;
use Illuminate\Support\Facades\DB;

/** Projects live native events and reconciles the bound root steps from verified terminal history. */
final readonly class NativeRunProgress
{
    /** @param array<string,mixed> $event */
    public function apply(int $operationId, string $runId, array $event): void
    {
        if (! in_array($event['kind'] ?? null, ['step_started', 'step_completed', 'step_failed', 'step_skipped'], true)
            || ! is_string($event['stepId'] ?? null) || ! is_string($event['jobId'] ?? null) || ! is_int($event['seq'] ?? null)
            || (isset($event['forEachIndex']) && (! is_int($event['forEachIndex']) || $event['forEachIndex'] < 0))) {
            return;
        }
        DB::transaction(function () use ($operationId, $runId, $event): void {
            $operation = Operation::query()->lockForUpdate()->find($operationId);
            if ($operation === null || $operation->status->terminal() || RustLocalOperation::owns($operation)
                || ($operation->state['swamp_run_id'] ?? null) !== $runId) {
                return;
            }
            $state = $operation->state ?? [];
            $stored = $state['native_progress'] ?? null;
            $progress = is_array($stored) && ($stored['run'] ?? null) === $runId ? $stored : [];
            if ($event['seq'] <= (is_int($progress['seq'] ?? null) ? $progress['seq'] : 0)) {
                return;
            }
            $active = $this->active($progress['active'] ?? null);
            $parent = is_string($event['parentRunId'] ?? null) ? $event['parentRunId'] : $runId;
            $index = is_int($event['forEachIndex'] ?? null) ? (string) $event['forEachIndex'] : '';
            $key = $this->key($parent, $event['jobId'], $event['stepId'], $index);
            // The end of a forEach item comes without the `forEachIndex` its start carried: it ends the one started item of that step.
            if (in_array($event['kind'], ['step_completed', 'step_failed'], true) && $index === '' && ! isset($active[$key])) {
                $started = array_keys(array_filter($active, static fn (array $row): bool => ($row['parent'] ?? null) === $parent
                    && ($row['job'] ?? null) === $event['jobId'] && $row['step'] === $event['stepId'] && ($row['index'] ?? '') !== ''));
                if (count($started) === 1) {
                    $key = $started[0];
                    $index = $active[$key]['index'] ?? '';
                }
            }
            $steps = is_array($progress['steps'] ?? null) ? $progress['steps'] : [];
            $prior = is_array($steps[$key] ?? null) ? $steps[$key] : [];
            if ($event['kind'] === 'step_started' && ($prior['from_history'] ?? false) === true) {
                return;
            }
            if ($event['kind'] === 'step_started') {
                $started = $event['startedAt'] ?? null;
                $started = is_string($started) && NativeRunTimestamp::parse($started) !== null ? $started : null;
                $active[$key] = ['step' => mb_strcut($event['stepId'], 0, 255), 'started_at' => $started, 'observed_at' => now()->toISOString(),
                    'parent' => $parent, 'job' => $event['jobId'], 'index' => $index];
            } else {
                unset($active[$key]);
            }
            // A clone's publication never fails its create, so its failure names no failed step of the create, now or at its end.
            if ($event['kind'] === 'step_failed' && ($event['allowedFailure'] ?? false) !== true && ! isset($state['native_failure'])
                && ! ClonePublication::ownsStep($operation, $event)) {
                $state['native_failure'] = app(NativeStepFailure::class)->fromRun(['status' => 'failed', 'jobs' => [['steps' => [[
                    'name' => $event['stepId'], 'status' => 'failed', 'error' => $event['error'] ?? null,
                ]]]]], $operation);
            }
            $finished = $event['completedAt'] ?? null;
            $steps[$key] = ($prior['from_history'] ?? false) === true ? $prior : ['name' => mb_strcut($event['stepId'], 0, 240).($index === '' ? '' : '-'.$index), 'job' => mb_strcut($event['jobId'], 0, 255),
                'status' => match ($event['kind']) {
                    'step_started' => 'running', 'step_completed' => 'succeeded', 'step_failed' => 'failed', default => 'skipped',
                },
                'started_at' => $active[$key]['started_at'] ?? $prior['started_at'] ?? null,
                'finished_at' => $event['kind'] === 'step_started' ? null
                    : (is_string($finished) && NativeRunTimestamp::parse($finished) !== null ? $finished : null)];
            $state['native_progress'] = ['run' => $runId, 'seq' => $event['seq'], 'active' => $active, 'steps' => $steps];
            $current = $active === [] ? null : end($active);
            $failure = $state['native_failure'] ?? null;
            app(OperationStore::class)->change($operation, [
                'state' => $state, 'current_step' => $current['step'] ?? null,
                'failed_step' => is_array($failure) && is_string($failure['failed_step'] ?? null) ? $failure['failed_step'] : null,
            ]);
            // A clone's create that published its address frees its Route Nodes now, not at its end, with the Route active in this
            // transaction (docs/reference/routes.md#coordinate-publication).
            if ($event['kind'] === 'step_completed' && $parent === $runId && $event['jobId'] === 'publication' && $event['stepId'] === 'clone-route') {
                app(ClonePublication::class)->published($operation);
            }
            // A cancel that waited for the database copy goes to Swamp now, not at the next minute pass.
            if ($operation->cancel_requested_at !== null && NativeRunCancellation::endsCopy($operation, $event)) {
                ReconcileSwampOperations::dispatch()->afterCommit();
            }
        });
    }

    /** @param array<string,mixed> $run The verified terminal history of the bound native root. */
    public function recordTerminalHistory(int $operationId, string $runId, array $run): void
    {
        $recorded = [];
        foreach (is_array($run['jobs'] ?? null) ? $run['jobs'] : [] as $job) {
            if (! is_array($job) || ! is_string($job['name'] ?? null) || ! is_array($job['steps'] ?? null)) {
                continue;
            }
            foreach ($job['steps'] as $step) {
                if (! is_array($step) || ! is_string($step['name'] ?? null)
                    || ! in_array($step['status'] ?? null, ['succeeded', 'failed', 'skipped', 'cancelled', 'interrupted'], true)) {
                    continue;
                }
                $recorded[$this->key($runId, $job['name'], $step['name'])] = [
                    'name' => mb_strcut($step['name'], 0, 240), 'job' => mb_strcut($job['name'], 0, 255),
                    'status' => $step['status'], 'started_at' => $this->timestamp($step['startedAt'] ?? null),
                    'finished_at' => $this->timestamp($step['completedAt'] ?? null), 'from_history' => true,
                ];
            }
        }
        if ($recorded === []) {
            return;
        }

        DB::transaction(function () use ($operationId, $runId, $recorded): void {
            $operation = Operation::query()->lockForUpdate()->find($operationId);
            if ($operation === null || $operation->status->terminal() || RustLocalOperation::owns($operation)
                || ($operation->state['swamp_run_id'] ?? null) !== $runId) {
                return;
            }
            $state = $operation->state ?? [];
            $stored = $state['native_progress'] ?? null;
            $progress = is_array($stored) && ($stored['run'] ?? null) === $runId ? $stored : [];
            $steps = is_array($progress['steps'] ?? null) ? $progress['steps'] : [];
            $history = [];
            foreach ($recorded as $step) {
                $history[$step['job']."\0".$step['name']] = true;
            }
            $covered = [];
            foreach ($steps as $key => $row) {
                if (is_array($row) && is_string($row['job'] ?? null) && is_string($row['name'] ?? null)) {
                    $covered[NativeRunStepTimes::group($row['job'], $row['name'], $history)][] = $key;
                }
            }

            $active = array_diff_key($this->active($progress['active'] ?? null), $recorded);
            foreach ($active as $key => $row) {
                if (($row['parent'] ?? null) === $runId && isset($row['job'])
                    && isset($recorded[$this->key($runId, $row['job'], $row['step'])])) {
                    unset($active[$key]);
                }
            }
            foreach ($recorded as $key => $step) {
                // Keep the indexed rows so the timing merge can match each iteration in order.
                $keys = $covered[$step['job']."\0".$step['name']] ?? [];
                if ($keys !== [] && $keys !== [$key]) {
                    continue;
                }
                $prior = is_array($steps[$key] ?? null) ? $steps[$key] : [];
                $steps[$key] = [...$step,
                    'started_at' => $this->timestamp($prior['started_at'] ?? null) ?? $step['started_at'],
                    'finished_at' => $this->timestamp($prior['finished_at'] ?? null) ?? $step['finished_at'],
                ];
            }
            $updated = ['run' => $runId, 'seq' => $progress['seq'] ?? 0, 'active' => $active, 'steps' => $steps];
            if ($updated !== $progress) {
                $current = $active === [] ? null : end($active);
                app(OperationStore::class)->change($operation, [
                    'state' => [...$state, 'native_progress' => $updated],
                    'current_step' => $current['step'] ?? null,
                ]);
            }
        });
    }

    private function key(string $parent, string $job, string $step, string $index = ''): string
    {
        return hash('sha256', $parent.'|'.$job.'|'.$step.'|'.$index);
    }

    private function timestamp(mixed $value): ?string
    {
        return is_string($value) && NativeRunTimestamp::parse($value) !== null ? $value : null;
    }

    /** @return array<string,array{step:string,started_at:?string,observed_at:string,parent?:string,job?:string,index?:string}> */
    private function active(mixed $value): array
    {
        $active = [];
        foreach (is_array($value) ? $value : [] as $key => $row) {
            if (is_string($key) && is_array($row) && is_string($row['step'] ?? null)
                && is_string($row['observed_at'] ?? null)) {
                $active[$key] = ['step' => $row['step'], 'started_at' => is_string($row['started_at'] ?? null) ? $row['started_at'] : null,
                    'observed_at' => $row['observed_at'],
                    ...array_filter(['parent' => $row['parent'] ?? null, 'job' => $row['job'] ?? null, 'index' => $row['index'] ?? null], is_string(...))];
            }
        }

        return $active;
    }
}
