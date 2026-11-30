<?php

declare(strict_types=1);

namespace App\Domain\Tools;

use App\Domain\Operations\DirectOperation;
use App\Domain\Operations\DirectOperationProjection;
use App\Domain\Operations\DirectOperationStartRefusal;
use App\Domain\Shared\LifecycleStatus;
use App\Models\Operation;
use App\Models\Tool;
use App\Models\ToolManagerRecord;
use App\Support\ValidatedData;
use Illuminate\Support\Facades\DB;

/**
 * Records the release phase's report on its Tool (docs/decisions/0274-provision-routed-agent-clients-on-agent-nodes.md#release-tool-manager):
 * `installed` or `unchanged` with the version the link now points to, `removed`, or a failure with its `tool.*` code, after which the
 * link points where it did before. A start Swamp refused ran nothing on the Node: the Tool fails with the refusal's code, so the next
 * converge starts it again instead of waiting on an install that never began.
 */
final readonly class ReleaseToolProjection implements DirectOperationProjection, DirectOperationStartRefusal
{
    public function __construct(private DirectOperation $direct) {}

    public function input(Operation $operation): array
    {
        return ['intent' => [...array_intersect_key($operation->input, array_flip(['node_id', 'verb', 'package', 'desired_version', 'release', 'ssh']))]];
    }

    public function apply(Operation $operation, array $data): Operation
    {
        $raw = is_array($data['result'] ?? null) ? $data['result'] : [];
        $code = $raw['error_code'] ?? null;
        $succeeded = ValidatedData::string($data['status']) === 'succeeded';
        if (! $succeeded) {
            $data['error_code'] = is_string($code) && preg_match('/\Atool\.[a-z_]{1,80}\z/D', $code) === 1 ? $code : 'tool.release_failed';
        }
        $result = array_intersect_key($raw, array_flip(['outcome', 'installed_version', 'error_code']));

        return DB::transaction(function () use ($operation, $data, $result, $succeeded): Operation {
            $operation = Operation::query()->lockForUpdate()->findOrFail($operation->id);
            $terminal = $operation->status->terminal();
            $operation = $this->direct->project($operation, $data, $result);
            $tool = Tool::query()->find($operation->input['tool_id'] ?? null);
            if ($terminal || ! $operation->status->terminal() || ! $tool instanceof Tool) {
                return $operation;
            }
            $verb = ToolOperation::from(ValidatedData::string($operation->input['verb'] ?? null));
            $version = $result['installed_version'] ?? null;
            if ($succeeded && $verb === ToolOperation::Remove && ($result['outcome'] ?? null) === 'removed') {
                $tool->delete();
            } elseif ($succeeded && is_string($version) && in_array($result['outcome'] ?? null, ['installed', 'unchanged'], true)) {
                $tool->receive($operation->id, ['status' => ToolStatus::Installed, 'failed_operation' => null, 'error_code' => null], true, $version, true);
                ToolManagerRecord::query()->whereKey($tool->tool_manager_id)->update(['status' => LifecycleStatus::Active]);
            } else {
                $tool->receive($operation->id, ['status' => ToolStatus::Failed, 'failed_operation' => $verb, 'error_code' => $operation->error_code ?? 'tool.release_failed']);
            }

            return $operation;
        });
    }

    public function refused(Operation $operation): void
    {
        $tool = Tool::query()->find($operation->input['tool_id'] ?? null);
        if ($tool instanceof Tool) {
            $tool->receive($operation->id, ['status' => ToolStatus::Failed, 'failed_operation' => ToolOperation::from(ValidatedData::string($operation->input['verb'] ?? null)),
                'error_code' => $operation->error_code ?? 'tool.release_failed']);
        }
    }
}
