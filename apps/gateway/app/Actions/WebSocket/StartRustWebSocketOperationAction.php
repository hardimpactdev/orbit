<?php

declare(strict_types=1);

namespace App\Actions\WebSocket;

use App\Domain\Operations\OperationIdempotency;
use App\Domain\Operations\OperationStatus;
use App\Domain\Operations\OperationVersions;
use App\Domain\Shared\ResourceOperationException;
use App\Domain\WebSocket\WebSocketAppIssuer;
use App\Http\Requests\WebSocket\StoreWebSocketAppRequest;
use App\Http\Requests\WebSocket\WebSocketChangeRequest;
use App\Infrastructure\Processes\CommandDeadline;
use App\Models\WebSocketApp;
use Illuminate\Http\Client\ConnectionException;
use Illuminate\Http\Client\Response;
use Illuminate\Support\Facades\DB;
use Illuminate\Support\Facades\Http;
use Illuminate\Support\Facades\Schema;
use Illuminate\Support\Str;
use Illuminate\Validation\ValidationException;
use RuntimeException;
use SensitiveParameter;
use Throwable;

final readonly class StartRustWebSocketOperationAction
{
    private const string Sync = 'websocket.sync';

    private const string Destroy = 'websocket.app_destroy';

    private const string Create = 'websocket.app_create';

    private const string Rotate = 'websocket.app_rotate';

    public function __construct(private OperationIdempotency $idempotency, private CommandDeadline $deadline, private WebSocketAppIssuer $issuer) {}

    /** @return array<string, mixed> */
    public function sync(WebSocketChangeRequest $request, int $actorId, string $socket): array
    {
        return $this->admit($request, $actorId, $socket, self::Sync, 'POST', 'websocket-sync', OperationVersions::policies()[self::Sync] ?? null);
    }

    /** @return array<string, mixed>|null */
    public function destroy(WebSocketChangeRequest $request, int $actorId, string $name): ?array
    {
        $socket = config()->string('orbit.rust_family_sockets.websocket');
        if ($socket === '' || $name === WebSocketApp::GatewayName
            || $this->idempotency->kind !== self::Destroy || $this->idempotency->key === null) {
            return null;
        }
        $policy = OperationVersions::policies()[self::Destroy] ?? null;
        if (($policy['current'] ?? 1) !== 1) {
            return null;
        }

        $data = $this->admit($request, $actorId, $socket, self::Destroy, 'DELETE', 'websocket-apps/'.rawurlencode($name), $policy);
        $this->validateAppReceipt($data, $actorId, $name, self::Destroy);

        return $data;
    }

    /** @return array<string, mixed>|null */
    public function create(StoreWebSocketAppRequest $request, int $actorId): ?array
    {
        $socket = config()->string('orbit.rust_family_sockets.websocket');
        if ($socket === '' || $this->idempotency->kind !== self::Create || $this->idempotency->key === null) {
            return null;
        }
        $policy = OperationVersions::policies()[self::Create] ?? null;
        if (($policy['current'] ?? 1) !== 1) {
            return null;
        }

        $name = $request->name();
        $data = $this->admit($request, $actorId, $socket, self::Create, 'POST', 'websocket-apps', $policy, $name);
        $this->validateAppReceipt($data, $actorId, $name, self::Create);

        return $data;
    }

    /** @return array<string, mixed>|null */
    public function rotate(WebSocketChangeRequest $request, int $actorId, string $name): ?array
    {
        $socket = config()->string('orbit.rust_family_sockets.websocket');
        if ($socket === '' || $name === WebSocketApp::GatewayName
            || $this->idempotency->kind !== self::Rotate || $this->idempotency->key === null) {
            return null;
        }
        $policy = OperationVersions::policies()[self::Rotate] ?? null;
        if (($policy['current'] ?? 1) !== 1) {
            return null;
        }
        if (DB::connection()->getDriverName() !== 'sqlite') {
            throw $this->unavailable(self::Rotate);
        }

        $attached = DB::scalar('SELECT EXISTS (SELECT 1 FROM websocket_app_targets t WHERE t.websocket_app_id = a.id)
            FROM websocket_apps a WHERE a.name = ?', [$name]);
        if ((bool) $attached) {
            return null;
        }

        $data = $this->admit($request, $actorId, $socket, self::Rotate, 'POST', 'websocket-apps/'.rawurlencode($name).'/rotate', $policy);
        $this->validateAppReceipt($data, $actorId, $name, self::Rotate);

        return $data;
    }

    /**
     * @param  array{current: int, deprecated: list<int>}|null  $policy
     * @return array<string, mixed>
     */
    private function admit(WebSocketChangeRequest $request, int $actorId, string $socket, string $kind, string $method, string $path, ?array $policy, ?string $createName = null): array
    {
        if (($kind !== self::Sync && DB::connection()->getDriverName() !== 'sqlite')
            || (in_array($kind, [self::Create, self::Rotate], true) && DB::scalar('PRAGMA foreign_keys') !== 1)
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
        $payload = [
            'actor_node_id' => $actorId,
            'registry_key' => $request->operationKey(),
            'operation_version' => $version,
            'version_deprecated' => in_array($version, $policy['deprecated'] ?? [], true),
        ];
        if ($createName !== null) {
            $payload['name'] = $createName;
            $payload['prepared_app'] = $this->prepare($createName);
        } elseif ($kind === self::Rotate) {
            $payload['secret_ciphertext'] = $this->prepareReplacement();
        }

        try {
            $response = $this->send($socket, $method, $path, $headers, $payload);
        } catch (ConnectionException) {
            throw $this->unavailable($kind);
        } catch (Throwable $exception) {
            if (in_array($kind, [self::Create, self::Rotate], true)) {
                throw new RuntimeException("Rust {$kind} transport failed.");
            }

            throw $exception;
        }

        if ($response->status() !== 202) {
            throw match ($response->json('error.code')) {
                'operation.version_deprecated' => OperationVersions::deprecated(),
                'operation.idempotency_conflict' => new ResourceOperationException('operation.idempotency_conflict', 'This operation kind already has the Idempotency-Key with another target or input.', 409),
                'websocket.idempotency_conflict' => new ResourceOperationException('websocket.idempotency_conflict', 'This operation key belongs to another change.', 409),
                'websocket.gateway_missing' => new ResourceOperationException('websocket.gateway_missing', 'A registry change requires an active Gateway Node.', 409),
                'websocket.app_reserved' => new ResourceOperationException('websocket.app_reserved', 'The gateway app is reserved.', 409),
                'websocket.app_in_use' => new ResourceOperationException('websocket.app_in_use', 'Remove the app from each Instance first.', 409),
                'websocket.attachments_changed' => new ResourceOperationException('websocket.attachments_changed', 'App attachments changed. Retry rotation.', 409),
                'websocket.app_limit' => new ResourceOperationException('websocket.app_limit', 'The registry supports at most 10000 apps.', 409),
                'websocket.gateway_unavailable' => $this->unavailable($kind),
                'validation.failed' => ValidationException::withMessages(['name' => ['The app name is reserved or taken.']]),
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

    /** @return array{app_id: string, key: string, secret_ciphertext: string}|null */
    private function prepare(string $name): ?array
    {
        try {
            $attributes = $this->issuer->prepare($name)->getAttributes();
            $ciphertext = $attributes['secret'] ?? null;
            $appId = $attributes['app_id'] ?? null;
            $key = $attributes['key'] ?? null;
            if (is_string($appId) && is_string($key) && is_string($ciphertext) && $ciphertext !== '') {
                return ['app_id' => $appId, 'key' => $key, 'secret_ciphertext' => $ciphertext];
            }
        } catch (Throwable) {
            // The writer still decides recorded replay and ordinary refusals before issuance.
        }

        return null;
    }

    private function prepareReplacement(): ?string
    {
        try {
            $app = new WebSocketApp(['secret' => Str::random(40)]);
            $ciphertext = $app->getAttributes()['secret'] ?? null;

            return is_string($ciphertext) && $ciphertext !== '' ? $ciphertext : null;
        } catch (Throwable) {
            return null;
        }
    }

    /**
     * @param  array<string, string|null>  $headers
     * @param  array<string, mixed>  $payload
     */
    private function send(string $socket, string $method, string $path, array $headers, #[SensitiveParameter] array $payload): Response
    {
        return Http::withoutRedirecting()->connectTimeout(1)->timeout($this->deadline->cap(15))
            ->withOptions(['proxy' => '', 'curl' => [CURLOPT_UNIX_SOCKET_PATH => $socket]])
            ->withHeaders($headers)->acceptJson()->send($method, 'http://127.0.0.1/api/v1/'.$path, ['json' => $payload]);
    }

    /** @param array<string, mixed> $data */
    private function validateAppReceipt(#[SensitiveParameter] array $data, int $actorId, string $name, string $kind): void
    {
        $input = $data['input'] ?? null;
        $app = is_array($input) ? ($input['app'] ?? null) : null;
        $ids = is_array($app) ? ($app['instance_ids'] ?? null) : null;
        if (($data['id'] ?? 0) <= 0 || ($data['kind'] ?? null) !== $kind
            || ($data['target_type'] ?? null) !== 'websocket_revision'
            || ! is_int($data['sequence'] ?? null) || $data['sequence'] < 1
            || ! is_string($data['status'] ?? null) || OperationStatus::tryFrom($data['status']) === null
            || ! is_array($input) || count($input) !== 5 || ($input['caller_node_id'] ?? null) !== $actorId
            || ! is_string($input['registry_operation_id'] ?? null) || ! Str::isUuid($input['registry_operation_id'])
            || ! is_string($input['epoch'] ?? null) || ! Str::isUuid($input['epoch'])
            || ! is_int($input['revision'] ?? null) || $input['revision'] <= 0 || $input['revision'] !== ($data['target_id'] ?? null)
            || ! is_array($app) || count($app) !== ($kind === self::Rotate ? 6 : 5) || ($app['name'] ?? null) !== $name
            || ! is_array($ids) || ! array_is_list($ids)
            || ($kind === self::Destroy ? $ids !== [] : array_any($ids, static fn (mixed $id): bool => ! is_int($id) || $id <= 0))
            || ! is_int($app['id'] ?? null) || $app['id'] <= 0
            || ! is_string($app['app_id'] ?? null) || $app['app_id'] === '' || ! is_string($app['key'] ?? null) || $app['key'] === ''
            || ($kind === self::Rotate && ! $this->validRollout($app['instance_rollout'] ?? null, $ids))) {
            throw new RuntimeException("Rust {$kind} returned an inconsistent receipt.");
        }
    }

    /** @param list<mixed> $ids */
    private function validRollout(mixed $rollout, array $ids): bool
    {
        return is_array($rollout) && count($rollout) === 4
            && ($rollout['state'] ?? null) === 'configuration_stored'
            && ($rollout['instance_ids'] ?? null) === $ids
            && ($rollout['requires_env_sync'] ?? null) === true
            && ($rollout['requires_reload'] ?? null) === true;
    }

    private function unavailable(string $kind): ResourceOperationException
    {
        $operation = match ($kind) {
            self::Sync => 'Sync',
            self::Destroy => 'Destroy',
            self::Rotate => 'Rotate',
            default => 'Create',
        };

        return new ResourceOperationException('websocket.gateway_unavailable', "The Gateway could not reach the handler for WebSocket {$operation}.", 503);
    }
}
