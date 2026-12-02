<?php

declare(strict_types=1);

namespace App\Domain\Proof;

use App\Domain\Operations\DirectOperation;
use App\Domain\Operations\DirectOperationProjection;
use App\Models\Operation;
use App\Support\ValidatedData;
use Illuminate\Support\Facades\DB;

/**
 * Hands the admitted proof of the caller's own VM to the Swamp workflow `proof-fleet-verify`, and records it once, from its terminal
 * event: one row for each case. No step calls the Gateway. See docs/cli/proof/proof.mmd.
 */
final readonly class ProofVerifyProjection implements DirectOperationProjection
{
    /** The code of a run whose cases all passed but whose workflow failed after them. */
    public const string RestoreFailed = 'proof.restore_failed';

    /** Cases ran, but the report does not name one recognized executor for every batch (ProofVerdictLines::executor). */
    public const string ExecutorUnknown = 'proof.executor_unknown';

    /** The inputs of the workflow: the intent as admitted. */
    public function input(Operation $operation): array
    {
        return ['intent' => array_diff_key(ValidatedData::object($operation->input), ['execution_secrets' => true]), 'execution_secrets' => []];
    }

    public function apply(Operation $operation, array $data): Operation
    {
        return DB::transaction(function () use ($operation, $data): Operation {
            $operation = Operation::query()->lockForUpdate()->findOrFail($operation->id);
            if ($operation->status->terminal()) {
                // A repeat of the terminal event finds the run recorded: it answers with what was recorded.
                return app(DirectOperation::class)->project($operation, [...$data, 'status' => $operation->status->value, 'error_code' => $operation->error_code], ValidatedData::object($operation->result ?? []));
            }
            $native = ValidatedData::object($data['result'] ?? []);
            $input = ValidatedData::object($operation->input);
            $status = ValidatedData::string($data['status']);

            // The full stdout of the `report` step, as the kind captures it: a step's stdout in the native summary is cut at
            // NativeRunResult::MaximumStdoutBytes, and verdicts or an executor line past that cut would be lost.
            $report = is_string($native['report'] ?? null) ? $native['report'] : '';
            if (isset($operation->state[RustProofEvaluator::StateKey])) {
                $direct = app(DirectOperation::class);
                $run = ValidatedData::string($data['run_id']);
                $direct->assertRun($operation, $run);
                $verdict = RustProofEvaluator::verify($operation, $run, $status, ValidatedData::nullableString($data['error_code'] ?? null), $report);

                return $direct->project($operation, [...$data, 'status' => $verdict['status'], 'error_code' => $verdict['error_code']], [
                    'command' => $input['command'], 'file' => $input['file'], 'outcome' => $verdict['status'] === 'succeeded' ? 'passed' : 'failed',
                    'cases' => $verdict['cases'], 'batches' => $verdict['batches'], 'executor' => $verdict['executor'], 'executor_error' => $verdict['executor_error'],
                ]);
            }
            $verdicts = ProofVerdicts::rows(ValidatedData::string($input['command']), ValidatedData::string($input['file']), $report);
            $executor = ProofVerdictLines::executor($report);
            if (in_array($status, ['succeeded', 'failed'], true)) {
                $allPassed = ProofVerdicts::passed($verdicts['cases']);
                // Cases that ran on an absent, unknown or conflicting executor prove nothing about the branch's executor.
                $known = ! $verdicts['ran'] || $executor['error'] === null;
                $passed = $status === 'succeeded' && $allPassed && $known;
                $data['status'] = $passed ? 'succeeded' : 'failed';
                $data['error_code'] = $passed ? null : match (true) {
                    ! $verdicts['ran'] => ProofCommandProjection::RunFailed,
                    $allPassed && ! $known => self::ExecutorUnknown,
                    $allPassed => self::RestoreFailed,
                    default => 'proof.cases_failed',
                };
            }

            return app(DirectOperation::class)->project($operation, $data, ['command' => $input['command'], 'file' => $input['file'],
                'outcome' => ($data['status'] ?? null) === 'succeeded' ? 'passed' : 'failed', 'cases' => $verdicts['cases'], 'batches' => ProofVerdictLines::batches($report),
                'executor' => $executor['executor'], 'executor_error' => $executor['error']]);
        });
    }
}
