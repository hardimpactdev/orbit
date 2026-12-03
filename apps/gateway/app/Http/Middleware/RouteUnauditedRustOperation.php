<?php

declare(strict_types=1);

namespace App\Http\Middleware;

use Closure;
use Illuminate\Http\Request;
use Illuminate\Routing\Route;
use Symfony\Component\HttpFoundation\Response;

/** Forward public operations whose routes explicitly opt out of command Activity. */
final readonly class RouteUnauditedRustOperation
{
    public function __construct(private RouteRustFamily $routing) {}

    /** @param Closure(Request): Response $next */
    public function handle(Request $request, Closure $next): Response
    {
        $route = $request->route();
        if (! $route instanceof Route || ! in_array(RecordCommandActivity::class, $route->excludedMiddleware(), true)) {
            return $next($request);
        }

        $backend = RouteRustFamily::publicBackend($request);

        return $backend === null ? $next($request) : $this->routing->passThrough($request, $backend['family'], $backend['socket']);
    }
}
