<?php

declare(strict_types=1);

namespace App\Infrastructure\Routes;

use App\Actions\Routes\RouteRemovalState;
use App\Domain\Certificates\LeafCertificateSigner;
use App\Domain\Routes\NativeRouteRemovalAdmission;
use App\Domain\Routes\RoutePublication;
use App\Domain\Routes\RouteStatus;
use App\Domain\Routes\RouteUpdateEngineFlow;
use App\Domain\Shared\ResourceOperationException;
use App\Http\Requests\Routes\RemoveRouteRequest;
use App\Infrastructure\AppDev\DevelopmentSite;
use App\Infrastructure\AppDev\DevelopmentSiteRepository;
use App\Models\Node;
use App\Models\Route;
use Illuminate\Support\Facades\DB;

/** Read-only publication snapshot; only Rust writes the withdrawal Operation and holds. */
final readonly class RustRouteWithdrawalPlan
{
    /** @return array<string,mixed> */
    public function capture(RemoveRouteRequest $request, int $id): array
    {
        return DB::transaction(function () use ($request, $id): array {
            $route = Route::query()->with(['targets.instance.node'])->findOrFail($id);
            if ($request->offline() || $route->cluster_id !== null || ! $route->hasWebRoot()
                || $route->publication !== RoutePublication::Private || $route->status !== RouteStatus::Active
                || ! $route->sites_published || $route->targets->count() !== 1) {
                throw new ResourceOperationException('route.rust_scope_unsupported', 'This handler requires a published private secondary Route.', 422);
            }
            app(RouteRemovalState::class)->assertNoOpenTransfer($route);
            app(RouteRemovalState::class)->assertStandaloneRemovalAllowed($route, false);
            RouteUpdateEngineFlow::assertNotFenced($route);
            $caller = $request->user();
            [$node, $input] = app(NativeRouteRemovalAdmission::class)->capture('route.destroy', $route, false, $caller instanceof Node ? $caller : null);
            if ($input['execution_secrets'] !== []) {
                throw new ResourceOperationException('route.rust_scope_unsupported', 'The private withdrawal requires execution secrets.', 422);
            }
            $sibling = app(DevelopmentSiteRepository::class)->all()->first(static fn (DevelopmentSite $site): bool =>
                $site->nodeId === $node && ! $site->publicListener && ! $site->unavailable
                && $site->domain !== $route->domain && ! str_starts_with($site->domain, '*.'));
            $input['rust_sibling'] = $sibling === null ? null : ['address' => $sibling->nodeAddress, 'domain' => $sibling->domain];
            $input['rust_root_certificate'] = app(LeafCertificateSigner::class)->rootCertificate();

            return [
                'route_id' => $route->id,
                'node_id' => $node,
                'updated_at' => $route->getRawOriginal('updated_at'),
                'plan' => $input,
            ];
        });
    }
}
