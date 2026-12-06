<?php

declare(strict_types=1);

namespace Orbit\Extensions\AiRouter\Infrastructure;

use App\Actions\Routes\DestroyRouteAction;
use App\Domain\AppDev\DevelopmentProjectionOperationLock;
use App\Domain\Routes\RouteStatus;
use App\Infrastructure\Caddy\Build\NodeCaddyBuildPending;
use App\Models\Node;
use App\Models\Route;
use Closure;
use Illuminate\Support\Facades\DB;
use Orbit\Extensions\AiRouter\Domain\AiRouterHostnameRoute;
use Throwable;

/**
 * Moves the collector hostname from the custom proxy Route that serves it to the collector site without a
 * gap (ADR 0145). A Node Caddy build refuses both sites for one address, so the takeover withdraws the
 * Route's site in stored state and the collector build swaps both sites in one reload. The Route is then
 * removed like any other.
 */
final readonly class AiRouterRouteTakeover
{
    public function __construct(
        private DevelopmentProjectionOperationLock $projection,
        private DestroyRouteAction $removal,
        private AiRouterHostnameRoute $routes = new AiRouterHostnameRoute,
    ) {}

    /**
     * Withdraws the Route's site in stored state and runs the collector build, which renders the collector
     * site instead. When the build fails, the Route keeps its state and the live Caddyfile never changed.
     *
     * @param  Closure(): void  $publish
     */
    public function publish(Route $route, Node $node, Closure $publish): void
    {
        $this->projection->run(function () use ($route, $node, $publish): void {
            // Another operation may have changed the Route since enable checked it.
            if ($this->routes->takeoverCandidate($node)?->id !== $route->id) {
                $publish();

                return;
            }

            $previous = $this->withdraw($route);

            try {
                $publish();
            } catch (Throwable $exception) {
                // A pending publication may still serve the name from the collector site: restoring the Route then would
                // render the same hostname twice in the next build.
                if (! self::pending($exception)) {
                    $this->restore($route, $previous);
                }

                throw $exception;
            }
        });
    }

    /** Removes the Route's DNS answer, certificate, and record once the collector site serves its name. */
    public function remove(Route $route): void
    {
        $fresh = Route::query()->find($route->id);

        if ($fresh instanceof Route) {
            $this->removal->execute($fresh);
        }
    }

    /** @return array{status: RouteStatus, sites_published: bool} */
    private function withdraw(Route $route): array
    {
        $previous = DB::transaction(static function () use ($route): array {
            $locked = Route::query()->lockForUpdate()->findOrFail($route->id);
            $previous = ['status' => $locked->status, 'sites_published' => $locked->sites_published];
            $locked->update(['status' => RouteStatus::Retiring, 'sites_published' => false]);

            return $previous;
        });

        return $previous;
    }

    /** @param array{status: RouteStatus, sites_published: bool} $previous */
    private function restore(Route $route, array $previous): void
    {
        DB::transaction(static function () use ($route, $previous): void {
            Route::query()->lockForUpdate()->findOrFail($route->id)->update($previous);
        });
    }

    private static function pending(?Throwable $exception): bool
    {
        for (; $exception instanceof Throwable; $exception = $exception->getPrevious()) {
            if ($exception instanceof NodeCaddyBuildPending) {
                return true;
            }
        }

        return false;
    }
}
