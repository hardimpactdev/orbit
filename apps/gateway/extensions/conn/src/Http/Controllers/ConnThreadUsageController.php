<?php

declare(strict_types=1);

namespace Orbit\Extensions\Conn\Http\Controllers;

use App\Domain\Shared\ResourceOperationException;
use App\Http\Authorization\RequiresNodeAccess;
use App\Http\Authorization\ServingNode;
use App\Http\Controllers\Controller;
use App\Models\Node;
use Illuminate\Http\JsonResponse;
use Illuminate\Http\Request;
use Orbit\Extensions\Conn\Actions\RecordConnThreadUsageAction;
use Orbit\Extensions\Conn\Domain\ConnServerAccess;
use Orbit\Extensions\Conn\Http\Requests\RecordConnThreadUsageRequest;
use Orbit\Extensions\Conn\Models\ConnEnvironment;
use Orbit\Extensions\Conn\Models\ConnThreadUsage;

/** Conn thread usage (docs/reference/conn.md#thread-usage): a thread's snapshot and its family's total. */
final class ConnThreadUsageController extends Controller
{
    /** Records a snapshot; answers `201` for a thread's first one, else `200` with what is stored. */
    #[RequiresNodeAccess(ServingNode::Collection)]
    public function store(RecordConnThreadUsageRequest $request, ConnEnvironment $environment, string $threadId, ConnServerAccess $access,
        RecordConnThreadUsageAction $action): JsonResponse
    {
        $access->assert(self::caller($request), $environment);
        ['usage' => $usage, 'created' => $created] = $action->record($environment, $threadId, $request->body());

        return self::respond($request, $environment, $usage, $action, $created ? 201 : 200);
    }

    #[RequiresNodeAccess(ServingNode::Collection)]
    public function show(Request $request, ConnEnvironment $environment, string $threadId, ConnServerAccess $access, RecordConnThreadUsageAction $action): JsonResponse
    {
        $access->assert(self::caller($request), $environment);
        $usage = ConnThreadUsage::query()->where('conn_environment_id', $environment->id)->where('thread_id', $threadId)->first()
            ?? throw new ResourceOperationException('conn.thread_usage_missing', 'The Gateway holds no usage of this thread.', 404);

        return self::respond($request, $environment, $usage, $action, 200);
    }

    private static function caller(Request $request): Node
    {
        $caller = $request->user();
        assert($caller instanceof Node, description: 'Authenticated peer must be a Node.');

        return $caller;
    }

    private static function respond(Request $request, ConnEnvironment $environment, ConnThreadUsage $usage, RecordConnThreadUsageAction $action, int $status): JsonResponse
    {
        return response()->json([
            'data' => [
                'thread_id' => $usage->thread_id,
                'parent_thread_id' => $usage->parent_thread_id,
                'root_thread_id' => $usage->root_thread_id,
                'revision' => $usage->revision,
                'driver' => $usage->driver,
                'provider_instance_id' => $usage->provider_instance_id,
                'model' => $usage->model,
                'usage' => $usage->usage,
                'recorded_at' => $usage->updated_at->toIso8601String(),
                'family' => $action->family($environment, $usage->root_thread_id),
            ],
            'meta' => ['request_id' => $request->attributes->getString('orbit.request_id')],
        ], $status);
    }
}
