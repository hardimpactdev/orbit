<?php

declare(strict_types=1);

namespace App\Domain\Tasks;

use App\Domain\Operations\DirectOperation;
use App\Domain\Operations\DirectOperationProjection;
use App\Domain\Operations\DirectOperationWorkflowChoice;
use App\Domain\Operations\NativeOperationProjection;
use App\Domain\Shared\ResourceOperationException;
use App\Models\Operation;
use App\Support\ValidatedData;

/** Public intent and bounded result recording. Swamp owns merge policy. */
final readonly class DependencyMergeProjection implements DirectOperationProjection, DirectOperationWorkflowChoice, NativeOperationProjection
{
    public function workflow(Operation $operation): string
    {
        return TaskRustDependencyMerge::ownsProvider($operation) ? TaskRustDependencyMerge::Workflow : 'operation-dependency-merge';
    }

    public function native(Operation $operation): bool
    {
        return true;
    }

    public function input(Operation $operation): array
    {
        return ['intent' => array_diff_key($operation->input, ['execution_secrets' => true]), 'execution_secrets' => $operation->input['execution_secrets']];
    }

    public function apply(Operation $operation, array $data): Operation
    {
        $native = ValidatedData::object($data['result'] ?? []);
        if (($data['status'] ?? null) === 'succeeded') {
            if (TaskRustDependencyMerge::ownsProvider($operation)) {
                return app(TaskRustDependencyMerge::class)->qualified($operation, $data);
            }
            $receipt = ValidatedData::object(json_decode(ValidatedData::string($native['merge_receipt']), true, flags: JSON_THROW_ON_ERROR));
            $head = $receipt['head_sha'] ?? null;
            $merge = $receipt['merge_sha'] ?? null;
            if (($receipt['merged'] ?? null) !== true || ! is_string($head) || $head !== ($operation->input['head_sha'] ?? null)
                || ! is_string($merge) || preg_match('/\A[0-9a-f]{40}\z/D', $merge) !== 1) {
                throw new ResourceOperationException('operation.invalid_result', 'The dependency merge receipt does not show a merge of the admitted head.', 422);
            }
            $result = ['merged' => true, 'head_sha' => $head, 'merge_sha' => $merge];
        } else {
            $failure = ValidatedData::object($data['failure'] ?? []);
            $detail = $failure['detail'] ?? null;
            $codes = ['disabled', 'pr_changed', 'merge_refused', 'default_branch_changed', 'pr_not_ready', 'files_unreadable', 'files_forbidden', 'lock_removed', 'contents_unreadable', 'contents_forbidden', 'major_bump', 'smoke_missing', 'checks_unreadable', 'checks_not_passed', 'smoke_not_passed', 'packagist_unavailable'];
            $code = in_array($detail, array_map(static fn (string $code): string => 'dependency_merge.'.$code, $codes), true) ? $detail : 'dependency_merge.merge_refused';
            $data['error_code'] = $code;
            $result = ['error_code' => $code];
        }
        $data['result'] = $result;

        return app(DirectOperation::class)->project($operation, $data, $result);
    }
}
