<?php

declare(strict_types=1);

namespace App\Http\Middleware;

use App\Domain\Gateway\ExactRequestBody;
use App\Http\Responses\ApiErrorResponse;
use Closure;
use Illuminate\Container\Attributes\Tag;
use Illuminate\Http\Request;
use Symfony\Component\HttpFoundation\Response;

/** MCP envelopes and contributed exact bodies ({@see ExactRequestBody}) enforce their own bounded limits after authorization. */
final class ValidateRequestBodySize
{
    /** The MCP envelopes, which the MCP server bounds after active-peer authorization. */
    private const array MCP_PATHS = ['mcp', 'mcp/search'];

    private const string EXACT_BODY = 'orbit.exact_body';

    /** @param iterable<ExactRequestBody> $bodies */
    public function __construct(
        #[Tag(ExactRequestBody::class)] private readonly iterable $bodies,
    ) {}

    /** @param Closure(Request): Response $next */
    public function handle(Request $request, Closure $next): Response
    {
        if ($request->server->get('ORBIT_BODY_TOO_LARGE') === '1'
            || (self::exceedsLimit($request->server->get('CONTENT_LENGTH')) && ! self::keepsExactBody($request))) {
            return $this->reject($request);
        }

        if ($request->server->has('ORBIT_STREAMED_JSON_TYPE') && $request->server->get('CONTENT_LENGTH') === '') {
            $this->readStreamedBody($request);
        }

        return $next($request);
    }

    private function readStreamedBody(Request $request): void
    {
        // php://input can be reopened. Read in blocks so the web limit also
        // applies to methods and content types whose bodies PHP ignores.
        $stream = $request->getContent(true);
        while (! feof($stream)) {
            if (fread($stream, 8192) === false) {
                throw new \RuntimeException('Could not read the request body.');
            }
        }
        fclose($stream);

        $type = $request->server->get('ORBIT_STREAMED_JSON_TYPE');
        if (is_string($type) && $type !== '') {
            $request->headers->set('Content-Type', $type);
            $request->server->set('CONTENT_TYPE', $type);
            $request->request->replace($request->json()->all());
            $request->setJson($request->request);
            $request->setMethod($request->getRealMethod());
        }
    }

    /** An oversized request records no command Activity: its access and target cannot be known without the body. */
    private function reject(Request $request): Response
    {
        return ApiErrorResponse::make($request, 'http.413', 'The request body is too large.', new \stdClass, 413);
    }

    public static function exceedsLimit(mixed $length): bool
    {
        $limit = ini_parse_quantity((string) ini_get('post_max_size'));

        return $limit > 0 && is_numeric($length) && $length > $limit;
    }

    /**
     * Whether the request skips the PHP size check, string trimming, and empty-string conversion. The answer is kept on
     * the request, so the three middleware resolve the matchers once.
     */
    public static function keepsExactBody(Request $request): bool
    {
        $exact = $request->attributes->get(self::EXACT_BODY);
        if (! is_bool($exact)) {
            $exact = app(self::class)->matches($request->path());
            $request->attributes->set(self::EXACT_BODY, $exact);
        }

        return $exact;
    }

    private function matches(string $path): bool
    {
        if (in_array($path, self::MCP_PATHS, true)) {
            return true;
        }
        foreach ($this->bodies as $body) {
            if ($body->matches($path)) {
                return true;
            }
        }

        return false;
    }
}
