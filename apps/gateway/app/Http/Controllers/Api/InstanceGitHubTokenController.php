<?php

declare(strict_types=1);

namespace App\Http\Controllers\Api;

use App\Domain\Instances\PublicGitHubReadToken;
use App\Domain\Shared\ResourceOperationException;
use App\Http\Controllers\Controller;
use App\Http\Middleware\RequireInstanceGitHubKey;
use App\Http\Responses\ApiErrorResponse;
use App\Models\InstanceRuntime;
use Illuminate\Http\JsonResponse;
use Illuminate\Http\Request;
use Illuminate\Support\Facades\RateLimiter;
use Symfony\Component\HttpFoundation\Response;

/** The public GitHub read token for a development container's Composer (docs/reference/development-containers.md#github-read-token). */
final class InstanceGitHubTokenController extends Controller
{
    /** A container's refresher asks about every 40 minutes; a few retries fit, a loop does not. */
    public const int PerHour = 12;

    public function show(Request $request, PublicGitHubReadToken $tokens): Response
    {
        $runtime = $request->attributes->get(RequireInstanceGitHubKey::Attribute);
        if (! $runtime instanceof InstanceRuntime) {
            throw new \LogicException('The GitHub token route runs without its key middleware.');
        }
        $limit = 'github-token:'.$runtime->id;
        if (RateLimiter::tooManyAttempts($limit, self::PerHour)) {
            $request->attributes->set('orbit.error_code', 'github_token.rate_limited');

            return ApiErrorResponse::make($request, 'github_token.rate_limited', 'Too many GitHub token requests from this container.', [], 429)
                ->withHeaders(['Retry-After' => (string) RateLimiter::availableIn($limit)]);
        }
        RateLimiter::hit($limit, 3600);
        try {
            $token = $tokens->issue();
        } catch (ResourceOperationException $exception) {
            $request->attributes->set('orbit.error_code', $exception->errorCode);

            return ApiErrorResponse::make($request, $exception->errorCode, $exception->getMessage(), [], $exception->status);
        }

        return new JsonResponse(['data' => $token, 'meta' => ['request_id' => $request->attributes->getString('orbit.request_id')]], 200,
            ['Cache-Control' => 'no-store']);
    }
}
