<?php

declare(strict_types=1);

namespace App\Domain\Nodes;

use App\Domain\Engine\EngineRun;
use App\Domain\Operations\DirectOperation;
use App\Domain\Operations\DirectOperationProjection;
use App\Domain\Operations\DirectOperationReceiptProjection;
use App\Domain\Operations\OperationStatus;
use App\Infrastructure\Engine\RustReceiptPlan;
use App\Models\Operation;
use App\Support\ValidatedData;
use Illuminate\Support\Facades\DB;

/**
 * Projects the Rust receipt of node.agent_rekey. Success promotes the pending key the end check proved on the Node. A
 * failure keeps it pending: the Node may hold it, so the Gateway keeps accepting it until the agent logs in with it, a
 * later attempt proves it, or another writer records a new key (docs/reference/node-agent.md#agent-secret).
 */
final readonly class NodeAgentRekeyProjection implements DirectOperationProjection, DirectOperationReceiptProjection
{
    public function input(Operation $operation): array
    {
        return ['intent' => ValidatedData::object($operation->input['_agent_rekey'])];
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
                        'verify-agent', 'verify-agent-stable' => 'Check the Node agent',
                        'verify-key' => 'Check the new key',
                        default => 'Prove the new key',
                    },
                    'stderr_recorded' => false,
                ]] : []),
            ]);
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

        return DB::transaction(function () use ($operation, $data, $status, $result, $admitted): Operation {
            $operation->setRawAttributes(Operation::query()->whereKey($operation->id)->lockForUpdate()->firstOrFail()->getAttributes(), true);
            $terminal = $operation->status->terminal();
            $projected = app(DirectOperation::class)->project($operation, $data, $result);
            if (! $terminal && $status === OperationStatus::Succeeded) {
                NodeAgentPendingKey::promoteVerified(ValidatedData::integer($operation->node_id), ValidatedData::string($admitted['verifier_hash']));
            }

            return $projected;
        });
    }
}
