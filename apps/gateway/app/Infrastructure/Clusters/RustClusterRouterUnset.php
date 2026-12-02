<?php

declare(strict_types=1);

namespace App\Infrastructure\Clusters;

use App\Domain\Clusters\ClusterRouterOperationLock;
use App\Domain\Clusters\ClusterState;
use App\Domain\Firewall\RouterLanIngressPolicy;
use App\Domain\Operations\DirectOperation;
use App\Domain\Operations\DirectOperationPrivateBindings;
use App\Domain\Operations\OperationIdempotency;
use App\Domain\Operations\OperationStatus;
use App\Domain\Operations\OperationVersions;
use App\Domain\Operations\RouteWriteNodes;
use App\Domain\Routes\RouteExecutionProof;
use App\Domain\Shared\ResourceOperationException;
use App\Infrastructure\Engine\RustFirewallNotices;
use App\Infrastructure\Engine\WritableGatewayStore;
use App\Infrastructure\Processes\PrivateUnixDescriptorExchange;
use App\Jobs\Operations\ReconcileSwampOperations;
use App\Models\Cluster;
use App\Models\NodeRole;
use App\Models\Operation;
use Closure;
use Illuminate\Database\Connection;
use Illuminate\Support\Facades\DB;
use RuntimeException;
use Throwable;

