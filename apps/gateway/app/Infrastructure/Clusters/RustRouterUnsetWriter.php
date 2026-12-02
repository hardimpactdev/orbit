<?php

declare(strict_types=1);

namespace App\Infrastructure\Clusters;

use App\Domain\Broadcasting\RecordEventBroadcaster;
use App\Domain\Clusters\ClusterRouterOperationLock;
use App\Domain\Clusters\ClusterState;
use App\Domain\Firewall\RouterLanIngressPolicy;
use App\Domain\Nodes\RoleName;
use App\Domain\Operations\DirectOperation;
use App\Domain\Operations\DirectOperationPrivateBindings;
use App\Domain\Operations\NodeWorkAdmission;
use App\Domain\Operations\OperationIdempotency;
use App\Domain\Operations\OperationVersions;
use App\Domain\Operations\RouteWriteNodes;
use App\Domain\Routes\NativeRoutePublicationArtifacts;
use App\Domain\Routes\RouteExecutionProof;
use App\Domain\Shared\LifecycleStatus;
use App\Domain\Shared\ResourceOperationException;
use App\Infrastructure\Engine\RustRouterUnsetNotices;
use App\Models\Cluster;
use App\Models\Node;
use App\Models\NodeRole;
use App\Models\Operation;
use App\Models\Route;
use App\Support\ValidatedData;
use Closure;
use Illuminate\Support\Facades\DB;
use PDOStatement;
use Throwable;

