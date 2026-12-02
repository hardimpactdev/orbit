<?php

declare(strict_types=1);

use App\Domain\Broadcasting\RecordEventBroadcaster;
use App\Domain\Broadcasting\RecordEventType;
use App\Domain\Firewall\RouterLanIngressPolicy;
use App\Domain\Operations\DirectOperation;
use App\Domain\Operations\DirectOperationPrivateBindings;
use App\Domain\Operations\NodeWorkAdmission;
use App\Domain\Operations\OperationBroadcaster;
use App\Domain\Operations\OperationIdempotency;
use App\Domain\Operations\OperationVersions;
use App\Domain\Operations\RouteWriteNodes;
use App\Domain\Routes\NativeRoutePublicationArtifacts;
use App\Domain\Shared\ResourceOperationException;
use App\Infrastructure\Clusters\NativeClusterRouterOperationLock;
use App\Models\Node;
use App\Models\Operation;
use Illuminate\Support\Facades\DB;

/** R2 handoff for the isolated Swamp fixture. */
final class RouterUnsetCandidate
{
    private const string Kind = 'cluster.router_unset';

    private static function require(bool $valid): void
    {
        if (! $valid) {
            throw new ResourceOperationException('operation.writer_unavailable', 'Router writer could not settle the request.', 503);
        }
    }

    /** @param resource $stream */
    private static function exchange(mixed $stream, array $request): array
    {
        $frame = json_encode($request, JSON_THROW_ON_ERROR)."\n";
        self::require(fwrite($stream, $frame) === strlen($frame));
        $response = fgets($stream, 4096);
        self::require(is_string($response) && str_ends_with($response, "\n"));

        return json_decode($response, true, flags: JSON_THROW_ON_ERROR);
    }

    public static function run(NativeClusterRouterOperationLock $lock, int $cluster, ?string $requestId, Closure $capture): Operation
    {
        $db = DB::connection();
        $pdo = $db->getPdo();
        $path = getenv('DB_DATABASE');
        $store = stat($path);
        $main = array_values(array_filter($pdo->query('PRAGMA database_list')->fetchAll(PDO::FETCH_ASSOC),
            static fn (array $file): bool => $file['name'] === 'main'));
        self::require($cluster === 1 && $db->transactionLevel() === 0 && ! $pdo->inTransaction()
            && realpath($path) === $path && ($main[0]['file'] ?? null) === $path
            && $pdo->query('PRAGMA journal_mode')->fetchColumn() === 'wal'
            && $pdo->query('PRAGMA foreign_keys')->fetchColumn() === 1);
        $fdVerified = false;
        foreach (glob('/proc/self/fd/[0-9]*') as $fd) {
            $info = @file_get_contents('/proc/self/fdinfo/'.basename($fd));
            if (! is_string($info) || ! preg_match('/^flags:\s+([0-7]+)$/m', $info, $matches)
                || (octdec($matches[1]) & 3) !== 2 || @readlink($fd) !== $path) {
                continue;
            }
            $opened = stat($fd);
            $fdVerified = $opened['dev'] === $store['dev'] && $opened['ino'] === $store['ino'];
            if ($fdVerified) {
                break;
            }
        }
        self::require($fdVerified);
        $identity = app(OperationIdempotency::class);
        self::require($identity->kind === self::Kind && is_string($identity->key) && is_string($identity->fingerprint));
        $stream = stream_socket_client('unix://'.getenv('ORBIT_RUST_CLUSTER_ROUTER_UNSET_SOCKET'), timeout: 1);
        self::require(is_resource($stream));
        try {
            stream_set_timeout($stream, 14);
            $socket = socket_import_stream($stream);
            self::require(socket_sendmsg($socket, [
                'iov' => ['L'],
                'control' => [['level' => SOL_SOCKET, 'type' => SCM_RIGHTS, 'data' => [$lock->shareForRouterUnsetProof($cluster)]]],
            ], MSG_NOSIGNAL) === 1);
            $prepared = self::exchange($stream, [
                'cluster_id' => $cluster, 'assignment_id' => 4, 'request_id' => $requestId,
                'key' => $identity->key, 'fingerprint' => $identity->fingerprint,
                'store' => ['device' => (string) $store['dev'], 'inode' => (string) $store['ino']],
            ]);
            self::require($prepared === ['outcome' => 'ready']);

            $pdo->exec('PRAGMA query_only=ON');
            try {
                $pdo->exec('BEGIN DEFERRED');
                try {
                    [$root, $input] = $capture();
                    $apply = self::admit($root, $input);
                } finally {
                    $pdo->exec('ROLLBACK');
                }
            } catch (Throwable $failure) {
                self::require(self::exchange($stream, ['abort' => true]) === ['outcome' => 'declined']);
                throw $failure;
            } finally {
                $pdo->exec('PRAGMA query_only=OFF');
            }
            $reply = self::exchange($stream, $apply);
            if (($reply['outcome'] ?? null) === 'version_deprecated') {
                throw OperationVersions::deprecated();
            }
            if (($reply['outcome'] ?? null) === 'idempotency_conflict') {
                $identity->replay(self::Kind);
            }
            self::require(in_array($reply['outcome'] ?? null, ['created', 'replay'], true) && is_int($reply['id'] ?? null));
            if ($reply['outcome'] === 'created') {
                self::relay($reply['id']);
                file_put_contents(getenv('UNSET_EVIDENCE').'/rust-owner', "1\n", LOCK_EX | FILE_APPEND);
            }

            return Operation::query()->useWritePdo()->findOrFail($reply['id']);
        } finally {
            fclose($stream);
        }
    }

