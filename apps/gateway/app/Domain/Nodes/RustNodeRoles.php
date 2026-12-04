<?php

declare(strict_types=1);

namespace App\Domain\Nodes;

use App\Domain\Broadcasting\RustRecordOutbox;
use App\Domain\Operations\OperationIdempotency;
use App\Domain\Operations\RustGatewayRouting;
use App\Domain\Shared\ResourceOperationException;
use App\Infrastructure\Processes\CommandDeadline;
use App\Models\Node;
use Illuminate\Http\Client\ConnectionException;
use Illuminate\Http\JsonResponse;
use Illuminate\Http\Request;
use Illuminate\Support\Facades\Http;

final readonly class RustNodeRoles
{
    public function __construct(private OperationIdempotency $identity, private CommandDeadline $deadline) {}

    /** @param list<string>|null $clients */
    public function add(Request $request, Node $node, RoleName $role, bool $converge, ?array $clients): ?JsonResponse
    {
        if ($role !== RoleName::Agent || ($converge && $clients === null)) {
            return null;
        }

        return $this->send($request, 'POST', "/api/v1/nodes/{$node->id}/roles", [
            'role' => $role->value, 'converge_existing' => $converge, 'clients' => $clients,
        ]);
    }

    public function remove(Request $request, Node $node, RoleName $role, bool $force, bool $offline, bool $purgeData): ?JsonResponse
    {
        if ($role !== RoleName::Agent || ! $force || $offline) {
            return null;
        }

        return $this->send($request, 'DELETE', "/api/v1/nodes/{$node->id}/roles/agent", [
            'force' => $force, 'offline' => $offline, 'purge_data' => $purgeData,
        ]);
    }

    /** @param array<string, mixed> $input */
    private function send(Request $request, string $method, string $path, array $input): ?JsonResponse
    {
        $socket = RustGatewayRouting::socket('node_roles');
        if ($socket === '') {
            return null;
        }

        if (config()->boolean('orbit.rust_direct_broadcast')) {
            RustRecordOutbox::deferUntilResponse();
        }

        $headers = [
            'X-Orbit-Ingress-Peer' => $request->server->getString('REMOTE_ADDR'),
            'X-Orbit-Request-Id' => $request->attributes->getString('orbit.request_id'),
        ];
        if ($this->identity->key !== null && $this->identity->fingerprint !== null) {
            $headers['Idempotency-Key'] = $this->identity->key;
            $headers['X-Orbit-Ingress-Fingerprint'] = $this->identity->fingerprint;
        }

        try {
            $upstream = Http::withoutRedirecting()->connectTimeout(1)->timeout($this->deadline->cap(15))
                ->withOptions(['proxy' => '', 'curl' => [CURLOPT_UNIX_SOCKET_PATH => $socket]])
                ->withHeaders($headers)->acceptJson()->send($method, 'http://127.0.0.1'.$path, ['json' => $input]);
        } catch (ConnectionException) {
            throw new ResourceOperationException('node.gateway_unavailable', 'The Gateway could not reach the Node role handler.', 503);
        }

        if ($upstream->failed()) {
            $request->attributes->set('orbit.error_code', $upstream->json('error.code'));
            $request->attributes->set('orbit.error_message', $upstream->json('error.message'));
        }

        return JsonResponse::fromJsonString($upstream->body(), $upstream->status());
    }
}
