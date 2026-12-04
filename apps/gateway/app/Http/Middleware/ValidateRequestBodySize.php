<?php

declare(strict_types=1);

namespace App\Http\Middleware;

use App\Domain\Gateway\ExactRequestBody;
use App\Http\Responses\ApiErrorResponse;
use App\Models\Node;
use Closure;
use Illuminate\Container\Attributes\Tag;
use Illuminate\Database\Eloquent\ModelNotFoundException;
use Illuminate\Http\Request;
use Illuminate\Routing\Route;
use Illuminate\Routing\Router;
use Symfony\Component\HttpFoundation\InputBag;
use Symfony\Component\HttpFoundation\Response;
use Symfony\Component\HttpKernel\Exception\MethodNotAllowedHttpException;
use Symfony\Component\HttpKernel\Exception\NotFoundHttpException;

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

    private function reject(Request $request): Response
    {
        $router = app(Router::class);
        try {
            $route = $router->getRoutes()->match($request);
            $middleware = $router->gatherRouteMiddleware($route);
            if (in_array(RecordCommandActivity::class, $middleware, true)) {
                $request->setRouteResolver(static fn () => $route);
                $errorCode = $this->oversizedErrorCode($request, $router, $route, in_array(RequireNodeAccess::class, $middleware, true));
                if ($errorCode !== null) {
                    app(RecordCommandActivity::class)->recordOversized($request, $errorCode);
                }
            }
        } catch (MethodNotAllowedHttpException|NotFoundHttpException) {
            // An unmatched request has no command to record.
        }

        return ApiErrorResponse::make($request, 'http.413', 'The request body is too large.', new \stdClass, 413);
    }

    /**
     * The error the command Activity records for an active peer, from the method, path and query alone, as a normal
     * request records it: `http.404` when a record the path binds is missing, `node_access.required` when the route's
     * node-access check denies the caller, `http.413` when it admits the caller, and null (no Activity) when the body
     * could change the answer or the check cannot run. Path bindings stay on the route, so the Activity names its subject.
     */
    private function oversizedErrorCode(Request $request, Router $router, Route $route, bool $checksAccess): ?string
    {
        $peer = RequireActiveWireGuardPeer::activePeer($request);
        if (! $peer instanceof Node) {
            return 'http.413';
        }

        // The body stays unread: input comes from the query string only.
        $request->setJson(new InputBag);
        $request->request->replace();
        $request->setUserResolver(static fn (): Node => $peer);

        try {
            $router->substituteImplicitBindings($router->substituteBindings($route));
            $admitted = $checksAccess ? app(RequireNodeAccess::class)->admitsUnreadBody($request) : true;
        } catch (ModelNotFoundException) {
            // A normal request fails route binding before the access check, and records `http.404`.
            return 'http.404';
        } catch (\Throwable) {
            // A failing lookup leaves access unproven.
            return null;
        }

        return match ($admitted) {
            true => 'http.413',
            false => 'node_access.required',
            null => null,
        };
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
