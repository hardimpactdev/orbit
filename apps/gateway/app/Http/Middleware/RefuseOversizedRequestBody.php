<?php

declare(strict_types=1);

namespace App\Http\Middleware;

use App\Http\Responses\ApiErrorResponse;
use Closure;
use Illuminate\Http\Request;
use Illuminate\Support\Facades\Log;
use Symfony\Component\HttpFoundation\Response;

/**
 * Refuses a request over the Gateway body limit right after the request ID is assigned, so every caller gets
 * `http.413` before the origin guard or any later middleware can answer. It never reads the body and records no
 * command Activity: access and target cannot be known without the body. One log entry records each refusal.
 */
final class RefuseOversizedRequestBody
{
    /** @param Closure(Request): Response $next */
    public function handle(Request $request, Closure $next): Response
    {
        $length = $request->server->get('CONTENT_LENGTH');
        $declared = ValidateRequestBodySize::exceedsLimit($length) && ! ValidateRequestBodySize::keepsExactBody($request);

        // Caddy sets the server-only marker on its own refusals; public/index.php sets it for a declared overflow.
        if (! $declared && $request->server->get('ORBIT_BODY_TOO_LARGE') !== '1') {
            return $next($request);
        }

        Log::warning('Gateway refused a request body over the size limit.', [
            'request_id' => $request->attributes->get('orbit.request_id'),
            'method' => $request->getRealMethod(),
            'path' => '/'.ltrim($request->path(), '/'),
            'peer' => $request->server->get('REMOTE_ADDR'),
            'declared_length' => is_numeric($length) ? (int) $length : null,
            'refused_by' => ValidateRequestBodySize::exceedsLimit($length) ? 'declared' : 'streamed',
        ]);

        return ApiErrorResponse::make($request, 'http.413', 'The request body is too large.', new \stdClass, 413);
    }
}
