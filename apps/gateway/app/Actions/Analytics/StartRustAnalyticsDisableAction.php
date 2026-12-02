<?php

declare(strict_types=1);

namespace App\Actions\Analytics;

use App\Domain\Operations\OperationIdempotency;
use App\Domain\Shared\ResourceOperationException;
use App\Infrastructure\Processes\CommandDeadline;
use App\Models\Instance;
use App\Models\Operation;
use Illuminate\Http\Client\ConnectionException;
use Illuminate\Http\Request;
use Illuminate\Support\Facades\DB;
use Illuminate\Support\Facades\Http;
use Illuminate\Support\Facades\Schema;

final readonly class StartRustAnalyticsDisableAction
{
    public const string Kind = 'analytics.disable';

    public function __construct(private OperationIdempotency $idempotency, private CommandDeadline $deadline) {}

    /** A null response leaves admission with PHP. */
    public function execute(Request $request, Instance $instance): ?Operation
    {
        $socket = config()->string('orbit.rust_analytics_disable_socket');
        $relay = config()->string('orbit.rust_engine_socket');
        if ($socket === '' || $relay === '' || @filetype($socket) !== 'socket'
            || $this->idempotency->parent(self::Kind) !== null || $request->all() !== []
            || ! in_array(trim($request->getContent()), ['', '{}', '[]'], true)) {
            return null;
        }
        $connection = DB::connection();
        if ($connection->getDriverName() !== 'sqlite' || $connection->transactionLevel() !== 0
            || ($database = realpath($connection->getDatabaseName())) === false
            || ! is_file($database) || ! Schema::hasTable('rust_firewall_notices')) {
            return null;
        }

        $headers = [
            'X-Orbit-Ingress-Peer' => $request->server->getString('REMOTE_ADDR'),
            'X-Orbit-Request-Id' => $request->attributes->getString('orbit.request_id'),
        ];
        if ($this->idempotency->kind === self::Kind && $this->idempotency->key !== null) {
            $headers['Idempotency-Key'] = $this->idempotency->key;
            $headers['X-Orbit-Ingress-Fingerprint'] = $this->idempotency->fingerprint;
        }

        try {
            $response = Http::withoutRedirecting()->connectTimeout(1)->timeout($this->deadline->cap(15))
                ->withOptions(['proxy' => '', 'curl' => [CURLOPT_UNIX_SOCKET_PATH => $socket]])
                ->withHeaders($headers)->acceptJson()->post('http://127.0.0.1/api/v1/analytics-disable-r2', [
                    'instance_id' => $instance->id,
                    'instance_node_id' => $instance->node_id,
                    'database' => $database,
                    'gateway' => base_path(),
                    'relay' => $relay,
                ]);
        } catch (ConnectionException) {
            throw $this->unavailable();
        }

        // This response can only be sent by the private handler before writing an admission.
        if ($response->noContent()) {
            return null;
        }
        $id = $response->json('data.id');
        if ($response->status() === 202 && is_int($id)) {
            return Operation::query()->findOrFail($id);
        }

        $error = $response->json('error');
        if (is_array($error) && is_string($error['code'] ?? null) && is_string($error['message'] ?? null)) {
            throw new ResourceOperationException($error['code'], $error['message'], $response->status(),
                details: is_array($error['details'] ?? null) ? $error['details'] : []);
        }

        throw $this->unavailable();
    }

    private function unavailable(): ResourceOperationException
    {
        return new ResourceOperationException('analytics.gateway_unavailable', 'The Gateway could not confirm Analytics Disable admission.', 503);
    }
}
