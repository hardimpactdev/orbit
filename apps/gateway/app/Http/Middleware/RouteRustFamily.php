<?php

declare(strict_types=1);

namespace App\Http\Middleware;

use App\Data\Schedules\ScheduleData;
use App\Domain\Broadcasting\RecordEventBroadcaster;
use App\Domain\Broadcasting\RecordEventType;
use App\Domain\Operations\OperationVersions;
use App\Http\Requests\Activities\ListActivitiesRequest;
use App\Http\Requests\Operations\StartsOperation;
use App\Http\Requests\Schedules\EmptyScheduleRequest;
use App\Http\Responses\ApiErrorResponse;
use App\Infrastructure\Engine\RustFirewallStarts;
use App\Infrastructure\Processes\CommandDeadline;
use App\Models\Node;
use App\Models\Schedule;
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
        if ($family === 'schedule') {
            $schedule = $route->parameter('schedule');
            if (! $route->named('schedule:disable') || ! $schedule instanceof Schedule || $schedule->target_type !== Node::class) {
                return $next($request);
            }

            return app(HandleOperationIdempotency::class)->handle($request, fn (Request $request): Response => $this->forward($request, $route, $family, $socket, $schedule));
        }

        return $this->forward($request, $route, $family, $socket);
    }

    private function forward(Request $request, Route $route, string $family, string $socket, ?Schedule $schedule = null): Response
    {
        // Use the matched route, never an address or a forwarding header supplied by the caller.
        $path = $route->uri();
        foreach ($route->parameterNames() as $name) {
            $path = str_replace('{'.$name.'}', rawurlencode((string) $route->originalParameter($name)), $path);
        }
        $contentType = 'application/json';
        if ($schedule !== null) {
            app(EmptyScheduleRequest::class)->validated();
            $caller = $request->getUserResolver()();
            $query = '';
            $body = json_encode([
                'caller_node_id' => $caller instanceof Node ? $caller->id : null,
                'operation_version' => OperationVersions::admit('schedule.disable'),
            ], JSON_THROW_ON_ERROR);
        } elseif ($family === 'activity') {
            // Validate the same Laravel input as the controller, including a JSON body on GET.
            $query = $route->named('activity:list')
                ? http_build_query(app(ListActivitiesRequest::class)->validated(), '', '&', PHP_QUERY_RFC3986)
                : '';
            $body = '';
        } elseif ($family === 'firewall' && ! $request->isMethodSafe()) {
            $query = $request->server->getString('QUERY_STRING');
            // Firewall writes consume parsed FormRequest input. Retry identity uses the public request below.
            $body = json_encode((object) $request->all(), JSON_THROW_ON_ERROR | JSON_PRESERVE_ZERO_FRACTION);
        } else {
            $query = $request->server->getString('QUERY_STRING');
            $body = $request->getContent();
            $contentType = $request->headers->get('Content-Type') ?? 'application/json';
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
                ->withHeaders($headers)->acceptJson()->withBody($body, $contentType)->send($request->method(), $url);
        } catch (ConnectionException) {
            $code = $family.'.gateway_unavailable';
            $request->attributes->set('orbit.error_code', $code);

            return ApiErrorResponse::make($request, $code, 'The Gateway could not reach the handler for this family.', [], 503);
        }

        if ($upstream->failed()) {
            $request->attributes->set('orbit.error_code', $upstream->json('error.code'));
            $request->attributes->set('orbit.error_message', $upstream->json('error.message'));
        }

        if ($schedule !== null && $upstream->status() === 202 && $upstream->header('X-Orbit-Schedule-Changed') === '1') {
            $changed = $schedule->fresh();
            if ($changed instanceof Schedule) {
                app(RecordEventBroadcaster::class)->broadcast(RecordEventType::ScheduleUpdated, $changed->id, ScheduleData::fromModel($changed)->toArray());
            }
        }

        return response($upstream->body(), $upstream->status(), ['Content-Type' => 'application/json']);
    }
}
