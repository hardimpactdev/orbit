<?php

declare(strict_types=1);

namespace Orbit\Extensions\Conn\Http\Controllers;

use App\Http\Authorization\RequiresNodeAccess;
use App\Http\Authorization\ServingNode;
use App\Http\Controllers\Controller;
use Illuminate\Http\JsonResponse;
use Illuminate\Http\Request;
use Orbit\Extensions\Conn\Actions\AppendConnModelPriceAction;
use Orbit\Extensions\Conn\Http\Requests\StoreConnModelPriceRequest;
use Orbit\Extensions\Conn\Models\ConnModelPrice;

/**
 * Append-only, effective-dated model list prices for API-equivalent USD cost estimation
 * (docs/reference/conn.md#model-prices).
 */
#[RequiresNodeAccess(ServingNode::Gateway)]
final class ConnModelPricesController extends Controller
{
    public function index(Request $request): JsonResponse
    {
        $query = ConnModelPrice::query()
            ->orderBy('model')
            ->orderByDesc('effective_from');

        $model = $request->query('model');
        if (is_string($model) && $model !== '') {
            $query->where('model', $model);
        }

        return response()->json([
            'data' => $query->get()->map(static fn (ConnModelPrice $price): array => $price->toApiArray())->values()->all(),
            'meta' => ['request_id' => $request->attributes->getString('orbit.request_id')],
        ]);
    }

    public function store(StoreConnModelPriceRequest $request, AppendConnModelPriceAction $action): JsonResponse
    {
        $price = $action->execute($request->payload());

        return response()->json([
            'data' => $price->toApiArray(),
            'meta' => ['request_id' => $request->attributes->getString('orbit.request_id')],
        ], 201);
    }
}
