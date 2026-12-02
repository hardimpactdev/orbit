<?php

declare(strict_types=1);

namespace App\Domain\Nodes;

use App\Domain\Engine\EngineRun;
use App\Domain\Operations\DirectOperation;
use App\Domain\Operations\DirectOperationProjection;
use App\Domain\Operations\DirectOperationReceiptProjection;
use App\Domain\Operations\OperationStatus;
use App\Infrastructure\Engine\RustReceiptPlan;
use App\Infrastructure\Swamp\SwampScheduleWorkflows;
use App\Models\Node;
use App\Models\Operation;
use App\Support\ValidatedData;
use Illuminate\Support\Arr;
use Illuminate\Support\Facades\DB;

/** The admitted verifier is stored only after the native end check proved the key on the Node; the vault copy goes at the end. */
final readonly class NodeAgentRekeyProjection implements DirectOperationProjection, DirectOperationReceiptProjection
{
    public function input(Operation $operation): array
    {
        $admitted = ValidatedData::object($operation->input['_agent_rekey']);

        return ['intent' => Arr::except($admitted, ['agent_key']), 'execution_secrets' => ['agent_key' => ValidatedData::object($admitted['agent_key'])]];
    }

    public function applyReceipt(Operation $operation): void
    {
        DB::transaction(function () use ($operation): void {
            $locked = Operation::query()->lockForUpdate()->findOrFail($operation->id);
            if ($locked->status->terminal() || ! RustReceiptPlan::owns($locked)) {
                return;
            }
            $engine = ValidatedData::object($locked->state['engine'] ?? null);
            $outcome = ValidatedData::object($engine['receipt_outcome']);
            $status = $locked->cancel_requested_at !== null && $outcome['status'] === 'succeeded'
                ? 'cancelled' : ValidatedData::string($outcome['status']);
            $code = match (true) {
                $outcome['timed_out'] === true => 'operation.timed_out',
                $status === 'failed' => 'operation.native_failed',
                default => null,
            };
            $run = new EngineRun($locked->id, [], ValidatedData::integer($engine['started_ms']), ValidatedData::integer($engine['finished_ms']));
            $this->apply($locked, [...$run->times(), 'status' => $status, 'error_code' => $code,
                ...($status === 'failed' && $outcome['timed_out'] !== true ? ['failure' => [
                    'failed_step' => match ($outcome['failed_step']) {
                        'write-agent-key' => 'Write the new agent key',
                        'restart-agent' => 'Restart the Node agent',
                        'verify-agent' => 'Check the Node agent',
                        'verify-key' => 'Check the new key',
                        default => 'Prove the new key',
                    },
                    'stderr_recorded' => false,
                ]] : []),
            ]);
            DB::table(RustNodeAgentRekey::Transfers)->where('operation_id', $locked->id)->delete();
        });
    }

    public function apply(Operation $operation, array $data): Operation
    {
        $status = OperationStatus::from(ValidatedData::string($data['status']));
        $admitted = ValidatedData::object($operation->input['_agent_rekey']);
        $result = match ($status) {
            OperationStatus::Succeeded => ['rekeyed' => true, 'restarted' => true],
            OperationStatus::Failed => ['rekeyed' => false, 'error_code' => $data['error_code']],
            default => [],
        };

        $projected = DB::transaction(function () use ($operation, $data, $status, $result, $admitted): Operation {
            $operation->setRawAttributes(Operation::query()->whereKey($operation->id)->lockForUpdate()->firstOrFail()->getAttributes(), true);
            $terminal = $operation->status->terminal();
            $projected = app(DirectOperation::class)->project($operation, $data, $result);
            if (! $terminal && $status === OperationStatus::Succeeded) {
                Node::query()->findOrFail($operation->node_id)->forceFill(['agent_secret_hash' => ValidatedData::string($admitted['verifier_hash'])])->save();
            }

            return $projected;
        });
        if ($projected->status->terminal() && isset($admitted['agent_key'])) {
            $copy = ValidatedData::object($admitted['agent_key']);
            app(SwampScheduleWorkflows::class)->deleteSecret(ValidatedData::string($copy['vault']), ValidatedData::string($copy['key']));
        }

        return $projected;
    }
}
