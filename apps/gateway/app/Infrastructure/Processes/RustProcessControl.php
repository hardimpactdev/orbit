<?php

declare(strict_types=1);

namespace App\Infrastructure\Processes;

use App\Domain\Engine\EngineKinds;
use App\Domain\GatewayReleases\GatewayReleaseHost;
use App\Domain\Instances\InstanceNodeServiceTargets;
use App\Domain\Nodes\RoleName;
use App\Domain\Operations\NodeWorkAdmission;
use App\Domain\Operations\OperationIdempotency;
use App\Domain\Operations\OperationVersions;
use App\Domain\Processes\ProcessOperationAdmission;
use App\Domain\Processes\ProcessRuntime;
use App\Domain\Processes\ProcessRuntimeLease;
use App\Domain\Processes\ProcessRuntimeManager;
use App\Domain\Processes\ProcessSwampSafety;
use App\Domain\Shared\LifecycleStatus;
use App\Http\Responses\ApiErrorResponse;
use App\Infrastructure\Gateway\GatewayHorizon;
use App\Models\InstanceNodeServiceTarget;
use App\Models\Node;
use App\Models\Operation;
use App\Models\Process;
use App\Models\RouteCustomProxy;
use Illuminate\Http\Client\ConnectionException;
use Illuminate\Http\JsonResponse;
use Illuminate\Http\Request;
use Illuminate\Support\Facades\Http;

/** Selects the private owner after the ordinary authorization and idempotency middleware. */
final readonly class RustProcessControl
{
    public function __construct(
        private ProcessOperationAdmission $admission,
        private ProcessRuntimeManager $runtime,
        private ProcessRuntimeLease $lease,
        private ProcessSwampSafety $safety,
        private EngineKinds $engine,
        private OperationIdempotency $identity,
        private NodeWorkAdmission $nodeWork,
        private CommandDeadline $deadline,
    ) {}

    public function admit(Request $request, Process $process, string $verb): ?JsonResponse
    {
        $socket = config()->string('orbit.rust_process_socket');
        $kind = 'process.'.$verb;
        $caller = $request->user();
        if ($socket === '' || config()->string('orbit.rust_engine_socket') === ''
            || ! $caller instanceof Node || ! in_array($kind, ['process.start', 'process.stop', 'process.restart'], true)
            || ! in_array($kind, config()->array('orbit.engine.kinds'), true) || ! $this->eligible($process)) {
            return null;
        }

        if ($verb === 'stop') {
            return $this->lease->run($process, function (Process $fresh) use ($request, $caller, $socket): ?JsonResponse {
                if (! $this->eligible($fresh)) {
                    return null;
                }

                InstanceNodeServiceTargets::assertEndpointPreserved($fresh);

                return $this->forward($request, $caller, $fresh, 'stop', $socket);
            });
        }

        if ($verb === 'restart' && (InstanceNodeServiceTarget::query()->where('process_id', $process->id)->exists()
            || RouteCustomProxy::query()->where('process_id', $process->id)->exists())) {
            return null;
        }

        $this->runtime->assertCanStart($process);

        return $this->forward($request, $caller, $process, $verb, $socket);
    }

    private function eligible(Process $process): bool
    {
        if ($process->owner_type !== Node::class || $process->runtime !== ProcessRuntime::Systemd
            || $process->source_definition_id !== null || $process->isDevServerPreset()
            || GatewayReleaseHost::hasProcess($process) || GatewayHorizon::runs($process)) {
            return false;
        }

        $node = Node::query()->find($process->owner_id);

        return $node !== null && $node->platform === 'linux' && $node->status === LifecycleStatus::Active
            && is_string($node->wireguard_ip) && $node->wireguard_ip !== ''
            && $node->placementEnvironment() === 'development'
            && $node->roles->contains(fn ($role): bool => $role->role === RoleName::AppDev && $role->status === LifecycleStatus::Active)
            && ! $this->safety->requiresSynchronous($node);
    }

    private function forward(Request $request, Node $caller, Process $process, string $verb, string $socket): ?JsonResponse
    {
        $kind = 'process.'.$verb;
        $input = $this->admission->inputFor($process, $verb, caller: $caller);
        if ($verb === 'restart' && ($input['on_demand'] !== false || $input['variant'] !== 'systemd'
            || ($input['container'] ?? null) !== null || isset($input['production_control']))) {
            return null;
        }
        $probe = new Operation(['kind' => $kind, 'target_type' => 'process', 'target_id' => $process->id,
            'node_id' => $process->owner_id, 'input' => $input]);
        if (! $this->engine->routes($probe)) {
            return null;
        }
        $this->nodeWork->check($kind, $process->owner_id, $input);
        $headers = [
            'X-Orbit-Ingress-Peer' => $request->server->getString('REMOTE_ADDR'),
            'X-Orbit-Request-Id' => $request->attributes->getString('orbit.request_id'),
        ];
        if ($this->identity->kind === $kind && $this->identity->key !== null) {
            $headers['Idempotency-Key'] = $this->identity->key;
            $headers['X-Orbit-Ingress-Fingerprint'] = $this->identity->fingerprint;
        }

        try {
            $result = Http::withoutRedirecting()->connectTimeout(1)->timeout($this->deadline->cap(15))
                ->withOptions(['proxy' => '', 'curl' => [CURLOPT_UNIX_SOCKET_PATH => $socket]])
                ->withHeaders($headers)->acceptJson()->post("http://127.0.0.1/api/v1/processes/{$process->id}/{$verb}", [
                    'input' => $input,
                    'operation_version' => OperationVersions::admit($kind),
                    'record_name' => $process->name,
                    'updated_at' => $process->getRawOriginal('updated_at'),
                ]);
        } catch (ConnectionException) {
            return ApiErrorResponse::make($request, 'process.gateway_unavailable', 'The Gateway could not reach the Process handler.', [], 503);
        }

        // A 204 explicitly declines admission before any writes. A transport failure can leave a committed Operation.
        if ($result->status() === 204) {
            return null;
        }
        if ($result->failed()) {
            $request->attributes->set('orbit.error_code', $result->json('error.code'));
            $request->attributes->set('orbit.error_message', $result->json('error.message'));
        }

        return JsonResponse::fromJsonString($result->body(), $result->status());
    }
}
