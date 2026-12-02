<?php

declare(strict_types=1);

namespace App\Domain\Nodes;

use App\Domain\Engine\EngineRun;
use App\Domain\Engine\MachineBus;
use App\Domain\Operations\DirectOperation;
use App\Domain\Operations\OperationStatus;
use App\Domain\Operations\OperationStore;
use App\Domain\Shared\ResourceOperationException;
use App\Http\Middleware\RequireActiveWireGuardPeer;
use App\Infrastructure\Engine\EngineBus;
use App\Infrastructure\Engine\RustEngineWorker;
use App\Models\Node;
use App\Models\NodeRole;
use App\Models\Operation;
use App\Models\OperationEngineStep;
use App\Support\ValidatedData;
use Illuminate\Support\Carbon;
use Illuminate\Support\Facades\DB;
use RuntimeException;
use Throwable;

/** Binds the approved first-pin publication in the same transaction as the pin. */
final readonly class RustWorkerKnownHosts
{
    public const string Kind = 'node.worker_known_hosts';

    private const string Plan = 'worker_known_hosts.first_pin.v1';

    private const array Writers = [self::Kind, 'node.add'];

    public static function owns(Operation $operation): bool
    {
        return $operation->kind === self::Kind && RustEngineWorker::owns($operation)
            && data_get($operation->state, 'engine.plan') === self::Plan
            && ($operation->state['swamp_run_id'] ?? null) === EngineRun::runIdOf($operation->id);
    }

    /** @param array{control_node_id:int,known_hosts_content:string,digest:string} $intent */
    public function admit(OperationStore $store, int $worker, array $intent): ?Operation
    {
        $request = request();
        $target = $request->route('node');
        $selectedTarget = getenv('ORBIT_RUST_WORKER_KNOWN_HOSTS_PIN_NODE');
        $selectedCaller = getenv('ORBIT_RUST_WORKER_KNOWN_HOSTS_CALLER_NODE');
        if (DB::transactionLevel() === 0 || ! $request->routeIs('node:ssh-host-key:record')
            || ! $target instanceof Node || $selectedTarget !== (string) $target->id
            || ! ($caller = RequireActiveWireGuardPeer::activePeer($request)) instanceof Node
            || $selectedCaller !== (string) $caller->id) {
            return null;
        }
        $file = getenv('ORBIT_RUST_WORKER_KNOWN_HOSTS_SCOPE_FILE');
        $scope = self::readScope($file);
        $node = Node::query()->findOrFail($worker);
        $swamp = NodeRole::query()->where('role', RoleName::Swamp)->pluck('id')->all();
        $roles = NodeRole::query()->where('node_id', $worker)->where('status', 'active')->pluck('role', 'id');
        $writers = Operation::query()->whereIn('kind', self::Writers);
        $configuredKey = config('orbit.executor.signing_key');
        $key = is_string($configuredKey) ? base64_decode(trim($configuredKey), true) : false;
        $now = now()->getTimestampMs();
        $deadline = $scope['expires_ms'] ?? null;
        $swampRole = $scope['swamp_role_id'] ?? null;
        $hostRole = $scope['host_role_id'] ?? null;
        if (($scope['scope'] ?? null) !== self::Plan || ($scope['pin_node_id'] ?? null) !== $target->id
            || ($scope['caller_node_id'] ?? null) !== $caller->id || ($scope['worker_id'] ?? null) !== $worker
            || $target->id === $caller->id || $intent['control_node_id'] !== $worker
            || ($scope['worker_ip'] ?? null) !== $node->wireguard_ip
            || ! is_string($node->ssh_host_fingerprint) || ($scope['worker_fingerprint'] ?? null) !== $node->ssh_host_fingerprint
            || $node->status->value !== 'active' || $node->platform !== 'linux' || $node->user !== 'orbit'
            || ! is_int($swampRole) || ! is_int($hostRole) || $swamp !== [$swampRole]
            || $roles->get($swampRole) !== RoleName::Swamp
            || ! in_array($roles->get($hostRole), [RoleName::AppDev, RoleName::Vpn], true)
            || ($scope['path'] ?? null) !== '/home/orbit/.ssh/known_hosts' || ($scope['account'] ?? null) !== 'orbit'
            || ($scope['file_identity_verified'] ?? null) !== true || ($scope['exclusive_worker_and_repo'] ?? null) !== true
            || ($scope['native_writers_settled'] ?? null) !== true
            || ! is_int($deadline) || $deadline <= $now || $deadline > $now + 300_000
            || ! self::metadataValid($scope) || strlen($intent['known_hosts_content']) > 1_000_000
            || ! is_string($key) || strlen($key) !== SODIUM_CRYPTO_SIGN_SECRETKEYBYTES
            || ($scope['signer_sha256'] ?? null) !== hash('sha256', sodium_crypto_sign_publickey_from_secretkey($key))
            || ($scope['writer_watermark'] ?? null) !== ((clone $writers)->max('id') ?? 0)
            || $writers->where(static fn ($query) => $query->whereIn('status', OperationStatus::openValues())->orWhereNotNull('lock_key'))->exists()
            || ! app(RustEngineWorker::class)->supportsLocalPlan(self::Plan)
            || array_diff(['file.ensure', 'file.read'], app(EngineBus::class)->nodeTargetActions($worker)) !== []
            || array_diff(['file.ensure', 'file.read'], app(EngineBus::class)->nodeActions($worker)) !== []) {
            throw new ResourceOperationException('node.worker_known_hosts_unqualified', 'The worker publication scope is unavailable.', 409);
        }

        app(DirectOperation::class)->writer(self::Kind);
        $binding = array_intersect_key($scope, array_flip(['worker_id', 'group', 'uid', 'gid', 'previous_digest', 'signer_sha256', 'expires_ms']));
        $operation = $store->create(self::Kind, 'node', $worker, $worker, ['intent' => $intent, 'worker_known_hosts' => $binding],
            'node-pins', null, self::hold($worker), prepareNativeStart: false);
        foreach (['write-known-hosts' => 'file.ensure', 'verify-known-hosts' => 'file.read'] as $name => $action) {
            OperationEngineStep::query()->create(['operation_id' => $operation->id, 'name' => $name, 'node_id' => $worker,
                'action' => $action, 'target' => (string) $worker, 'after' => $action === 'file.read' ? ['write-known-hosts'] : [],
                'status' => 'pending', 'sends' => 0, 'budget_ms' => 60_000, 'resend_ms' => 10_000]);
        }
        $store->change($operation, ['state' => [...($operation->state ?? []), 'swamp_run_id' => EngineRun::runIdOf($operation->id), 'engine' => [
            'owner' => 'rust', 'plan' => self::Plan, 'admitted_ms' => $now, 'deadline_ms' => $deadline,
            'budget_seconds' => (int) ceil(($deadline - $now) / 1000), 'start_pending' => true,
        ]]]);
        DB::afterCommit(static function () use ($operation): void {
            try {
                app(MachineBus::class)->publishStart($operation->id);
            } catch (Throwable $exception) {
                report($exception);
            }
        });

        return $operation;
    }

    public static function assertWriterAvailable(string $kind): void
    {
        if (in_array($kind, self::Writers, true)
            && Operation::query()->where('kind', self::Kind)->where('lock_key', 'like', 'worker_known_hosts:%')->exists()) {
            throw new ResourceOperationException('operation.target_busy', 'A worker publication still owns its file.', 409);
        }
    }

    public function settle(int $id): void
    {
        DB::transaction(static function () use ($id): void {
            $operation = Operation::query()->lockForUpdate()->findOrFail($id);
            if (! self::owns($operation) || $operation->status->terminal()) {
                return;
            }
            $engine = ValidatedData::object(data_get($operation->state, 'engine'));
            $finished = $engine['finished_ms'] ?? null;
            if ($finished === null) {
                return;
            }
            $started = $engine['started_ms'] ?? null;
            $outcome = ValidatedData::object($engine['node_outcome'] ?? null);
            $status = ValidatedData::nullableString($outcome['status'] ?? null);
            if (! is_int($started) || ! is_int($finished) || $finished < $started
                || ! in_array($status, [OperationStatus::Succeeded->value, OperationStatus::Failed->value, OperationStatus::Cancelled->value], true)) {
                throw new RuntimeException('Invalid Node worker publication outcome.');
            }
            app(DirectOperation::class)->project($operation, [
                'run_id' => EngineRun::runIdOf($id), 'status' => $status,
                'started_at' => Carbon::createFromTimestampMs($started)->toIso8601ZuluString(),
                'finished_at' => Carbon::createFromTimestampMs($finished)->toIso8601ZuluString(),
                'error_code' => $outcome['error_code'] ?? null,
            ], ValidatedData::object($outcome['result'] ?? []));
        });
    }

    private static function hold(int $worker): string
    {
        return OperationStore::lockKey('worker_known_hosts', $worker);
    }

    /** @return array<string,mixed> */
    private static function readScope(string|false $file): array
    {
        if ($file === false || ! str_starts_with($file, '/') || is_link($file) || ! is_file($file)
            || (($mode = fileperms($file)) === false || ($mode & 0777) !== 0600) || fileowner($file) !== posix_geteuid()) {
            return [];
        }
        $text = file_get_contents($file, length: 4097);
        $value = is_string($text) && strlen($text) <= 4096 ? json_decode($text, true) : null;

        return is_array($value) ? $value : [];
    }

    /** @param array<string,mixed> $scope */
    private static function metadataValid(array $scope): bool
    {
        return is_int($scope['uid'] ?? null) && $scope['uid'] > 0 && $scope['uid'] <= 0xFFFFFFFF
            && is_int($scope['gid'] ?? null) && $scope['gid'] > 0 && $scope['gid'] <= 0xFFFFFFFF
            && is_string($scope['group'] ?? null) && preg_match('/\A[a-z_][a-z0-9_-]*\z/', $scope['group']) === 1
            && is_string($scope['previous_digest'] ?? null) && preg_match('/\A[a-f0-9]{64}\z/', $scope['previous_digest']) === 1;
    }
}
