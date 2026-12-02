<?php

declare(strict_types=1);

namespace App\Infrastructure\Proof;

use App\Domain\Operations\OperationKinds;
use App\Domain\Operations\OperationStatus;
use App\Domain\Proof\ProofBatchPlan;
use App\Domain\Proof\ProofGroup;
use App\Domain\Shared\ResourceOperationException;
use App\Infrastructure\Swamp\NativeRunResult;
use App\Infrastructure\Swamp\SwampTerminalReadUnavailable;
use App\Models\Operation;
use stdClass;

/** Reduces the captured report of a warm CI shard with its admitted assignments. */
final class RustProofCommand
{
    public const string StateKey = 'proof_command_evaluator';

    private const string Version = 'rust-v1';

    /** @return array<string,array<string,string>> */
    public static function admissionState(): array
    {
        $binary = config()->string('proof.command_evaluator');

        return $binary === '' ? [] : [self::StateKey => [self::Version => $binary]];
    }

    /**
     * @param  array<string,mixed>  $data
     * @param  list<array{command:string,file:string,batch:string,cases:list<string>,seconds:float,read_only:bool,case_seconds?:list<float>}>  $assignments
     * @return array{ran:bool,cases:list<array<string,mixed>>}
     */
    public static function reduce(Operation $operation, array $data, array $assignments, string $report, string $status): array
    {
        $input = $operation->input;
        $run = $data['native_run'] ?? null;
        $runId = $operation->state['swamp_run_id'] ?? null;
        $parentId = $operation->parent_operation_id;
        if ($operation->kind !== ProofGroup::OwnerKind || $operation->operation_version !== 1
            || $operation->status !== OperationStatus::Running || $operation->started_at === null
            || $operation->target_type !== OperationKinds::TaskGroupTarget || ($input['group_id'] ?? null) !== $operation->target_id
            || ($input['node_id'] ?? null) !== $operation->node_id || ($input['copy'] ?? null) !== true || ($input['ci_pool'] ?? null) !== true
            || $parentId === null || ($input['proof_operation_id'] ?? null) !== $parentId || $assignments === []
            || ! is_string($runId) || $runId === '' || ($data['run_id'] ?? null) !== $runId
            || ! is_array($run) || ($run['id'] ?? null) !== $runId || ($run['workflowName'] ?? null) !== 'operation-proof-run-copy'
            || ($run['status'] ?? null) !== $status || ! in_array($status, ['succeeded', 'failed', 'cancelled', 'interrupted'], true)
            || ! self::matchesInputs($operation, $run['inputs'] ?? null, $assignments)
            || ! self::matchesParent($operation, Operation::query()->find($parentId), $assignments)
            || (is_string($data['result']['report'] ?? null) && NativeRunResult::stepStatus($data['result'], 'Report') !== 'succeeded')) {
            throw new SwampTerminalReadUnavailable;
        }

        $binding = $operation->state[self::StateKey] ?? null;
        $binary = is_array($binding) ? ($binding[self::Version] ?? null) : null;
        if (! is_string($binary) || ! str_starts_with($binary, '/')) {
            throw self::unavailable();
        }
        $receipt = PrivateProofEvaluator::exchange($binary, 'proof:command-report', [
            'operation' => $operation->id,
            'parent' => $parentId,
            'run' => $runId,
            'assignments' => array_map(static fn (array $assignment): array => array_intersect_key($assignment, array_flip(['command', 'file', 'batch', 'cases'])), $assignments),
            // Preserve all bytes. A malformed UTF-8 line is invalid evidence, even when other lines are valid.
            'report_base64' => base64_encode($report),
        ]);
        if ($receipt === null || ($receipt->operation ?? null) !== $operation->id || ($receipt->parent ?? null) !== $parentId
            || ($receipt->run ?? null) !== $runId || ($receipt->report_sha256 ?? null) !== hash('sha256', $report)
            || ! (($receipt->verdict ?? null) instanceof stdClass) || ! is_bool($receipt->verdict->ran ?? null)) {
            throw self::unavailable();
        }
        $rows = $receipt->verdict->cases ?? null;
        if (! is_array($rows) || $rows === [] || ! array_all($rows, static fn (mixed $row): bool => $row instanceof stdClass
            && is_string($row->program ?? null) && is_string($row->command ?? null) && in_array($row->verdict ?? null, ['passed', 'failed', 'unrun'], true)
            && (is_int($row->seconds ?? null) || is_float($row->seconds ?? null)))) {
            throw self::unavailable();
        }
        $cases = json_decode(json_encode($rows, JSON_THROW_ON_ERROR | JSON_PRESERVE_ZERO_FRACTION), true, flags: JSON_THROW_ON_ERROR);

        return ['ran' => $receipt->verdict->ran, 'cases' => $cases];
    }

    private static function matchesInputs(Operation $operation, mixed $inputs, array $assignments): bool
    {
        $input = $operation->input;
        if (! is_array($inputs) || ($inputs['operation_id'] ?? null) !== $operation->id
            || ($inputs['kind'] ?? null) !== $operation->kind || ($inputs['node_id'] ?? null) !== $operation->node_id) {
            return false;
        }
        $intent = $inputs['intent'] ?? null;
        $verifications = $intent['verifications'] ?? null;
        if (($intent['commit'] ?? null) !== $input['commit'] || ($intent['checkout']['commit'] ?? null) !== $input['commit']
            || ($intent['checkout']['container']['instance_id'] ?? null) !== $input['instance_id']
            || ! is_array($verifications) || ! array_is_list($verifications) || count($verifications) !== count($assignments)) {
            return false;
        }
        foreach ($assignments as $index => $assignment) {
            $verification = $verifications[$index];
            if (! is_array($verification) || ($verification['group_id'] ?? null) !== $operation->target_id
                || ($verification['instance_id'] ?? null) !== $input['instance_id'] || ($verification['node_id'] ?? null) !== $operation->node_id
                || ($verification['command'] ?? null) !== $assignment['command'] || ($verification['file'] ?? null) !== $assignment['file']
                || ($verification['batch'] ?? null) !== $assignment['batch'] || ($verification['case_ids'] ?? []) !== $assignment['cases']
                || ($verification['step'] ?? null) !== 'Prove assigned batches-'.$index) {
                return false;
            }
        }

        return true;
    }

    private static function matchesParent(Operation $operation, ?Operation $parent, array $assignments): bool
    {
        if ($parent?->kind !== OperationKinds::ProofRun || ($parent->input['commit'] ?? null) !== $operation->input['commit']
            || ($parent->input['ci_pool'] ?? null) !== true || ($parent->input['caller_node_id'] ?? null) !== ($operation->input['caller_node_id'] ?? null)) {
            return false;
        }
        $runs = $parent->input['runs'] ?? null;
        if (! is_array($runs) || ! array_is_list($runs)) {
            return false;
        }
        $members = array_values(array_filter($runs, static fn (mixed $run): bool => is_array($run) && ($run['operation_id'] ?? null) === $operation->id));
        if (count($members) !== 1) {
            return false;
        }
        $member = $members[0];

        return ($member['group_id'] ?? null) === $operation->target_id && ($member['instance_id'] ?? null) === $operation->input['instance_id']
            && ($member['command'] ?? null) === $operation->input['command'] && ($member['file'] ?? null) === $operation->input['file']
            && ProofBatchPlan::stored($member['assignments'] ?? []) === $assignments;
    }

    private static function unavailable(): ResourceOperationException
    {
        return new ResourceOperationException('proof.command_evaluator_unavailable', 'The bound proof evaluator could not reduce the assigned report.', 503);
    }
}
