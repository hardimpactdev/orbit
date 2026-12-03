<?php

declare(strict_types=1);

namespace App\Http\Middleware;

use App\Data\Schedules\ScheduleData;
use App\Domain\Broadcasting\RecordEventBroadcaster;
use App\Domain\Broadcasting\RecordEventType;
use App\Domain\Broadcasting\RustRecordOutbox;
use App\Domain\DatabaseConnections\DatabaseDriver;
use App\Domain\DatabaseConnections\RustDatabaseScope;
use App\Domain\DatabaseServers\DatabaseServerProcess;
use App\Domain\Instances\RustInstanceAdmission;
use App\Domain\Operations\OperationVersions;
use App\Domain\Operations\RustGatewayRouting;
use App\Domain\Processes\ProcessSpecification;
use App\Domain\Processes\ProcessTargetResolver;
use App\Domain\Schedules\RustScheduleCron;
use App\Http\Requests\Activities\ListActivitiesRequest;
use App\Http\Requests\DatabaseConnections\StoreDatabaseConnectionRequest;
use App\Http\Requests\DatabaseConnections\StoreDatabaseUserRequest;
use App\Http\Requests\DatabaseServers\StoreDatabaseServerRequest;
use App\Http\Requests\Operations\StartsOperation;
use App\Http\Requests\Routes\RemoveRouteRequest;
use App\Http\Requests\Routes\SetRouteTargetRequest;
use App\Http\Requests\Routes\StoreRouteRequest;
use App\Http\Requests\Routes\UpdateRouteRequest;
use App\Http\Requests\Schedules\EmptyScheduleRequest;
use App\Http\Responses\ApiErrorResponse;
use App\Infrastructure\Http\PassThroughCurlFactory;
use App\Infrastructure\Processes\CommandDeadline;
use App\Infrastructure\Routes\RustRouteCreatePlan;
use App\Infrastructure\Routes\RustRouteTargetPlan;
use App\Infrastructure\Routes\RustRouteUpdatePlan;
use App\Infrastructure\Routes\RustRouteWithdrawalPlan;
use App\Models\DatabaseServer;
use App\Models\Node;
use App\Models\Schedule;
use Closure;
use GuzzleHttp\Exception\ConnectTimeoutException;
use GuzzleHttp\Handler\CurlHandler;
use GuzzleHttp\TransferStats;
use Illuminate\Http\Client\ConnectionException;
use Illuminate\Http\Client\RequestException;
use Illuminate\Http\Request;
use Illuminate\Routing\Route;
use Illuminate\Support\Facades\Http;
use LogicException;
use Symfony\Component\HttpFoundation\Response;

