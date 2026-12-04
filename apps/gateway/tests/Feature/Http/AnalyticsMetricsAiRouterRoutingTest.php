<?php

declare(strict_types=1);

use App\Domain\Operations\OperationBroadcaster;
use App\Http\Middleware\RouteRustFamily;
use App\Models\Operation;
use Illuminate\Http\Request;
use Illuminate\Support\Facades\Route;

it('keeps non-operation routes and the excluded AI Router task guard off the Rust socket', function (string $name): void {
    config([
        'orbit.rust_families' => 'analytics,metrics,ai_router',
        'orbit.rust_socket' => '/test/backend.sock',
        'orbit.rust_excluded_operations' => 'ai_router.task_guard,instance.start,node.add,instance.fleet',
    ]);

    $route = Route::getRoutes()->getByName($name);
    expect($route)->not->toBeNull();
    expect($route->gatherMiddleware())->not->toContain(
        RouteRustFamily::class.':analytics',
        RouteRustFamily::class.':metrics',
        RouteRustFamily::class.':ai_router',
    );

    $request = Request::create('/'.$route->uri(), $route->methods()[0]);
    $request->setRouteResolver(static fn () => $route);
    expect(RouteRustFamily::publicBackend($request))->toBeNull();
})->with([
    'analytics:credentials',
    'analytics:credentials:set',
    'analytics:credentials:unset',
    'metrics:status',
    'metrics:credentials',
    'ai-router:status',
    'ai-router:setup',
    'ai-router:destroy',
    'ai-router:account:enable',
    'ai-router:account:disable',
    'ai-router:task-guard',
]);

it('selects only the converted Metrics reset when its family is enabled', function (): void {
    config([
        'orbit.rust_families' => 'analytics,metrics,ai_router',
        'orbit.rust_socket' => '/test/backend.sock',
    ]);
    $route = Route::getRoutes()->getByName('metrics:credentials:reset');
    $request = Request::create('/api/v1/metrics/credentials/reset', 'POST');
    $request->setRouteResolver(static fn () => $route);

    expect(RouteRustFamily::publicBackend($request))->toBe(['family' => 'metrics', 'socket' => '/test/backend.sock']);
    config(['orbit.rust_families' => 'analytics']);
    expect(RouteRustFamily::publicBackend($request))->toBeNull();
});

it('forwards Analytics update only when its operation is enabled', function (): void {
    config([
        'orbit.rust_families' => 'analytics',
        'orbit.rust_socket' => '/test/backend.sock',
    ]);
    $route = Route::getRoutes()->getByName('analytics:update');
    $request = Request::create('/api/v1/analytics/update', 'POST');
    $request->setRouteResolver(static fn () => $route);

    expect(RouteRustFamily::publicBackend($request))->toBe(['family' => 'analytics', 'socket' => '/test/backend.sock']);
    config(['orbit.rust_excluded_operations' => 'analytics.update']);
    expect(RouteRustFamily::publicBackend($request))->toBeNull();
});

it('forwards Analytics enable only for the selected operation', function (): void {
    config([
        'orbit.rust_families' => 'analytics',
        'orbit.rust_socket' => '/test/backend.sock',
    ]);
    $route = Route::getRoutes()->getByName('instance:analytics:enable');
    $request = Request::create('/api/v1/instances/42/analytics', 'POST');
    $request->setRouteResolver(static fn () => $route);

    expect(RouteRustFamily::publicBackend($request))->toBe(['family' => 'analytics', 'socket' => '/test/backend.sock']);
    config(['orbit.rust_excluded_operations' => 'analytics.enable']);
    expect(RouteRustFamily::publicBackend($request))->toBeNull();
});

