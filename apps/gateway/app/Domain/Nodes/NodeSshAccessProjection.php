<?php

declare(strict_types=1);

namespace App\Domain\Nodes;

use App\Domain\Operations\DirectOperation;
use App\Domain\Operations\DirectOperationProjection;
use App\Infrastructure\Swamp\NativeRunResult;
use App\Models\NodeFootprint;
use App\Models\Operation;
use App\Support\ValidatedData;
use Illuminate\Support\Facades\DB;

/** Record only the SSH-access contribution; do not claim the full observer footprint. */
final readonly class NodeSshAccessProjection implements DirectOperationProjection
{
    /** @param array<string,mixed> $intent */
    public static function digest(array $intent): string
    {
        $target = ValidatedData::object($intent['target']);

        return hash('sha256', json_encode(['target' => $target, 'keys' => $intent['keys']], JSON_THROW_ON_ERROR));
    }

    /** An intent admitted before it named the Node's platform is a Linux Node's, as it was then. */
    public function input(Operation $operation): array
    {
        return ['intent' => ValidatedData::object($operation->input['intent']) + ['platform' => 'linux'], 'execution_secrets' => $operation->input['execution_secrets']];
    }

    public function apply(Operation $operation, array $data): Operation
    {
        return DB::transaction(function () use ($operation, $data): Operation {
            $operation = Operation::query()->lockForUpdate()->findOrFail($operation->id);
            $terminal = $operation->status->terminal();
            // Swamp's run data: the swamp role identity logged in after the keys were added.
            $raw = ValidatedData::object($data['result'] ?? []);
            $login = RustNodeSshPlan::owns($operation)
                ? (($raw['ssh_access_ready'] ?? null) === true ? 'succeeded' : null)
                : NativeRunResult::stepStatus($raw, 'Log in with Swamp identity');
            $result = ($data['status'] ?? null) === 'succeeded' && $login === 'succeeded'
                ? ['ssh_access_ready' => true] : array_intersect_key($raw, array_flip(['error_code']));
            $projected = app(DirectOperation::class)->project($operation, $data, $result);
            if ($terminal || $projected->status->value !== 'succeeded' || ($result['ssh_access_ready'] ?? false) !== true) {
                return $projected;
            }
            $intent = ValidatedData::object($operation->input['intent']);
            NodeFootprint::query()->firstOrCreate(['node_id' => $operation->target_id]);
            $record = NodeFootprint::query()->where('node_id', $operation->target_id)->lockForUpdate()->firstOrFail();
            $record->update(['ssh_access_digest' => ValidatedData::string($intent['digest'])]);

            return $projected;
        });
    }
}