    /** Claim the committed snapshots before scheduling stock delivery. The caller still holds the Cluster flock. */
    private static function relay(int $operation): void
    {
        $notices = DB::transaction(static function () use ($operation): array {
            $batch = DB::table('rust_cluster_router_unset_notices')->where('operation_id', $operation)->first();
            self::require($batch !== null);
            $ids = [$batch->created_notice_id, $batch->updated_notice_id];
            $outbox = DB::table('rust_firewall_notices')->whereIn('id', $ids);
            $notices = (clone $outbox)->orderBy('id')->get()->all();
            self::require(count($notices) === 2);
            $outbox->delete();
            DB::table('rust_cluster_router_unset_notices')->where('operation_id', $operation)->delete();

            return $notices;
        });
        $broadcaster = app(RecordEventBroadcaster::class);
        foreach ($notices as $notice) {
            $type = RecordEventType::from($notice->type);
            $data = json_decode($notice->notice, true, flags: JSON_THROW_ON_ERROR);
            if ($type === RecordEventType::OperationUpdated) {
                $broadcaster->broadcast($type, $operation, $data, OperationBroadcaster::channel($operation));
            }
            $broadcaster->broadcast($type, $operation, $data);
        }
    }

    private static function admit(int $root, array $input): array
    {
        $direct = app(DirectOperation::class);
        $direct->writer(self::Kind);
        $version = OperationVersions::admit(self::Kind);
        $definition = $direct->definition(self::Kind, $version);
        self::require($version === 1 && $definition !== null && $direct->childVersions(self::Kind, $version) === []
            && app(NodeWorkAdmission::class)->check(self::Kind, $root, $input) === []
            && app(RouterLanIngressPolicy::class)->eligibleSources(Node::query()->findOrFail($root)) === []
            && $input['assignment_ids'] === [4] && $input['cluster_router_plan']['check_nodes'] === []
            && $input['certificates'] === [] && $input['cluster_router']['old_nodes'][0]['firewall']['rules'] === []);
        $fields = array_values(array_unique([...array_keys($definition['private_material'] ?? []), ...array_keys($definition['secret_outputs'] ?? [])]));
        app(DirectOperationPrivateBindings::class)->assertAdmission($input, $fields, $root);
        foreach ($input['renders'] as $render) {
            self::require($render['before'] === $render['prepared'] && $render['prepared'] === $render['caddy']
                && json_encode($render['dns'], JSON_THROW_ON_ERROR) === json_encode($render['dns_before'], JSON_THROW_ON_ERROR));
        }
        foreach (['forward', 'restore'] as $direction) {
            $stage = $input['route_mutations'][$direction];
            foreach (['prepare_certificates', 'certificates', 'cleanup', 'routes', 'url_writes'] as $key) {
                self::require($stage[$key] === []);
            }
            foreach ($stage['publications'] as $entry) {
                $decoded = NativeRoutePublicationArtifacts::resolve($input['route_mutations']['artifacts'], $entry);
                $before = json_encode($decoded['before'], JSON_THROW_ON_ERROR);
                foreach (['prepared', 'withdrawn', 'after'] as $state) {
                    self::require(json_encode($decoded[$state], JSON_THROW_ON_ERROR) === $before);
                }
            }
            foreach (['lan', 'retire_lan'] as $key) {
                foreach ($stage[$key] as $entry) {
                    self::require($entry['rules'] === []);
                }
            }
        }

        return [
            'root' => $root, 'version' => $version, 'input_json' => json_encode($input, JSON_THROW_ON_ERROR),
            'write_nodes' => RouteWriteNodes::of($input),
        ];
    }
}
