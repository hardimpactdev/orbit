<?php

declare(strict_types=1);

namespace Orbit\Extensions\Conn\Http\Controllers;

use App\Actions\Operations\CancelOperationAction;
use App\Data\Operations\OperationData;
use App\Domain\Operations\OperationRequester;
use App\Http\Authorization\RequiresNodeAccess;
use App\Http\Authorization\ServingNode;
use App\Http\Controllers\Controller;
use App\Http\Middleware\RequireActiveWireGuardPeer;
use App\Http\Requests\Operations\EmptyOperationRequest;
use App\Models\Node;
use App\Models\Operation;
use Illuminate\Http\JsonResponse;

/**
 * Conn callers cancel their own effects without access to the Gateway Node. A show is the core `operation:show`, which admits the
 * requester ({@see OperationRequester}); the cancel keeps its own response: the core cancel returns the compact summary, this the record.
 */
#[RequiresNodeAccess(ServingNode::Collection)]
final class ConnOperationsController extends Controller
{
    public function cancel(EmptyOperationRequest $request, Operation $operation, CancelOperationAction $cancel): JsonResponse
    {
        // The caller cancels what it may read here, through the core cancel: its create and the clone's completion end retained for a
        // retry or a removal. A removal and a reservation's finalize are not cancelled (docs/reference/conn.md#cancel-a-create-or-a-completion).
        $caller = RequireActiveWireGuardPeer::activePeer($request);
        abort_unless($caller instanceof Node && OperationRequester::cancels($caller, $operation), 404);

        return response()->json(['data' => OperationData::fromModel($cancel->execute($operation), $operation->caller_node_name)->toArray(),
            'meta' => ['request_id' => $request->attributes->getString('orbit.request_id')]]);
    }
}
