<?php

declare(strict_types=1);

namespace Orbit\Extensions\Conn\Http\Controllers;

use App\Http\Controllers\Controller;
use Illuminate\Http\JsonResponse;
use Illuminate\Http\Request;
use Orbit\Extensions\Conn\Actions\ListConnPanelsAction;
use Orbit\Extensions\Conn\Data\ConnPanelData;

final class ConnPanelsController extends Controller
{
    public function index(Request $request, ListConnPanelsAction $action): JsonResponse
    {
        return response()->json([
            'data' => [
                'panels' => array_map(
                    static fn (ConnPanelData $panel): array => $panel->toArray(),
                    $action->execute(),
                ),
            ],
            'meta' => ['request_id' => $request->attributes->getString('orbit.request_id')],
        ]);
    }
}
