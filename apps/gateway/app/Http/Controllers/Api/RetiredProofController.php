<?php

declare(strict_types=1);

namespace App\Http\Controllers\Api;

use App\Http\Authorization\RequiresNodeAccess;
use App\Http\Authorization\ServingNode;
use App\Http\Controllers\Controller;
use App\Http\Responses\ApiErrorResponse;
use Illuminate\Http\JsonResponse;
use Illuminate\Http\Request;

/**
 * The retired proof routes (ADR 0277): `POST proof/run`, `proof/verify`, `proof/pool/drain` and `proof/pool/resume`. For one release they
 * answer 410 `proof.retired`, so an old CLI, MCP client or CI job stops and learns where proofs went; they admit nothing and read nothing.
 */
final class RetiredProofController extends Controller
{
    public const string Code = 'proof.retired';

    public const string Message = 'Orbit no longer runs proofs. A proof is the standalone job `python3 swamp/proof/runner/runner.py job <family>:<command>`, '
        .'run inside a copy of the base snapshot; see docs/decisions/0277-run-proofs-as-standalone-jobs-and-retire-the-proof-operations.';

    /** The same access the retired routes required (Gateway access), so the answer tells a caller nothing it could not learn before. */
    #[RequiresNodeAccess(ServingNode::Gateway)]
    public function refuse(Request $request): JsonResponse
    {
        return ApiErrorResponse::make($request, self::Code, self::Message, new \stdClass, 410);
    }
}
