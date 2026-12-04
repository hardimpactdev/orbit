<?php

declare(strict_types=1);

namespace App\Domain\Instances\Environment;

use App\Actions\Operations\StartOperationAction;
use App\Domain\Engine\EngineRun;
use App\Domain\Engine\MachineBus;
use App\Domain\Operations\OperationStatus;
use App\Domain\Operations\OperationStore;
use App\Domain\Shared\ResourceOperationException;
use App\Infrastructure\Engine\RustReceiptPlan;
use App\Models\Operation;
use App\Support\ValidatedData;
use Illuminate\Support\Facades\DB;
use RuntimeException;

/** Binds development host environment sync to its Rust receipt graph. */
final readonly class RustInstanceEnvironmentSync
{
    public const string Kind = 'instance.sync_environment';

    public const string Write = 'write-environment';

    private const string Group = 'orbit-env';

    public function __construct(
        private StartOperationAction $operations,
        private RustReceiptPlan $receipts,
        private NativeInstanceEnvironmentSync $sync,
        private MachineBus $bus,
    ) {}

    /** @param array<string,mixed> $input */
    public function admit(InstanceEnvironmentContext $context, array $input, ?string $caller, ?string $requestId): ?Operation
    {
        $plan = ValidatedData::object($input['direct_environment']);
        $node = $context->nodeId;
        if ($context->environment !== 'development' || $context->productionContainer || $context->executionUser === 'root'
            || $plan['testing'] !== null || $plan['runtime'] !== null
            || ! $this->receipts->available(self::Kind, $node, ['account.ensure', 'account.read', 'file.ensure', 'file.read'],
                ['account.ensure_assigned', 'account.read_group', 'file.ensure.account', 'file.ensure_metadata'])) {
            return null;
        }

        $path = $context->path.'/.env';
        $user = $context->executionUser;
        $facts = $this->receipts->read($node, [
            'user' => ['account.read', ['user' => $user]],
            'group' => ['account.read', ['group' => self::Group]],
            'file' => ['file.read', ['path' => $path]],
        ]);
        if ($facts === null || ($facts['user']['state'] ?? null) !== 'present' || ($facts['user']['user'] ?? null) !== $user
            || ! is_int($uid = $facts['user']['uid'] ?? null) || $uid <= 0
            || ($facts['group']['state'] ?? null) !== 'group' || ($facts['group']['group'] ?? null) !== self::Group
            || ! is_int($gid = $facts['group']['gid'] ?? null) || $gid <= 0) {
            return null;
        }
        $file = $facts['file'];
        $type = $file['type'] ?? null;
        if (($file['state'] ?? null) !== 'absent' && ($type !== 'symlink' && ($type !== 'file' || ($file['uid'] ?? null) !== $uid))) {
            return null;
        }

        $digest = ValidatedData::string($plan['sha256']);
        $operation = $this->operations->execute(self::Kind, 'instance', $context->instanceId, $node,
            $input, $caller, $requestId, lockKey: OperationStore::lockKey('instance', $context->instanceId), start: false);
        $this->receipts->bind($operation, [
            'ensure-environment-group' => [
                'action' => 'account.ensure', 'input' => ['state' => 'group', 'group' => self::Group, 'presence' => 'present', 'gid' => $gid],
            ],
            'read-environment-group' => [
                'action' => 'account.read', 'input' => ['group' => self::Group],
                'expect' => ['state' => 'group', 'group' => self::Group, 'gid' => $gid],
            ],
            self::Write => [
                'action' => 'file.ensure',
                'input' => ['state' => 'account_file', 'path' => $path, 'user' => $user, 'uid' => $uid, 'mode' => '0640',
                    'content' => ['blob' => ['sha256' => $digest]]],
            ],
            'set-environment-group' => [
                'action' => 'file.ensure',
                'input' => ['state' => 'metadata', 'path' => $path, 'owner' => ['user' => $user, 'group' => self::Group, 'mode' => '0640']],
            ],
            'verify-environment' => [
                'action' => 'file.read', 'input' => ['path' => $path],
                'expect' => ['state' => 'present', 'type' => 'file', 'uid' => $uid, 'gid' => $gid, 'mode' => '0640', 'sha256' => $digest],
            ],
        ]);

        return $operation;
    }

    /** Re-render against the admitted digest immediately before the worker claims the start. */
    public function publish(Operation $operation): bool
    {
        if ($operation->kind !== self::Kind || ! RustReceiptPlan::owns($operation) || $operation->status !== OperationStatus::Queued
            || $operation->cancel_requested_at !== null) {
            return true;
        }
        try {
            $files = $this->sync->admittedFiles($operation);
        } catch (ResourceOperationException $error) {
            DB::transaction(static function () use ($operation, $error): void {
                $current = Operation::query()->lockForUpdate()->findOrFail($operation->id);
                if ($current->status === OperationStatus::Queued && $current->cancel_requested_at === null) {
                    $now = now()->getTimestampMs();
                    app(NativeInstanceEnvironmentProjection::class)->apply($current, [
                        ...(new EngineRun($operation->id, [], $now, $now))->times(),
                        'status' => OperationStatus::Failed->value, 'error_code' => $error->errorCode, 'result' => [],
                    ]);
                }
            });

            return ! $operation->refresh()->status->terminal();
        }
        $node = ValidatedData::integer($operation->node_id);
        $plan = ValidatedData::object($operation->input['direct_environment']);
        $reference = $this->bus->putContent($node, $files['content']);
        if ($reference['sha256'] !== $plan['sha256']) {
            throw new RuntimeException('engine.environment_content_mismatch');
        }

        return true;
    }
}
