<?php

declare(strict_types=1);

namespace Orbit\Extensions\Conn\Domain;

use App\Domain\Engine\EngineRun;
use App\Domain\Operations\OperationStatus;
use App\Models\Operation;
use Illuminate\Support\Facades\Http;
use LogicException;
use Orbit\Extensions\Conn\Data\ConnLaunchRequestData;

/** Supplies the private worker with durable handoff facts while PHP owns the launch lock and writes. */
final readonly class ConnLaunchRustSettlement
{
    public function __construct(private RustConnOperations $rust) {}

    public function socketFor(int $nodeId, ConnLaunchRequestData $request): ?string
    {
        $socket = $this->rust->socket();

        if ($socket === null) {
            return null;
        }
        $plan = app(ConnLaunchReceiptPlan::class);

        return ConnLaunchReceiptPlan::supportsRequest($request) && $plan->candidateFor($nodeId) ? $socket : null;
    }

    public static function socketOf(Operation $launch): ?string
    {
        $socket = $launch->state['launch_settlement_socket'] ?? null;

        return is_string($socket) && str_starts_with($socket, '/') ? $socket : null;
    }

    public function next(Operation $launch, Operation $dispatch, bool $settled): string
    {
        $socket = self::socketOf($launch) ?? throw new LogicException('The launch has no private Rust settlement binding.');
        $child = $launch->state['launch_dispatch_operation_id'] ?? null;
        if (! is_int($child)) {
            throw new LogicException('The launch has no bound dispatch operation.');
        }
        $run = $dispatch->state['swamp_run_id'] ?? null;
        $parent = $dispatch->state['conn_launch_owner'] ?? null;
        $at = $dispatch->result['accepted_at'] ?? null;
        $accepted = $dispatch->status === OperationStatus::Succeeded && is_string($at) && is_string($run) && is_int($parent);
        $reply = Http::withoutRedirecting()->connectTimeout(1)->timeout(3)
            ->withOptions(['proxy' => '', 'curl' => [CURLOPT_UNIX_SOCKET_PATH => $socket]])
            ->withHeader('X-Orbit-Ingress-Peer', '127.0.0.1')
            ->post('http://127.0.0.1/api/v1/private/conn/launch-settlement', [
                'expected' => ['parent' => $launch->id, 'child' => $child, 'run' => EngineRun::runIdOf($dispatch->id)],
                'observed' => $accepted ? ['attempt' => ['parent' => $parent, 'child' => $dispatch->id, 'run' => $run], 'accepted_at' => $at] : null,
                'child_settled' => $settled,
                'copy_retired' => ($launch->state['launch_dispatch_copy_removed'] ?? null) === $dispatch->id,
            ])->throw()->json('next');
        if (! in_array($reply, ['wait', 'read_back', 'retire_copy', 'publish'], true)) {
            throw new LogicException('The private Rust worker returned an invalid dispatch decision.');
        }

        return $reply;
    }
}
