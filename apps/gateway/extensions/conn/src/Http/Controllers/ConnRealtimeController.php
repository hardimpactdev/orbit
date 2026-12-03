<?php

declare(strict_types=1);

namespace Orbit\Extensions\Conn\Http\Controllers;

use App\Http\Authorization\RequiresNodeAccess;
use App\Http\Authorization\ServingNode;
use App\Http\Controllers\Controller;
use App\Infrastructure\Engine\GatewayBus;
use Illuminate\Http\JsonResponse;
use Illuminate\Http\Request;

/**
 * Discovery for Conn profile events over NATS `PROFILE_NOTICES` ([Profile events](/reference/conn#profile-events)).
 */
#[RequiresNodeAccess(ServingNode::Collection)]
final class ConnRealtimeController extends Controller
{
    public function show(Request $request): JsonResponse
    {
        return response()->json([
            'data' => ['nats_url' => GatewayBus::natsUrl()],
            'meta' => ['request_id' => $request->attributes->getString('orbit.request_id')],
        ]);
    }
}