it('forwards Analytics disable only for the selected operation', function (): void {
    config([
        'orbit.rust_families' => 'analytics',
        'orbit.rust_socket' => '/test/backend.sock',
    ]);
    $route = Route::getRoutes()->getByName('instance:analytics:disable');
    $request = Request::create('/api/v1/instances/42/analytics', 'DELETE');
    $request->setRouteResolver(static fn () => $route);

    expect(RouteRustFamily::publicBackend($request))->toBe(['family' => 'analytics', 'socket' => '/test/backend.sock']);
    config(['orbit.rust_excluded_operations' => 'analytics.disable']);
    expect(RouteRustFamily::publicBackend($request))->toBeNull();
});

it('forwards Metrics enable only for the selected operation', function (): void {
    config([
        'orbit.rust_families' => 'metrics',
        'orbit.rust_socket' => '/test/backend.sock',
    ]);
    $route = Route::getRoutes()->getByName('metrics:enable');
    $request = Request::create('/api/v1/metrics', 'POST');
    $request->setRouteResolver(static fn () => $route);

    expect(RouteRustFamily::publicBackend($request))->toBe(['family' => 'metrics', 'socket' => '/test/backend.sock']);
    config(['orbit.rust_excluded_operations' => 'metrics.enable']);
    expect(RouteRustFamily::publicBackend($request))->toBeNull();
});

it('forwards Metrics disable only for the selected operation', function (): void {
    config([
        'orbit.rust_families' => 'metrics',
        'orbit.rust_socket' => '/test/backend.sock',
    ]);
    $route = Route::getRoutes()->getByName('metrics:disable');
    $request = Request::create('/api/v1/metrics', 'DELETE');
    $request->setRouteResolver(static fn () => $route);

    expect(RouteRustFamily::publicBackend($request))->toBe(['family' => 'metrics', 'socket' => '/test/backend.sock']);
    config(['orbit.rust_excluded_operations' => 'metrics.disable']);
    expect(RouteRustFamily::publicBackend($request))->toBeNull();
});

it('forwards Metrics exporter enable only for the selected operation', function (): void {
    config([
        'orbit.rust_families' => 'metrics',
        'orbit.rust_socket' => '/test/backend.sock',
    ]);
    $route = Route::getRoutes()->getByName('metrics:exporter:enable');
    $request = Request::create('/api/v1/metrics/exporters/2', 'PUT');
    $request->setRouteResolver(static fn () => $route);

    expect(RouteRustFamily::publicBackend($request))->toBe(['family' => 'metrics', 'socket' => '/test/backend.sock']);
    config(['orbit.rust_excluded_operations' => 'metrics.exporter_enable']);
    expect(RouteRustFamily::publicBackend($request))->toBeNull();
});

it('forwards Metrics exporter disable only for the selected operation', function (): void {
    config([
        'orbit.rust_families' => 'metrics',
        'orbit.rust_socket' => '/test/backend.sock',
    ]);
    $route = Route::getRoutes()->getByName('metrics:exporter:disable');
    $request = Request::create('/api/v1/metrics/exporters/2', 'DELETE');
    $request->setRouteResolver(static fn () => $route);

    expect(RouteRustFamily::publicBackend($request))->toBe(['family' => 'metrics', 'socket' => '/test/backend.sock']);
    config(['orbit.rust_excluded_operations' => 'metrics.exporter_disable']);
    expect(RouteRustFamily::publicBackend($request))->toBeNull();
});

it('stages Rust-owned Metrics and Analytics progress through the shared broadcast outbox', function (string $kind): void {
    config(['orbit.rust_direct_broadcast' => true]);
    $operation = new Operation(['kind' => $kind, 'state' => ['engine' => ['owner' => 'rust']]]);
    expect(OperationBroadcaster::stagesProgressInTransaction($operation))->toBeTrue();
    $native = new Operation(['kind' => $kind, 'state' => []]);
    expect(OperationBroadcaster::stagesProgressInTransaction($native))->toBeFalse();
})->with(['metrics.enable', 'metrics.disable', 'metrics.exporter_enable', 'metrics.exporter_disable', 'analytics.enable', 'analytics.disable']);
