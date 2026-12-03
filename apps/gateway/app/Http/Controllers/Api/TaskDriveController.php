<?php

declare(strict_types=1);

namespace App\Http\Controllers\Api;

use App\Actions\Tasks\ClaimTaskDriveAction;
use App\Http\Authorization\RequiresNodeAccess;
use App\Http\Authorization\ServingNode;
use App\Http\Controllers\Controller;
use App\Http\Requests\Tasks\ClaimTaskDriveRequest;
use Illuminate\Http\JsonResponse;

final class TaskDriveController extends Controller
{
    #[RequiresNodeAccess(ServingNode::Gateway)]
    public function claim(ClaimTaskDriveRequest $request, ClaimTaskDriveAction $action): JsonResponse
    {
        $result = $action->execute(
            $request->idempotencyKey(),
            $request->nodeId(),
            $request->projectId(),
        );

        return response()->json([
            'data' => $result,
            'meta' => ['request_id' => $request->attributes->getString('orbit.request_id')],
        ], 200);
    }
}