/** Hands the Cluster lock and record-only admission to the local SQLite writer. */
final readonly class RustRouterUnsetWriter
{
    private const string Kind = 'cluster.router_unset';

    /** @phpstan-assert true $valid */
    private static function require(bool $valid): void
    {
        if (! $valid) {
            throw new ResourceOperationException('operation.writer_unavailable', 'Router writer could not settle the request.', 503);
        }
    }

    /**
     * @param  resource  $stream
     * @param  array<string, mixed>  $request
     * @return array<string, mixed>
     */
    private static function exchange(mixed $stream, array $request): array
    {
        $frame = json_encode($request, JSON_THROW_ON_ERROR)."\n";
        self::require(fwrite($stream, $frame) === strlen($frame));
        $response = fgets($stream, 4096);
        self::require(is_string($response) && str_ends_with($response, "\n"));

        return ValidatedData::object(json_decode($response, true, flags: JSON_THROW_ON_ERROR));
    }

    /** @param Closure(): array{int, array<string, mixed>} $capture */
    public function select(ClusterRouterOperationLock $lock, int $clusterId, ?string $requestId, Closure $capture): ?Operation
    {
        $socket = config()->string('orbit.rust_cluster_router_unset_socket');
        $identity = app(OperationIdempotency::class);
        if ($socket === '' || ! function_exists('socket_sendmsg') || ! $lock instanceof NativeClusterRouterOperationLock
            || $identity->kind !== self::Kind || $identity->key === null || $identity->fingerprint === null
            || $identity->parent(self::Kind) !== null || ! is_string($requestId)
            || DB::connection()->getDriverName() !== 'sqlite' || DB::transactionLevel() !== 0) {
            return null;
        }
        $cluster = Cluster::query()->findOrFail($clusterId);
        if ($cluster->state !== ClusterState::Inactive || $cluster->tld !== null
            || Route::query()->where('cluster_id', $clusterId)->exists()) {
            return null;
        }
        $assignments = NodeRole::query()->where('cluster_id', $clusterId)->where('role', RoleName::Router)->get();
        if ($assignments->count() !== 1) {
            return null;
        }
        $assignment = $assignments->first();
        if ($assignment === null || $assignment->status !== LifecycleStatus::Active || $assignment->failed_step !== null || $assignment->error_code !== null
            || ! Node::query()->whereKey($assignment->node_id)->where('cluster_id', $clusterId)->where('status', LifecycleStatus::Active)->exists()) {
            return null;
        }

        return $this->run($lock, $clusterId, $assignment->id, $requestId, $socket, $capture);
    }

    /** @param Closure(): array{int, array<string, mixed>} $capture */
    private function run(NativeClusterRouterOperationLock $lock, int $cluster, int $assignment, string $requestId, string $socketPath, Closure $capture): ?Operation
    {
        $db = DB::connection();
        $pdo = $db->getPdo();
        $path = $db->getDatabaseName();
        clearstatcache(true, $path);
        $store = is_file($path) ? stat($path) : false;
        $query = static function (string $sql) use ($pdo): PDOStatement {
            $statement = $pdo->query($sql);
            self::require($statement !== false);

            return $statement;
        };
        self::require($store !== false);
        self::require(! $pdo->inTransaction() && realpath($path) === $path
            && $query("SELECT file FROM pragma_database_list WHERE name = 'main'")->fetchColumn() === $path
            && $query('PRAGMA journal_mode')->fetchColumn() === 'wal'
            && $query('PRAGMA foreign_keys')->fetchColumn() === 1);
        $fdVerified = false;
        foreach (glob('/proc/self/fd/[0-9]*') ?: [] as $fd) {
            $info = @file_get_contents('/proc/self/fdinfo/'.basename($fd));
            if (! is_string($info) || ! preg_match('/^flags:\s+([0-7]+)$/m', $info, $matches)
                || (octdec($matches[1]) & 3) !== 2 || @readlink($fd) !== $path) {
                continue;
            }
            $opened = @stat($fd);
            $fdVerified = $opened !== false && $opened['dev'] === $store['dev'] && $opened['ino'] === $store['ino'];
            if ($fdVerified) {
                break;
            }
        }
        self::require($fdVerified);
        $identity = app(OperationIdempotency::class);
        self::require($identity->kind === self::Kind && is_string($identity->key) && is_string($identity->fingerprint));
        $stream = @stream_socket_client('unix://'.$socketPath, timeout: 1);
        self::require(is_resource($stream));
        try {
            stream_set_timeout($stream, 14);
            $socket = socket_import_stream($stream);
            self::require($socket !== false);
            self::require(socket_sendmsg($socket, [
                'iov' => ['L'],
                'control' => [['level' => SOL_SOCKET, 'type' => SCM_RIGHTS, 'data' => [$lock->share($cluster)]]],
            ], MSG_NOSIGNAL) === 1);
            $prepared = self::exchange($stream, [
                'cluster_id' => $cluster, 'assignment_id' => $assignment, 'request_id' => $requestId,
                'key' => $identity->key, 'fingerprint' => $identity->fingerprint,
                'store' => ['device' => (string) $store['dev'], 'inode' => (string) $store['ino']],
            ]);
            self::require($prepared === ['outcome' => 'ready']);

            $pdo->exec('PRAGMA query_only=ON');
            try {
                $pdo->exec('BEGIN DEFERRED');
                try {
                    [$root, $input] = $capture();
                    $apply = self::admit($root, $input, $assignment);
                } finally {
                    $pdo->exec('ROLLBACK');
                }
            } catch (Throwable $failure) {
                self::require(self::exchange($stream, ['abort' => true]) === ['outcome' => 'declined']);
                throw $failure;
            } finally {
                $pdo->exec('PRAGMA query_only=OFF');
            }
            if ($apply === null) {
                self::require(self::exchange($stream, ['abort' => true]) === ['outcome' => 'declined']);

                return null;
            }
            $reply = self::exchange($stream, $apply);
            if (($reply['outcome'] ?? null) === 'version_deprecated') {
                throw OperationVersions::deprecated();
            }
            if (($reply['outcome'] ?? null) === 'idempotency_conflict') {
                $identity->replay(self::Kind);
            }
            $id = $reply['id'] ?? null;
            self::require(is_int($id) && in_array($reply['outcome'] ?? null, ['created', 'replay'], true));
            if ($reply['outcome'] === 'created') {
                app(RecordEventBroadcaster::class)->afterCommit(static fn () => app(RustRouterUnsetNotices::class)->relay($id));
            }

            return Operation::query()->useWritePdo()->findOrFail($id);
        } finally {
            fclose($stream);
        }
    }

    /**
     * @param  array<string, mixed>  $input
     * @return array{root: int, version: int, input_json: string, write_nodes: list<int>}|null
     */
    private static function admit(int $root, array $input, int $assignment): ?array
    {
        $direct = app(DirectOperation::class);
        $direct->writer(self::Kind);
        $version = OperationVersions::admit(self::Kind);
        $definition = $direct->definition(self::Kind, $version);
        if (! ($version === 1 && $definition !== null && $direct->childVersions(self::Kind, $version) === []
            && app(NodeWorkAdmission::class)->check(self::Kind, $root, $input) === []
            && app(RouterLanIngressPolicy::class)->eligibleSources(Node::query()->findOrFail($root)) === []
            && $input['assignment_ids'] === [$assignment] && data_get($input, 'cluster_router_plan.check_nodes') === []
            && $input['certificates'] === [] && data_get($input, 'cluster_router.old_nodes.0.firewall.rules') === [])) {
            return null;
        }
        $fields = array_values(array_unique([...array_keys($definition['private_material'] ?? []), ...array_keys($definition['secret_outputs'] ?? [])]));
        app(DirectOperationPrivateBindings::class)->assertAdmission($input, $fields, $root);
        $renders = $input['renders'];
        foreach (is_array($renders) ? $renders : [] as $value) {
            $render = ValidatedData::object($value);
            if (! ($render['before'] === $render['prepared'] && $render['prepared'] === $render['caddy']
                && json_encode($render['dns'], JSON_THROW_ON_ERROR) === json_encode($render['dns_before'], JSON_THROW_ON_ERROR))) {
                return null;
            }
        }
        $mutations = ValidatedData::object($input['route_mutations']);
        $artifacts = ValidatedData::object($mutations['artifacts']);
        foreach (['forward', 'restore'] as $direction) {
            $stage = ValidatedData::object($mutations[$direction]);
            foreach (['prepare_certificates', 'certificates', 'cleanup', 'routes', 'url_writes'] as $key) {
                if ($stage[$key] !== []) {
                    return null;
                }
            }
            foreach (RouteExecutionProof::objects($stage['publications']) as $entry) {
                $decoded = NativeRoutePublicationArtifacts::resolve($artifacts, $entry);
                $before = json_encode($decoded['before'], JSON_THROW_ON_ERROR);
                foreach (['prepared', 'withdrawn', 'after'] as $state) {
                    if (json_encode($decoded[$state], JSON_THROW_ON_ERROR) !== $before) {
                        return null;
                    }
                }
            }
            foreach (['lan', 'retire_lan'] as $key) {
                foreach (RouteExecutionProof::objects($stage[$key]) as $entry) {
                    if ($entry['rules'] !== []) {
                        return null;
                    }
                }
            }
        }

        return [
            'root' => $root, 'version' => $version, 'input_json' => json_encode($input, JSON_THROW_ON_ERROR),
            'write_nodes' => RouteWriteNodes::of($input),
        ];
    }
}
