<?php

declare(strict_types=1);

namespace App\Infrastructure\Tasks;

use App\Domain\Nodes\SwampNode;
use App\Domain\Operations\DirectOperation;
use App\Domain\Operations\OperationIdempotency;
use App\Domain\Operations\OperationStatus;
use App\Domain\Operations\OperationVersions;
use App\Domain\Shared\ResourceOperationException;
use App\Infrastructure\Engine\RustFirewallNotices;
use App\Infrastructure\Processes\PrivateUnixDescriptorExchange;
use App\Models\Operation;
use App\Models\Task;
use Illuminate\Support\Facades\Schema;
use RuntimeException;

/** The qualified public ending path, called under the PHP execution lock before cancelOpen. */
final readonly class RustTaskCancel
{
    private const string Kind = 'tasks.cancel';

    public function __construct(
        private OperationIdempotency $keys,
        private PrivateUnixDescriptorExchange $exchange,
        private RustFirewallNotices $notices,
    ) {}

    public function record(Task $group, string $caller, string $requestId, string $peer, NativeTaskExecutionLock $execution): ?Operation
    {
        $socket = config()->string('orbit.tasks.rust_cancel_socket');
        $projectId = $group->project_id;
        $key = $this->keys->key;
        $fingerprint = $this->keys->fingerprint;
        if ($socket === '' || ! function_exists('socket_sendmsg') || config()->string('orbit.rust_engine_socket') === ''
            || $this->keys->kind !== self::Kind || $key === null || $fingerprint === null || $projectId === null
            || (OperationVersions::policies()[self::Kind]['current'] ?? 1) !== 1
            || ! Schema::hasTable('rust_task_cancel_effects')) {
            return null;
        }
        $store = $this->store($group);
        if ($store === null) {
            return null;
        }
        $sql = file_get_contents(resource_path('tasks/cancel-qualification.sql'));
        if ($sql === false || (int) $group->getConnection()->scalar($sql, [$group->id, $projectId], useReadPdo: false) !== 1) {
            return null;
        }

        // The record path uses the configured Swamp Node even for work settled entirely in SQLite.
        $node = SwampNode::id();
        app(DirectOperation::class)->writer(self::Kind);
        $version = OperationVersions::admit(self::Kind);
        if ($this->keys->parent(self::Kind) !== null || app(DirectOperation::class)->childVersions(self::Kind, $version) !== []) {
            return null;
        }

        try {
            $reply = $this->exchange->request($socket, $execution->share($group->id), [
                'group_id' => $group->id, 'project_id' => $projectId, 'node_id' => $node, 'version' => $version,
                'caller' => $caller, 'request_id' => $requestId, 'peer' => $peer,
                'key' => $key, 'fingerprint' => $fingerprint, 'store' => $store,
            ]);
        } catch (RuntimeException $error) {
            throw self::unavailable($error);
        }

        $outcome = $reply['outcome'] ?? null;
        $id = $reply['id'] ?? null;
        if (! in_array($outcome, ['created', 'replay'], true) || ! is_int($id) || $id <= 0) {
            throw match ($outcome) {
                'idempotency_conflict' => new ResourceOperationException('operation.idempotency_conflict', 'This operation kind already has the Idempotency-Key with another target or input.', 409),
                'version_deprecated' => OperationVersions::deprecated(),
                'scope_changed' => new ResourceOperationException('tasks.cancel_scope_changed', 'Task cancellation qualification changed during admission.', 409),
                default => self::unavailable(),
            };
        }
        $operation = Operation::query()->useWritePdo()->find($id);
        if ($operation === null || ($outcome === 'created' && ($operation->kind !== self::Kind || $operation->target_id !== $group->id
            || $operation->status !== OperationStatus::Succeeded || $operation->sequence !== 2
            || ($operation->state['task_cancel_writer'] ?? null) !== 'rust'))) {
            throw self::unavailable();
        }
        if ($outcome === 'created') {
            $this->notices->taskCancel($id, $group->id, live: true);
        }

        return $operation;
    }

    /** @return array{device: string, inode: string}|null */
    private function store(Task $group): ?array
    {
        $connection = $group->getConnection();
        $path = $connection->getDatabaseName();
        if ($connection !== (new Operation)->getConnection() || $connection->getDriverName() !== 'sqlite'
            || $connection->getRawReadPdo() !== null || $connection->transactionLevel() !== 0 || ! str_starts_with($path, '/')) {
            return null;
        }
        clearstatcache(true, $path);
        $configured = @stat($path);
        if ($configured === false || ($configured['mode'] & 0170000) !== 0100000 || realpath($path) !== $path
            || $configured['ino'] <= 0 || config()->string('orbit.tasks.rust_cancel_store') !== $configured['dev'].':'.$configured['ino']) {
            return null;
        }

        // Query the actual write PDO's main filename. Under the stable-file pin it must have a writable descriptor for that inode.
        foreach ($connection->selectFromWriteConnection('PRAGMA database_list') as $database) {
            if (($database->name ?? null) === 'main' && ($database->file ?? null) === $path) {
                foreach (glob('/proc/self/fd/[0-9]*') ?: [] as $descriptor) {
                    if (@readlink($descriptor) !== $path) {
                        continue;
                    }
                    $opened = @stat($descriptor);
                    $info = @file_get_contents('/proc/self/fdinfo/'.basename($descriptor));
                    if ($opened !== false && $opened['dev'] === $configured['dev'] && $opened['ino'] === $configured['ino']
                        && is_string($info) && preg_match('/^flags:\s+([0-7]+)$/m', $info, $flags) === 1 && (octdec($flags[1]) & 3) === 2) {
                        return ['device' => (string) $opened['dev'], 'inode' => (string) $opened['ino']];
                    }
                }
            }
        }

        return null;
    }

    private static function unavailable(?RuntimeException $previous = null): ResourceOperationException
    {
        return new ResourceOperationException('tasks.cancel_writer_unavailable', 'The Gateway could not verify the Task cancellation writer result.', 503, $previous);
    }
}
