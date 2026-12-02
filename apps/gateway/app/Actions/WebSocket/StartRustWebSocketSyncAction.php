<?php

declare(strict_types=1);

namespace App\Actions\WebSocket;

use App\Domain\Operations\OperationIdempotency;
use App\Domain\Operations\OperationVersions;
use App\Domain\Shared\ResourceOperationException;
use App\Http\Requests\WebSocket\WebSocketChangeRequest;
use App\Infrastructure\Processes\CommandDeadline;
use Illuminate\Http\Client\ConnectionException;
use Illuminate\Support\Facades\Http;
use Illuminate\Support\Facades\Schema;
use RuntimeException;

final readonly class StartRustWebSocketSyncAction
{
    private const string Kind = 'websocket.sync';

    public function __construct(private OperationIdempotency $idempotency, private CommandDeadline $deadline) {}

    /** @return array<string, mixed> */
    public function execute(WebSocketChangeRequest $request, int $actorId, string $socket): array
    {
        if (config()->string('orbit.rust_engine_socket') === '' || ! Schema::hasTable('rust_firewall_notices')) {
            throw $this->unavailable();
        }

        $headers = [
            'X-Orbit-Ingress-Peer' => $request->server->getString('REMOTE_ADDR'),
            'X-Orbit-Request-Id' => $request->attributes->getString('orbit.request_id'),
        ];
        if ($this->idempotency->kind === self::Kind && $this->idempotency->key !== null) {
            $headers['Idempotency-Key'] = $this->idempotency->key;
            $headers['X-Orbit-Ingress-Fingerprint'] = $this->idempotency->fingerprint;
        }
        $policy = OperationVersions::policies()[self::Kind] ?? null;
        $version = $policy['current'] ?? 1;

        try {
            $response = Http::withoutRedirecting()->connectTimeout(1)->timeout($this->deadline->cap(15))
                ->withOptions(['proxy' => '', 'curl' => [CURLOPT_UNIX_SOCKET_PATH => $socket]])
                ->withHeaders($headers)->acceptJson()->post('http://127.0.0.1/api/v1/websocket-sync', [
                    'actor_node_id' => $actorId,
                    'registry_key' => $request->operationKey(),
                    'operation_version' => $version,
                    'version_deprecated' => in_array($version, $policy['deprecated'] ?? [], true),
                ]);
        } catch (ConnectionException) {
            throw $this->unavailable();
        }

        if ($response->status() !== 202) {
            throw match ($response->json('error.code')) {
                'operation.version_deprecated' => OperationVersions::deprecated(),
                'operation.idempotency_conflict' => new ResourceOperationException('operation.idempotency_conflict', 'This operation kind already has the Idempotency-Key with another target or input.', 409),
                'websocket.idempotency_conflict' => new ResourceOperationException('websocket.idempotency_conflict', 'This operation key belongs to another change.', 409),
                'websocket.gateway_missing' => new ResourceOperationException('websocket.gateway_missing', 'A registry change requires an active Gateway Node.', 409),
                'http.404' => new ResourceOperationException('http.404', 'Resource not found.', 404),
                default => new RuntimeException('Rust WebSocket Sync admission failed.'),
            };
        }

        $data = $response->json('data');
        if (! is_array($data) || ! is_int($data['id'] ?? null)) {
            throw new RuntimeException('Rust WebSocket Sync returned an invalid admission response.');
        }

        return $data;
    }

    private function unavailable(): ResourceOperationException
    {
        return new ResourceOperationException('websocket.gateway_unavailable', 'The Gateway could not reach the handler for WebSocket Sync.', 503);
    }
}