/** HTTP and MCP enter the same API route after access checks. Only the selected backend may admit a write. */
final readonly class RouteRustFamily
{
    public function __construct(private CommandDeadline $deadline) {}

    private const array PUBLIC_OPERATIONS = [
        'GET' => [
            'conn:environment:session' => ['conn', 'conn.session_hold'],
        ],
        'POST' => [
            'firewall:allow' => ['firewall', 'firewall.allow'],
            'firewall:deny' => ['firewall', 'firewall.deny'],
            'firewall:remove' => ['firewall', 'firewall.remove'],
            'database:query' => ['database', 'database.read'],
            'database:import' => ['database_import', 'database.import'],

            'conn:launch:create' => ['conn', 'conn.launch'],
            'conn:launch:cancel' => ['conn', 'conn.launch'],
            'conn:launch:retry' => ['conn', 'conn.launch'],
            'conn:operation:cancel' => ['conn', 'conn.operation_cancel'],
            'conn:environment:cleanup' => ['conn', 'conn.gateway_sessions_revoke'],
            'conn:pairing:create' => ['conn', 'conn.pairing_create'],
            'conn:pairing:revoke' => ['conn', 'conn.pairing_revoke'],

            'project:maintenance:inspect' => ['project', 'project.detect'],
            'project:maintenance:routine' => ['project', 'project.routine'],
            'project:pr-merge' => ['project', 'project.pr_merge'],
        ],
    ];

    private const array ANALYTICS_OPERATIONS = [
        'POST' => [
            'analytics:update' => ['analytics', 'analytics.update'],
        ],
    ];

    private const array METRICS_OPERATIONS = [
        'POST' => [
            'metrics:credentials:reset' => ['metrics', 'metrics.credentials_reset'],
        ],
    ];

    private const array WEBSOCKET_OPERATIONS = [
        'POST' => [
            'websocket:sync' => ['websocket', 'websocket.sync'],
            'websocket:app:create' => ['websocket', 'websocket.app_create'],
            'websocket:app:rotate' => ['websocket', 'websocket.app_rotate'],
        ],
        'DELETE' => [
            'websocket:app:destroy' => ['websocket', 'websocket.app_destroy'],
        ],
    ];

    /** @return array{family: string, socket: string}|null */
    public static function publicBackend(Request $request): ?array
    {
        $route = $request->route();
        if (! $route instanceof Route) {
            return null;
        }

        $name = $route->getName();
        $capability = $name === null ? null : (self::PUBLIC_OPERATIONS[$request->method()][$name]
            ?? self::ANALYTICS_OPERATIONS[$request->method()][$name]
            ?? self::METRICS_OPERATIONS[$request->method()][$name]
            ?? self::WEBSOCKET_OPERATIONS[$request->method()][$name]
            ?? null);
        if ($capability === null) {
            return null;
        }

        $kind = StartsOperation::forRoute($route)?->requestKind($request) ?? $capability[1];
        if (RustGatewayRouting::excludes($kind)) {
            return null;
        }

        $family = $capability[0];
        $socket = RustGatewayRouting::socket($family);

        return $socket === '' ? null : ['family' => $family, 'socket' => $socket];
    }

    public function passThrough(Request $request, string $family, string $socket): Response
    {
        RustRecordOutbox::deferUntilResponse();
        $request->attributes->set('orbit.public_passthrough', true);
        $headers = ['X-Orbit-Ingress-Peer' => $request->server->getString('REMOTE_ADDR')];
        foreach (['Accept', 'Content-Type', 'Idempotency-Key', 'X-Orbit-Request-Id', 'X-Orbit-Client', 'X-Orbit-Client-Version'] as $name) {
            if ($request->headers->has($name)) {
                $headers[$name] = $request->headers->all($name);
            }
        }

        $connectionError = null;
        $target = $request->getRequestUri();
        try {
            $timeout = $this->deadline->cap(15);
            if ($request->routeIs('project:pr-merge')) {
                // Both listeners run on the Gateway. Leave time to finish the Activity and return the response.
                $headers['X-Orbit-Merge-Deadline-Ms'] = (string) (int) ((microtime(true) + $timeout - 0.25) * 1000);
            }
            $upstream = Http::withoutRedirecting()->connectTimeout(1)->timeout($timeout)
                ->setHandler(new CurlHandler(['handle_factory' => new PassThroughCurlFactory($target)]))
                ->withOptions([
                    'expect' => false,
                    'proxy' => '',
                    'on_stats' => static function (TransferStats $stats) use (&$connectionError): void {
                        $connectionError = $stats->getHandlerErrorData();
                    },
                    'curl' => [CURLOPT_UNIX_SOCKET_PATH => $socket],
                    'body' => $request->getContent(),
                ])->withHeaders($headers)->send($request->method(), 'http://127.0.0.1'.$target);
        } catch (ConnectionException|RequestException $exception) {
            // These failures occur before the request can reach Rust.
            $request->attributes->set('orbit.audit_connect_failure', $connectionError === 7
                || $exception->getPrevious() instanceof ConnectTimeoutException);
            $code = $family.'.gateway_unavailable';
            $request->attributes->set('orbit.error_code', $code);

            return ApiErrorResponse::make($request, $code, 'The Gateway could not reach the handler for this family.', [], 503);
        }

        $response = response($upstream->body(), $upstream->status(), array_intersect_key(
            array_change_key_case($upstream->headers()),
            array_fill_keys(['content-type', 'x-orbit-request-id', 'location', 'retry-after', 'cache-control'], true),
        ));

        return app(AnnounceDesiredCliVersion::class)->afterPassThrough(
            $request, $response, $upstream->failed() ? $upstream->json('error.code') : null,
        );
    }

    /** @param Closure(Request): Response $next */
    public function handle(Request $request, Closure $next, string $family): Response
    {
        $socket = RustGatewayRouting::socket($family);
        if ($socket === '') {
            return $next($request);
        }

        $route = $request->route();
        if (! $route instanceof Route) {
            throw new LogicException('Family routing requires a matched API route.');
        }
        $operation = StartsOperation::forRoute($route);
        if ($family === 'process' && $operation === null) {
            return $next($request);
        }
        if ($operation !== null && RustGatewayRouting::excludes($operation->requestKind($request))) {
            return $next($request);
        }

        if ($family === 'instance') {
            RustInstanceAdmission::select($request, $route);

            return $next($request);
        }

        if ($family === 'database_server_create' && ! $this->freshValkey($request)) {
            return $next($request);
        }

        if (in_array($family, ['database_server', 'database_server_create'], true)) {
            $reply = $this->forward($request, $family, $socket);
            // These declines are returned before Rust admits the operation.
            if ($reply->getStatusCode() === 409 && in_array($request->attributes->get('orbit.error_code'), [
                'database.candidate_scope_unavailable', 'database.executor_unavailable',
            ], true)) {
                $request->attributes->remove('orbit.error_code');
                $request->attributes->remove('orbit.error_message');

                return $next($request);
            }

            return $reply;
        }

        if ($family === 'database') {
            return app(HandleOperationIdempotency::class)->handle(
                $request, function (Request $request) use ($route, $socket, $next): Response {
                    $input = RustDatabaseScope::input($route);
                    if ($input === null) {
                        return $next($request);
                    }

                    $reply = $this->forward($request, 'database', $socket, $input === [] ? null : $input);
                    // The listener emits this only from pre-admission checks, before it records any Operation.
                    if ($reply->getStatusCode() === 422 && in_array($request->attributes->get('orbit.error_code'), [
                        'database.candidate_scope_unsupported', 'database.candidate_scope',
                    ], true)) {
                        $request->attributes->remove('orbit.error_code');
                        $request->attributes->remove('orbit.error_message');

                        return $next($request);
                    }

                    return $reply;
                },
            );
        }

        if ($family === 'database_create') {
            $server = config()->string('orbit.rust_database_create_server');
            if ($server === '' || $request->input('server') !== $server) {
                return $next($request);
            }

            return app(HandleOperationIdempotency::class)->handle(
                $request, function (Request $request) use ($server, $socket, $next): Response {
                    $input = app(StoreDatabaseConnectionRequest::class);
                    if (array_diff(array_keys($input->validationData()), ['slug', 'server']) !== []
                        || ! DatabaseServer::query()->where('slug', $server)->where('driver', DatabaseDriver::Pgsql->value)->exists()) {
                        return $next($request);
                    }

                    return $this->forward($request, 'database', $socket);
                },
            );
        }

        if ($family === 'database_user_create') {
            $input = app(StoreDatabaseUserRequest::class)->payload();
            if (! $input->readOnly || $input->replication) {
                return $next($request);
            }

            $reply = $this->forward($request, 'database_user', $socket);
            if ($request->attributes->get('orbit.error_code') === 'database.candidate_scope_unavailable') {
                $request->attributes->remove('orbit.error_code');
                $request->attributes->remove('orbit.error_message');

                return $next($request);
            }

            return $reply;
        }

        if ($family === 'route' && ! $route->named('route:create', 'route:update', 'route:destroy', 'route:target:set')) {
            return $next($request);
        }

        if ($family === 'route') {
            return app(HandleOperationIdempotency::class)->handle($request, fn (Request $request): Response => $this->forward($request, $family, $socket));
        }

        if ($family === 'schedule') {
            $schedule = $route->parameter('schedule');
            if (! $route->named('schedule:disable') || ! $schedule instanceof Schedule || $schedule->target_type !== Node::class || RustScheduleCron::owns($schedule)) {
                return $next($request);
            }

            return app(HandleOperationIdempotency::class)->handle($request, fn (Request $request): Response => $this->forward($request, $family, $socket, schedule: $schedule));
        }

        return $this->forward($request, $family, $socket);
    }

    private function freshValkey(Request $request): bool
    {
        $nodeId = (int) config()->string('orbit.rust_database_server_create_node');
        if ($nodeId < 1 || $request->input('driver') !== 'redis'
            || $request->input('tag', StoreDatabaseServerRequest::DEFAULT_VALKEY_TAG) !== StoreDatabaseServerRequest::DEFAULT_VALKEY_TAG
            || $request->input('node_id') !== $nodeId) {
            return false;
        }

        $data = app(StoreDatabaseServerRequest::class)->payload();
        if (DatabaseServer::query()->where('slug', $data->slug)->exists()) {
            return false;
        }

        $node = Node::query()->findOrFail($data->nodeId);
        $target = app(ProcessTargetResolver::class)->forNodeAdmission($node);
        DatabaseServerProcess::validatePrivateAddresses($node);
        $server = new DatabaseServer(['slug' => $data->slug, 'tag' => $data->tag, 'port' => $data->port, 'driver' => DatabaseDriver::Redis]);
        app(ProcessSpecification::class)->attributes(
            DatabaseServerProcess::valkeyData($server, $node, $data->slug, DatabaseServerProcess::volume($data->slug)),
            $target,
        );

        return true;
    }

    /** @param array<string, mixed>|null $privateInput */
    public function forward(Request $request, string $family, string $socket, ?array $privateInput = null, ?Schedule $schedule = null): Response
    {
        $route = $request->route();
        if (! $route instanceof Route) {
            throw new LogicException('Family routing requires a matched API route.');
        }
        // Use the matched route, never an address or a forwarding header supplied by the caller.
        $path = $route->uri();
        foreach ($route->parameterNames() as $name) {
            $path = str_replace('{'.$name.'}', rawurlencode((string) $route->originalParameter($name)), $path);
        }
        $contentType = 'application/json';
        if ($privateInput !== null) {
            $query = '';
            $body = json_encode($privateInput, JSON_THROW_ON_ERROR);
        } elseif ($schedule !== null) {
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
        } elseif ($family === 'route') {
            $query = '';
            $id = (int) $route->originalParameter('route');
            $plan = match ($route->getName()) {
                'route:create' => app(RustRouteCreatePlan::class)->capture(app(StoreRouteRequest::class)),
                'route:update' => app(RustRouteUpdatePlan::class)->capture(app(UpdateRouteRequest::class), $id),
                'route:target:set' => app(RustRouteTargetPlan::class)->capture(app(SetRouteTargetRequest::class), $id),
                'route:destroy' => app(RustRouteWithdrawalPlan::class)->capture(app(RemoveRouteRequest::class), $id),
                default => throw new LogicException('Unsupported Rust Route mutation.'),
            };
            if ($plan === null) {
                $request->attributes->set('orbit.error_code', 'route.rust_scope_unsupported');

                return ApiErrorResponse::make($request, 'route.rust_scope_unsupported', 'This Route is outside the configured Rust handler scope.', [], 422);
            }
            $body = json_encode($plan, JSON_THROW_ON_ERROR);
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
