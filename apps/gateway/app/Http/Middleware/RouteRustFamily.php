<?php

declare(strict_types=1);

namespace App\Http\Middleware;

use App\Http\Requests\Activities\ListActivitiesRequest;
use App\Http\Requests\Operations\StartsOperation;
use App\Http\Requests\Routes\RemoveRouteRequest;
use App\Http\Requests\Routes\SetRouteTargetRequest;
use App\Http\Requests\Routes\StoreRouteRequest;
use App\Http\Requests\Routes\UpdateRouteRequest;
use App\Http\Responses\ApiErrorResponse;
use App\Infrastructure\Engine\RustFirewallStarts;
use App\Infrastructure\Processes\CommandDeadline;
use App\Infrastructure\Routes\RustRouteCreatePlan;
use App\Infrastructure\Routes\RustRouteTargetPlan;
use App\Infrastructure\Routes\RustRouteUpdatePlan;
use App\Infrastructure\Routes\RustRouteWithdrawalPlan;
use App\Models\Node;
use Closure;
use Illuminate\Http\Client\ConnectionException;
use Illuminate\Http\Request;
use Illuminate\Routing\Route;
use Illuminate\Support\Facades\Http;
use LogicException;
use Symfony\Component\HttpFoundation\Response;

/** HTTP and MCP enter the same API route after access checks. Only the selected backend may admit a write. */
final readonly class RouteRustFamily
{
    public function __construct(private CommandDeadline $deadline) {}

    /** @param Closure(Request): Response $next */
    public function handle(Request $request, Closure $next, string $family): Response
    {
        $socket = config()->string("orbit.rust_family_sockets.{$family}");
        if ($socket === '') {
            return $next($request);
        }

        $route = $request->route();
        if (! $route instanceof Route) {
            throw new LogicException('Family routing requires a matched API route.');
        }
        if ($route->named('route:target:set') && ! config()->boolean('orbit.rust_route_target_set')) {
            return $next($request);
        }

        if ($family === 'route' && $route->named('route:update')) {
            return app(HandleOperationIdempotency::class)->handle($request,
                fn (Request $request): Response => $this->forward($request, $next, $family, $socket, $route));
        }

        return $this->forward($request, $next, $family, $socket, $route);
    }

    private function forward(Request $request, Closure $next, string $family, string $socket, Route $route): Response
    {
        // Use the matched route, never an address or a forwarding header supplied by the caller.
        $path = $route->uri();
        foreach ($route->parameterNames() as $name) {
            $path = str_replace('{'.$name.'}', rawurlencode((string) $route->originalParameter($name)), $path);
        }
        if ($family === 'activity') {
            // Validate the same Laravel input as the controller, including a JSON body on GET.
            $query = $route->named('activity:list')
                ? http_build_query(app(ListActivitiesRequest::class)->validated(), '', '&', PHP_QUERY_RFC3986)
                : '';
            $body = '';
        } elseif ($family === 'route') {
            $query = '';
            $target = (int) $route->originalParameter('route');
            $plan = match ($route->getName()) {
                'route:destroy' => app(RustRouteWithdrawalPlan::class)->capture(app(RemoveRouteRequest::class), $target),
                'route:update' => app(RustRouteUpdatePlan::class)->capture(app(UpdateRouteRequest::class), $target),
                'route:target:set' => app(RustRouteTargetPlan::class)->capture(app(SetRouteTargetRequest::class), $target),
                default => app(RustRouteCreatePlan::class)->capture(app(StoreRouteRequest::class)),
            };
            if ($plan === null) {
                return $next($request);
            }
            $body = json_encode($plan, JSON_THROW_ON_ERROR | JSON_UNESCAPED_SLASHES);
        } else {
            $query = $request->server->getString('QUERY_STRING');
            // Firewall writes consume parsed FormRequest input. Retry identity uses the public request below.
            $body = $request->isMethodSafe() ? $request->getContent() : json_encode((object) $request->all(), JSON_THROW_ON_ERROR | JSON_PRESERVE_ZERO_FRACTION);
        }
        $url = 'http://127.0.0.1/'.$path.($query === '' ? '' : '?'.$query);
        $headers = [
            'X-Orbit-Ingress-Peer' => $request->server->getString('REMOTE_ADDR'),
            'X-Orbit-Request-Id' => $request->attributes->getString('orbit.request_id'),
        ];
        $start = StartsOperation::forRoute($route);
        $node = $route->parameter('node');
        if ($family === 'firewall' && $node instanceof Node && $start !== null && config()->string('orbit.rust_engine_socket') !== '') {
            $headers['X-Orbit-Firewall-Swamp'] = RustFirewallStarts::context($node, $start->kind);
        }
        if ($start?->keyed) {
            $identity = HandleOperationIdempotency::identity($request, $route, $start);
            if ($identity !== null) {
                $headers['Idempotency-Key'] = $identity['key'];
                $headers['X-Orbit-Ingress-Fingerprint'] = $identity['fingerprint'];
            }
        }

        try {
            $upstream = Http::withoutRedirecting()->connectTimeout(1)->timeout($this->deadline->cap(15))
                ->withOptions(['proxy' => '', 'curl' => [CURLOPT_UNIX_SOCKET_PATH => $socket]])
                ->withHeaders($headers)->acceptJson()->withBody($body)->send($request->method(), $url);
        } catch (ConnectionException) {
            $code = $family.'.gateway_unavailable';
            $request->attributes->set('orbit.error_code', $code);

            return ApiErrorResponse::make($request, $code, 'The Gateway could not reach the handler for this family.', [], 503);
        }

        if ($family === 'route' && $route->named('route:update') && ! isset($plan['retry_of'])
            && $upstream->status() === 409 && $upstream->json('error.code') === 'route.executor_unavailable') {
            return $next($request);
        }

        if ($upstream->failed()) {
            $request->attributes->set('orbit.error_code', $upstream->json('error.code'));
            $request->attributes->set('orbit.error_message', $upstream->json('error.message'));
        }

        return response($upstream->body(), $upstream->status(), ['Content-Type' => 'application/json']);
    }
}
