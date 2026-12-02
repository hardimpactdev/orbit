<?php

declare(strict_types=1);

namespace App\Infrastructure\Proof;

use App\Domain\Operations\OperationKinds;
use App\Domain\Operations\OperationStatus;
use App\Domain\Proof\ProofCommandProjection;
use App\Domain\Proof\ProofVerifyProjection;
use App\Domain\Shared\ResourceOperationException;
use App\Infrastructure\Swamp\SwampTerminalReadUnavailable;
use App\Models\Operation;
use stdClass;

/** Evaluates only the standalone projection's already collected native report. */
final class RustProofVerify
{
    public const string StateKey = 'proof_verify_evaluator';

    private const string Version = 'rust-v1';

    /** @return array<string,array<string,string>> */
    public static function admissionState(): array
    {
        $binary = config()->string('proof.verify_evaluator');

        return $binary === '' ? [] : [self::StateKey => [self::Version => $binary]];
    }

    /**
     * @param  array<string,mixed>  $data
     * @return array{status:string,error_code:?string,cases:list<mixed>,batches:list<mixed>,executor:?array<string,mixed>,executor_error:?string}
     */
    public static function evaluate(Operation $operation, array $data, string $report, string $command, string $file, string $status): array
    {
        $run = $data['native_run'] ?? null;
        $runId = $operation->state['swamp_run_id'] ?? null;
        $binding = $operation->state[self::StateKey] ?? null;
        $binary = is_array($binding) ? ($binding[self::Version] ?? null) : null;
        if ($operation->kind !== OperationKinds::ProofVerify || $operation->operation_version !== 1
            || $operation->parent_operation_id !== null || $operation->target_type !== OperationKinds::TaskGroupTarget
            || $operation->status !== OperationStatus::Running || $operation->started_at === null
            || ! is_string($runId) || $runId === '' || ($data['run_id'] ?? null) !== $runId
            || ! is_array($run) || ($run['id'] ?? null) !== $runId || ($run['workflowName'] ?? null) !== 'proof-fleet-verify'
            || ($run['status'] ?? null) !== $status || ! self::matchesInputs($operation, $run['inputs'] ?? null)) {
            throw new SwampTerminalReadUnavailable;
        }
        if (! is_string($binary) || ! str_starts_with($binary, '/')) {
            throw self::unavailable();
        }
        $receipt = PrivateProofEvaluator::exchange($binary, 'proof:verify-report', [
            'operation' => $operation->id,
            'run' => $runId,
            'command' => $command,
            'file' => $file,
            'native_status' => $status,
            // A malformed UTF-8 line is discarded by the stock parser. Preserve the surrounding report exactly.
            'report_base64' => base64_encode($report),
        ]);
        if ($receipt === null || ($receipt->operation ?? null) !== $operation->id || ($receipt->run ?? null) !== $runId
            || ! (($receipt->verdict ?? null) instanceof stdClass)) {
            throw self::unavailable();
        }
        $verdict = $receipt->verdict;
        $terminal = $verdict->status ?? null;
        $code = $verdict->error_code ?? null;
        $cases = $verdict->cases ?? null;
        $batches = $verdict->batches ?? null;
        $executor = $verdict->executor ?? null;
        $executorError = $verdict->executor_error ?? null;
        $validStatus = match ($status) {
            'succeeded' => $terminal === 'succeeded' || $terminal === 'failed',
            'failed', 'cancelled', 'interrupted' => $terminal === $status,
            default => false,
        };
        $validCode = $terminal === 'failed' ? in_array($code, [ProofCommandProjection::RunFailed, ProofVerifyProjection::ExecutorUnknown,
            ProofVerifyProjection::RestoreFailed, 'proof.cases_failed'], true) : $code === null;
        if (! is_string($terminal) || ! $validStatus || ! $validCode || ! is_array($cases) || $cases === [] || ! is_array($batches)
            || ($executor !== null && ! $executor instanceof stdClass) || ($executor === null && ! in_array($executorError, ['absent', 'unknown', 'conflicting'], true))
            || ($executor !== null && $executorError !== null)) {
            throw self::unavailable();
        }

        return ['status' => $terminal, 'error_code' => $code, 'cases' => self::rows($cases), 'batches' => self::rows($batches),
            'executor' => $executor === null ? null : get_object_vars($executor), 'executor_error' => $executorError];
    }

    private static function matchesInputs(Operation $operation, mixed $inputs): bool
    {
        return is_array($inputs) && ($inputs['operation_id'] ?? null) === $operation->id
            && ($inputs['node_id'] ?? null) === $operation->node_id && ($inputs['kind'] ?? null) === OperationKinds::ProofVerify;
    }

    /**
     * @param  list<mixed>  $rows
     * @return list<mixed>
     */
    private static function rows(array $rows): array
    {
        return json_decode(json_encode($rows, JSON_THROW_ON_ERROR | JSON_PRESERVE_ZERO_FRACTION), true, flags: JSON_THROW_ON_ERROR);
    }

    private static function unavailable(): ResourceOperationException
    {
        return new ResourceOperationException('proof.verify_evaluator_unavailable', 'The bound proof evaluator could not evaluate the native report.', 503);
    }
}
