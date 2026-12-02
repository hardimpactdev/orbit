<?php

declare(strict_types=1);

namespace App\Actions\WebSocket;

use App\Domain\Operations\OperationIdempotency;
use App\Domain\Operations\OperationStatus;
use App\Domain\Operations\OperationVersions;
use App\Domain\Shared\ResourceOperationException;
use App\Http\Requests\WebSocket\WebSocketChangeRequest;
use App\Infrastructure\Processes\CommandDeadline;
use App\Models\WebSocketApp;
use Illuminate\Http\Client\ConnectionException;
use Illuminate\Support\Facades\DB;
use Illuminate\Support\Facades\Http;
use Illuminate\Support\Facades\Schema;
use Illuminate\Support\Str;
use RuntimeException;

final readonly class StartRustWebSocketOperationAction
{
    private const string Sync = 'websocket.sync';

    private const string Destroy = 'websocket.app_destroy';

    public function __construct(private OperationIdempotency $idempotency, private CommandDeadline $deadline) {}

    /** @return array<string, mixed> */
    public function sync(WebSocketChangeRequest $request, int $actorId, string $socket): array
    {
        return $this->admit($request, $actorId, $socket, self::Sync, 'POST', 'websocket-sync', OperationVersions::policies()[self::Sync] ?? null);
    }

    /** @return array<string, mixed>|null */
    public function destroy(WebSocketChangeRequest $request, int $actorId, string $name): ?array
    {
        $socket = config()->string('orbit.rust_websocket_destroy_socket');
        if ($socket === '' || $name === WebSocketApp::GatewayName
            || $this->idempotency->kind !== self::Destroy || $this->idempotency->key === null) {
            return null;
        }
        $policy = OperationVersions::policies()[self::Destroy] ?? null;
        if (($policy['current'] ?? 1) !== 1) {
            return null;
        }

        $data = $this->admit($request, $actorId, $socket, self::Destroy, 'DELETE', 'websocket-apps/'.rawurlencode($name), $policy);
        $this->validateDestroyReceipt($data, $actorId, $name);

        return $data;
    }

    /**
     * @param  array{current: int, deprecated: list<int>}|null  $policy
     * @return array<string, mixed>
     */
    private function admit(WebSocketChangeRequest $request, int $actorId, string $socket, string $kind, string $method, string $path, ?array $policy): array
    {
        if (($kind === self::Destroy && DB::connection()->getDriverName() !== 'sqlite')
            || config()->string('orbit.rust_engine_socket') === '' || ! Schema::hasTable('rust_firewall_notices')) {
            throw $this->unavailable($kind);
        }

        $headers = [
            'X-Orbit-Ingress-Peer' => $request->server->getString('REMOTE_ADDR'),
            'X-Orbit-Request-Id' => $request->attributes->getString('orbit.request_id'),
        ];
        if ($this->idempotency->kind === $kind && $this->idempotency->key !== null) {
            $headers['Idempotency-Key'] = $this->idempotency->key;
            $headers['X-Orbit-Ingress-Fingerprint'] = $this->idempotency->fingerprint;
        }
        $version = $policy['current'] ?? 1;

        try {
            $response = Http::withoutRedirecting()->connectTimeout(1)->timeout($this->deadline->cap(15))
                ->withOptions(['proxy' => '', 'curl' => [CURLOPT_UNIX_SOCKET_PATH => $socket]])
                ->withHeaders($headers)->acceptJson()->send($method, 'http://127.0.0.1/api/v1/'.$path, ['json' => [
                    'actor_node_id' => $actorId,
                    'registry_key' => $request->operationKey(),
                    'operation_version' => $version,
                    'version_deprecated' => in_array($version, $policy['deprecated'] ?? [], true),
                ]]);
        } catch (ConnectionException) {
            throw $this->unavailable($kind);
        }

        if ($response->status() !== 202) {
            throw match ($response->json('error.code')) {
                'operation.version_deprecated' => OperationVersions::deprecated(),
                'operation.idempotency_conflict' => new ResourceOperationException('operation.idempotency_conflict', 'This operation kind already has the Idempotency-Key with another target or input.', 409),
                'websocket.idempotency_conflict' => new ResourceOperationException('websocket.idempotency_conflict', 'This operation key belongs to another change.', 409),
                'websocket.gateway_missing' => new ResourceOperationException('websocket.gateway_missing', 'A registry change requires an active Gateway Node.', 409),
                'websocket.app_reserved' => new ResourceOperationException('websocket.app_reserved', 'The gateway app is reserved.', 409),
                'websocket.app_in_use' => new ResourceOperationException('websocket.app_in_use', 'Remove the app from each Instance first.', 409),
                'http.404' => new ResourceOperationException('http.404', 'Resource not found.', 404),
                default => new RuntimeException("Rust {$kind} admission failed."),
            };
        }

        $data = $response->json('data');
        if (! is_array($data) || ! is_int($data['id'] ?? null)) {
            throw new RuntimeException("Rust {$kind} returned an invalid admission response.");
        }

        return $data;
    }

    /** @param array<string, mixed> $data */
    private function validateDestroyReceipt(array $data, int $actorId, string $name): void
    {
        $input = $data['input'] ?? null;
        $app = is_array($input) ? ($input['app'] ?? null) : null;
        if (($data['id'] ?? 0) <= 0 || ($data['kind'] ?? null) !== self::Destroy
            || ($data['target_type'] ?? null) !== 'websocket_revision'
            || ! is_int($data['sequence'] ?? null) || $data['sequence'] < 1
            || ! is_string($data['status'] ?? null) || OperationStatus::tryFrom($data['status']) === null
            || ! is_array($input) || count($input) !== 5 || ($input['caller_node_id'] ?? null) !== $actorId
            || ! is_string($input['registry_operation_id'] ?? null) || ! Str::isUuid($input['registry_operation_id'])
            || ! is_string($input['epoch'] ?? null) || ! Str::isUuid($input['epoch'])
            || ! is_int($input['revision'] ?? null) || $input['revision'] <= 0 || $input['revision'] !== ($data['target_id'] ?? null)
            || ! is_array($app) || count($app) !== 5 || ($app['name'] ?? null) !== $name || ($app['instance_ids'] ?? null) !== []
            || ! is_int($app['id'] ?? null) || $app['id'] <= 0
            || ! is_string($app['app_id'] ?? null) || $app['app_id'] === '' || ! is_string($app['key'] ?? null) || $app['key'] === '') {
            throw new RuntimeException('Rust WebSocket Destroy returned an inconsistent receipt.');
        }
    }

    private function unavailable(string $kind): ResourceOperationException
    {
        $operation = $kind === self::Sync ? 'Sync' : 'Destroy';

        return new ResourceOperationException('websocket.gateway_unavailable', "The Gateway could not reach the handler for WebSocket {$operation}.", 503);
    }
}
