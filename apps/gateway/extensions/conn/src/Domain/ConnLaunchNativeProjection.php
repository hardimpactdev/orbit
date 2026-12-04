<?php

declare(strict_types=1);

namespace Orbit\Extensions\Conn\Domain;

use App\Domain\Engine\EngineRun;
use App\Domain\Executor\ExecutorOrderSigner;
use App\Domain\Nodes\SwampNode;
use App\Domain\Operations\DirectOperation;
use App\Domain\Operations\DirectOperationProjection;
use App\Domain\Operations\DirectOperationReceiptProjection;
use App\Domain\Operations\OperationKinds;
use App\Domain\Shared\ResourceOperationException;
use App\Infrastructure\Engine\RustReceiptPlan;
use App\Infrastructure\Swamp\SwampCommandStep;
use App\Infrastructure\Swamp\SwampSshExecutionInput;
use App\Models\Node;
use App\Models\Operation;
use App\Models\OperationEngineStep;
use App\Support\ValidatedData;
use Illuminate\Support\Facades\DB;
use JsonException;
use Orbit\Extensions\Conn\Data\ConnLaunchRequestData;
use RuntimeException;

final readonly class ConnLaunchNativeProjection implements DirectOperationProjection, DirectOperationReceiptProjection
{
    public const string Vault = 'orbit-control-inputs';

    public function __construct(
        private DirectOperation $direct,
        private SwampCommandStep $swamp,
        private SwampSshExecutionInput $ssh,
        private ConnLaunchDispatchSource $source,
    ) {}

    public static function executionCopyKey(Operation $operation): string
    {
        return 'conn-launch-dispatch-'.$operation->id;
    }

    public function input(Operation $operation): array
    {
        $intent = ValidatedData::object($operation->input['intent']);
        $node = Node::query()->findOrFail($operation->node_id);
        $intent['ssh_execution'] = $this->ssh->forNode($node);
        // Swamp resolves the staging connection before it evaluates the step's dispatch guard.
        $intent['staging_ssh'] = $this->ssh->forNode(SwampNode::node());
        $secrets = [];
        if ($operation->kind === ConnLaunchDispatchSource::Kind) {
            $launchId = ValidatedData::integer($operation->input['launch_operation_id']);
            $source = $this->source->resolve($operation, $launchId, '', ConnLaunchDispatchSource::Field);
            $value = json_encode($source->value, ConnLaunchRequestData::EncodingFlags);
            $secrets[ConnLaunchDispatchSource::Field] = $this->swamp->executionCopy(self::Vault, self::executionCopyKey($operation), $value);
        }

        return ['intent' => $intent, 'execution_secrets' => $secrets];
    }

    public function apply(Operation $operation, array $data): Operation
    {
        $raw = $data['result'] ?? null;
        $inspect = $operation->kind !== ConnLaunchDispatchSource::Kind;
        if (($data['status'] ?? null) !== 'succeeded') {
            return $this->direct->project($operation, $data, []);
        }
        if (! is_array($raw) || ($raw['error_code'] ?? null) !== null) {
            throw new ResourceOperationException('operation.result_invalid', 'The Conn launch run returned no verified receipt.', 422);
        }

        return $this->direct->project($operation, $data, $inspect ? self::preparation($operation, $raw) : self::acceptance($raw));
    }

    public function applyReceipt(Operation $operation): void
    {
        DB::transaction(function () use ($operation): void {
            $locked = Operation::query()->lockForUpdate()->findOrFail($operation->id);
            if ($locked->status->terminal() || ! RustReceiptPlan::owns($locked)) {
                return;
            }
            $engine = ValidatedData::object($locked->state['engine'] ?? []);
            $outcome = ValidatedData::object($engine['receipt_outcome'] ?? []);
            $status = ValidatedData::string($outcome['status'] ?? null);
            if (! in_array($status, ['succeeded', 'failed', 'cancelled'], true)) {
                throw new RuntimeException('conn.launch_receipt_invalid');
            }
            $data = [...(new EngineRun($locked->id, [],
                ValidatedData::integer($engine['started_ms'] ?? null), ValidatedData::integer($engine['finished_ms'] ?? null)))->times(),
                'status' => $status];
            $step = OperationEngineStep::query()->where('operation_id', $locked->id)->where('name', ConnLaunchReceiptPlan::Step)->sole();
            $inspect = $locked->kind === OperationKinds::ConnLaunchInspect;
            $fallback = $inspect ? 'conn.launch_workspace_failed' : 'conn.launch_first_message_unconfirmed';
            $result = [];
            if ($status === 'succeeded') {
                try {
                    $result = $this->receipt($locked, $step, $inspect);
                } catch (RuntimeException|JsonException|\InvalidArgumentException $exception) {
                    $data['status'] = 'failed';
                    $data['error_code'] = $fallback;
                }
            } elseif ($status === 'failed') {
                $data['error_code'] = ($outcome['timed_out'] ?? false) === true ? 'operation.timed_out'
                    : ($step->error_code === 'conn.launch_server_changed' ? $step->error_code : $fallback);
            }

            $step->forceFill(['output' => null])->save();
            $this->direct->project($locked, $data, $result);
        });
    }

    /** @return array<string,mixed> */
    private function receipt(Operation $operation, OperationEngineStep $step, bool $inspect): array
    {
        $intent = ValidatedData::object($operation->input['intent']);
        $action = $inspect ? ConnLaunchReceiptPlan::Inspect
            : (($intent['action'] ?? null) === 'reconcile-launch' ? ConnLaunchReceiptPlan::Read : ConnLaunchReceiptPlan::Send);
        if ($step->status !== 'done' || $step->action !== $action || $step->node_id !== $operation->node_id
            || $step->target !== (string) $operation->node_id || $step->first_order_expires_ms === null) {
            throw new RuntimeException('conn.launch_receipt_invalid');
        }
        $receipt = ValidatedData::object(json_decode(ValidatedData::string($step->output), true, flags: JSON_THROW_ON_ERROR));
        if (! $inspect) {
            return self::acceptance($receipt);
        }

        $catalog = ValidatedData::object(json_decode(ExecutorOrderSigner::fromConfig()->open(
            ValidatedData::string($receipt['sealed_catalog'] ?? null)), true, flags: JSON_THROW_ON_ERROR));
        $requested = $intent['requested_provider'] ?? null;
        $selection = ConnLaunchProviderSelection::select($catalog, is_string($requested) ? $requested : null);
        if ($selection === null) {
            throw new RuntimeException('conn.launch_workspace_failed');
        }

        return self::preparation($operation, [...$receipt, ...$selection]);
    }

    /** @param array<string, mixed> $receipt
     * @return array<string, mixed>
     */
    private static function preparation(Operation $operation, array $receipt): array
    {
        $intent = ValidatedData::object($operation->input['intent']);
        $expected = $intent['environment_id'] ?? null;
        $incarnation = $receipt['incarnation'] ?? null;
        $project = $receipt['project_id'] ?? null;
        $requestedAvailable = $receipt['requested_provider_available'] ?? null;
        $fallback = $receipt['model_selection'] ?? null;
        if (! is_string($expected) || ($receipt['environment_id'] ?? null) !== $expected
            || ! is_string($incarnation) || preg_match('/\A[A-Za-z0-9:_-]{1,128}\.[0-9a-f]{64}\z/D', $incarnation) !== 1
            || ! is_string($project) || $project === '' || strlen($project) > 255
            || ! is_bool($requestedAvailable)
            || ($requestedAvailable ? $fallback !== null
                : (! is_array($fallback) || ! is_string($fallback['instanceId'] ?? null) || ! is_string($fallback['model'] ?? null)
                    || ! ConnLaunchState::modelSelectionFits($fallback)))) {
            throw new ResourceOperationException('operation.result_invalid', 'The Conn launch preparation receipt does not match the registered workspace.', 422);
        }

        return ['environment_id' => $expected, 'incarnation' => $incarnation, 'project_id' => $project,
            'requested_provider_available' => $requestedAvailable, 'model_selection' => $fallback];
    }

    /** @param array<string, mixed> $receipt
     * @return array{accepted_at: string}
     */
    private static function acceptance(array $receipt): array
    {
        $time = $receipt['accepted_at'] ?? null;
        if (! is_string($time) || preg_match('/\A\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d\.\d{3}Z\z/D', $time) !== 1) {
            throw new ResourceOperationException('operation.result_invalid', 'The Conn launch run did not confirm first-message acceptance.', 422);
        }

        return ['accepted_at' => $time];
    }
}