/** An isolated record-only Unset. PHP reads within the Rust writer's reservation. */
final readonly class RustClusterRouterUnset
{
    public const string Kind = 'cluster.router_unset';

    public function __construct(
        private OperationIdempotency $keys,
        private PrivateUnixDescriptorExchange $exchange,
        private ClusterRouterOperationLock $lock,
        private RustFirewallNotices $notices,
    ) {}

    /** @param Closure(): array{Cluster,int,array<string,mixed>} $capture */
    public function attempt(Cluster $cluster, ?string $requestId, Closure $capture): ?Operation
    {
        $socket = config()->string('orbit.rust_cluster_router_unset.socket');
        if ($socket === '' || ! function_exists('socket_sendmsg') || ! $this->lock instanceof NativeClusterRouterOperationLock || $requestId === null
            || $this->keys->kind !== self::Kind || $this->keys->key === null || $this->keys->fingerprint === null
            || $this->keys->parent(self::Kind) !== null || ($assignment = $this->scope($cluster->id)) === null) {
            return null;
        }
        $connection = $cluster->getConnection();
        $store = WritableGatewayStore::identity($connection, config()->string('orbit.rust_cluster_router_unset.store'));
        if ($store === null || $connection->scalar('PRAGMA journal_mode', useReadPdo: false) !== 'wal'
            || $connection->scalar('PRAGMA foreign_keys', useReadPdo: false) !== 1) {
            return null;
        }

        $refusal = null;
        try {
            $reply = $this->exchange->reserve($socket, $this->lock->share($cluster->id), [
                'cluster_id' => $cluster->id, 'assignment_id' => $assignment, 'request_id' => $requestId,
                'key' => $this->keys->key, 'fingerprint' => $this->keys->fingerprint, 'store' => $store,
            ], function () use ($capture, $connection, $assignment, &$refusal): ?array {
                try {
                    return $this->snapshot($connection, $capture, $assignment);
                } catch (Throwable $failure) {
                    $refusal = $failure;

                    return null;
                }
            });
        } catch (RuntimeException $error) {
            throw self::unavailable($error);
        }
        if ($refusal !== null) {
            throw $refusal;
        }
        $outcome = $reply['outcome'] ?? null;
        if ($outcome === 'declined') {
            return null;
        }
        $id = $reply['id'] ?? null;
        if (! in_array($outcome, ['created', 'replay'], true) || ! is_int($id) || $id <= 0) {
            throw match ($outcome) {
                'idempotency_conflict' => new ResourceOperationException('operation.idempotency_conflict', 'This operation kind already has the Idempotency-Key with another target or input.', 409),
                'version_deprecated' => OperationVersions::deprecated(),
                default => self::unavailable(),
            };
        }
        $operation = Operation::query()->useWritePdo()->find($id);
        if ($operation === null || $operation->kind !== self::Kind || $operation->target_id !== $cluster->id
            || ($outcome === 'created' && ($operation->status !== OperationStatus::Succeeded || $operation->sequence !== 2))) {
            throw self::unavailable();
        }
        if ($outcome === 'created') {
            try {
                $this->notices->clusterRouterUnset($id, $cluster->id);
            } catch (Throwable $failure) {
                report($failure);
            }
        }

        return $operation;
    }

    /** @param Closure(): array{Cluster,int,array<string,mixed>} $capture
     * @return array{root:int,version:int,input_json:string,write_nodes:list<int>}|null
     */
    private function snapshot(Connection $connection, Closure $capture, int $assignment): ?array
    {
        $pdo = $connection->getPdo();
        if ($pdo->inTransaction()) {
            throw self::unavailable();
        }
        $prior = $connection->scalar('PRAGMA query_only', useReadPdo: false);
        if ($prior !== 0 && $prior !== 1) {
            throw self::unavailable();
        }
        $pdo->exec('PRAGMA query_only = ON');
        try {
            $pdo->exec('BEGIN DEFERRED');
            try {
                [$cluster, $root, $input] = $capture();
                if (! $this->eligible($cluster, $root, $assignment, $input)) {
                    return null;
                }
                $direct = app(DirectOperation::class);
                $direct->writer(self::Kind);
                $version = OperationVersions::admit(self::Kind);
                if ($version !== 1 || $direct->childVersions(self::Kind, $version) !== []) {
                    return null;
                }
                app(DirectOperationPrivateBindings::class)->assertAdmission($input, [], $root);

                return [
                    'root' => $root, 'version' => $version, 'input_json' => json_encode($input, JSON_THROW_ON_ERROR),
                    'write_nodes' => RouteWriteNodes::of($input),
                ];
            } finally {
                $pdo->exec('ROLLBACK');
            }
        } finally {
            $pdo->exec($prior === 1 ? 'PRAGMA query_only = ON' : 'PRAGMA query_only = OFF');
        }
    }

    /** @param array<string,mixed> $input */
    private function eligible(Cluster $cluster, int $root, int $assignment, array $input): bool
    {
        if ($cluster->state !== ClusterState::Inactive || $cluster->tld !== null || $input['assignment_ids'] !== [$assignment]
            || ReconcileSwampOperations::open([self::Kind, 'cluster.router_set', 'node.role_remove'], includeReleasedTimeouts: true)->exists()
            || DB::table('route_publication_holds')->exists() || DB::table('route_withdrawal_holds')->exists()) {
            return false;
        }
        $row = NodeRole::query()->with('node')->whereKey($assignment)->where('status', 'active')->whereNull('failed_step')->whereNull('error_code')->first();
        if ($row === null || $row->node_id !== $root || $row->node->cluster_id !== $cluster->id
            || app(RouterLanIngressPolicy::class)->eligibleSources($row->node) !== []) {
            return false;
        }
        foreach (['check_nodes', 'retire_nodes', 'cleanup', 'leaves', 'lan_remove'] as $name) {
            if (data_get($input, 'cluster_router_plan.'.$name) !== []) {
                return false;
            }
        }
        if ($input['certificates'] !== [] || data_get($input, 'cluster_router.route_ids') !== []
            || data_get($input, 'cluster_router.old_nodes.0.certificate_scopes') !== []
            || data_get($input, 'cluster_router.old_nodes.0.firewall.rules') !== []) {
            return false;
        }
        foreach (['forward', 'restore'] as $direction) {
            $phase = data_get($input, 'route_mutations.'.$direction);
            foreach (['routes', 'certificates', 'prepare_certificates', 'url_writes', 'cleanup'] as $name) {
                if (data_get($phase, $name) !== []) {
                    return false;
                }
            }
            foreach (['lan', 'retire_lan'] as $name) {
                foreach (RouteExecutionProof::objects(data_get($phase, $name)) as $node) {
                    if ($node['rules'] !== []) {
                        return false;
                    }
                }
            }
            foreach (RouteExecutionProof::objects(data_get($phase, 'publications')) as $publication) {
                if ($publication['before'] !== $publication['prepared'] || $publication['before'] !== $publication['withdrawn']
                    || $publication['before'] !== $publication['after']) {
                    return false;
                }
            }
        }
        $renders = $input['renders'];
        if (! is_array($renders)) {
            return false;
        }
        foreach ($renders as $render) {
            if (! is_array($render) || $render['before'] !== $render['prepared'] || $render['before'] !== $render['caddy']
                || json_encode($render['dns'], JSON_THROW_ON_ERROR) !== json_encode($render['dns_before'], JSON_THROW_ON_ERROR)) {
                return false;
            }
        }

        return true;
    }

    private function scope(int $cluster): ?int
    {
        $path = config()->string('orbit.rust_cluster_router_unset.scope_file');
        $mode = $path !== '' && ! is_link($path) && is_file($path) ? fileperms($path) : false;
        $raw = $mode !== false && ($mode & 0077) === 0 ? @file_get_contents($path, length: 4097) : false;
        $scope = is_string($raw) && strlen($raw) <= 4096 ? json_decode($raw, true) : null;
        if (! is_array($scope) || ($scope['cluster_id'] ?? null) !== $cluster || ($scope['exclusive_fixture'] ?? null) !== true
            || ($scope['managed_resources_clean'] ?? null) !== true || ! is_int($scope['assignment_id'] ?? null) || $scope['assignment_id'] < 1) {
            return null;
        }

        return $scope['assignment_id'];
    }

    private static function unavailable(?RuntimeException $previous = null): ResourceOperationException
    {
        return new ResourceOperationException('cluster.router_writer_unavailable', 'The Gateway could not verify the Router clear. Retry with the same Idempotency-Key.', 503, $previous);
    }
}
