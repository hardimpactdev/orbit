<?php

declare(strict_types=1);

namespace App\Domain\Instances;

use App\Domain\DatabaseConnections\DatabaseDriver;
use App\Domain\Operations\OperationStatus;
use App\Domain\Shared\ResourceOperationException;
use App\Infrastructure\Engine\RustEngineWorker;
use App\Infrastructure\Engine\RustReceiptPlan;
use App\Infrastructure\Processes\DockerProcessRenderer;
use App\Models\DatabaseServer;
use App\Models\Node;
use App\Models\Operation;
use App\Support\ValidatedData;
use Illuminate\Http\Client\ConnectionException;
use Illuminate\Support\Facades\DB;
use Illuminate\Support\Facades\Http;

/** Qualifies and binds the Rust receipt plan inside stock restore admission. */
final readonly class RustInstanceRestore
{
    public const string Kind = 'instance.restore';

    public function __construct(private RustEngineWorker $worker, private RustReceiptPlan $receipts,
        private DockerProcessRenderer $docker) {}

    /** @param array<string,mixed> $input
     * @return array<string,mixed>|null
     */
    public function capture(array $input): ?array
    {
        if (! RustInstanceAdmission::selected('instance:restore')
            || ! in_array(self::Kind, config()->array('orbit.rust_receipt_plans'), true)
            || ! $this->worker->supportsLocalPlan(self::Kind.'.r1')
            || $input['route_secrets'] !== []) {
            return null;
        }
        $servers = [];
        $rows = $input['servers'] ?? null;
        if (! is_array($rows)) {
            return null;
        }
        foreach ($rows as $item) {
            $row = ValidatedData::object($item);
            $server = DatabaseServer::query()->with('process')->find(ValidatedData::integer($row['server_id']));
            $process = $server?->process;
            if ($server === null || $process === null || $server->driver !== DatabaseDriver::Pgsql
                || $server->node_id !== $row['node_id'] || $process->owner_type !== Node::class
                || $process->owner_id !== $server->node_id || $this->docker->containerName($process) !== $row['container']
                || ! is_string($image = $process->runtime_config['image'] ?? null)) {
                return null;
            }
            $servers[] = [...$row, 'process_id' => $process->id, 'image' => $image];
        }

        return ['servers' => $servers];
    }

    /** @param array<string,mixed> $input
     * @return array<string,array<string,mixed>>|null
     */
    public function steps(array $input): ?array
    {
        try {
            $reply = Http::withoutRedirecting()->connectTimeout(1)->timeout(5)
                ->withOptions(['proxy' => '', 'curl' => [CURLOPT_UNIX_SOCKET_PATH => config()->string('orbit.rust_engine_socket')]])
                ->acceptJson()->post('http://127.0.0.1/engine/instance-restore-plan', [
                    'instance_id' => $input['instance_id'], 'route_id' => $input['route_id'],
                    'route_create' => $input['route_create'], 'rust_restore' => $input['rust_restore'],
                ]);
        } catch (ConnectionException) {
            throw self::unavailable();
        }
        if ($reply->status() === 412) {
            return null;
        }
        $rows = $reply->json('steps');
        if (! $reply->ok() || ! is_array($rows) || $rows === []) {
            throw self::unavailable();
        }
        $steps = [];
        foreach ($rows as $row) {
            if (! is_array($row) || ! is_string($row['name'] ?? null)
                || ! is_int($row['node'] ?? null) || ! is_string($row['action'] ?? null)
                || ! is_string($row['target'] ?? null) || ! is_array($row['after'] ?? null)
                || ! is_int($row['budget_ms'] ?? null) || ! is_int($row['resend_ms'] ?? null)
                || ! in_array($row['mode'] ?? null, ['local', 'read', 'output', 'applied'], true)) {
                throw self::unavailable();
            }
            $steps[$row['name']] = [...$row, 'restore' => $row['mode'], 'input' => (object) []];
        }

        return $steps;
    }

    /** @param array<string,array<string,mixed>> $steps */
    public function bind(Operation $operation, array $steps): void
    {
        $this->receipts->bind($operation, $steps);
    }

    public function promote(Operation $operation): void
    {
        DB::transaction(function () use ($operation): void {
            $current = Operation::query()->lockForUpdate()->findOrFail($operation->id);
            if ($current->status !== OperationStatus::Queued || isset($current->state['swamp_run_id'])) {
                return;
            }
            $steps = $this->steps($current->input) ?? throw self::unavailable();
            $this->receipts->bind($current, $steps, promoted: true);
        });
    }

    private static function unavailable(): ResourceOperationException
    {
        return new ResourceOperationException('instance.restore_worker_unavailable', 'The Gateway could not bind the restore plan.', 503);
    }
}
