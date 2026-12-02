<?php

declare(strict_types=1);

namespace App\Infrastructure\Routes;

use App\Domain\Instances\InstanceState;
use App\Domain\Routes\NativeRouteTargetInput;
use App\Domain\Routes\RouteAssociationGuard;
use App\Domain\Routes\RouteProvenance;
use App\Domain\Routes\RoutePublication;
use App\Domain\Routes\RouteReconciliationGuard;
use App\Domain\Routes\RouteWebRoot;
use App\Domain\Shared\ResourceOperationException;
use App\Http\Requests\Routes\SetRouteTargetRequest;
use App\Infrastructure\Caddy\Build\NodeCaddyfileRenderer;
use App\Models\Instance;
use App\Models\Route;
use App\Models\RouteTarget;
use Illuminate\Database\Eloquent\Collection;
use Illuminate\Support\Facades\DB;

/** Read the stock publication plan against a prospective binding. Rust writes and rechecks the association. */
final readonly class RustRouteTargetPlan
{
    /** @return array<string,mixed> */
    public function capture(SetRouteTargetRequest $request, int $id): array
    {
        if ($request->isTargetSet()) {
            throw self::unsupported();
        }
        $targetId = $request->instanceId();

        return DB::transaction(function () use ($id, $targetId): array {
            $route = Route::query()->with(['targets.instance.node', 'targets.instance.project'])->findOrFail($id);
            $target = Instance::query()->with(['node', 'project'])->findOrFail($targetId);
            $node = $target->node;
            if (! $route->isApp() || $route->publication !== RoutePublication::Private || $route->provenance !== RouteProvenance::Explicit
                || ! $route->hasWebRoot() || ! $route->sites_published || $route->cluster_id !== null || $route->node_id !== $node->id
                || $node->cluster_id !== null || $route->targets->count() !== 1 || ! $target->placedOnAppDev()
                || ! is_string($node->tld) || ! str_ends_with($route->domain, '.'.$node->tld)) {
                throw self::unsupported();
            }

            RouteWebRoot::assertRetargetable($target);
            $previous = $route->targets->sole()->instance_id;
            if ($target->id !== $previous) {
                if ($route->project_id !== $target->project_id) {
                    throw new ResourceOperationException('route.target_app_conflict', 'The Route target must belong to the Route Project.', 409);
                }
                if ($target->status !== InstanceState::Active) {
                    throw new ResourceOperationException('route.target_inactive', 'The Route target must be active.', 409);
                }
                app(RouteAssociationGuard::class)->assertTargetsDetachable($route);
                app(RouteReconciliationGuard::class)->assertRouteMutable($route);
            }

            $before = app(NodeCaddyfileRenderer::class)->render($node);
            if (! $before->buildable()) {
                throw new ResourceOperationException('caddy.render_failed', 'The current Caddy catalog could not be rendered.', 409);
            }
            $candidate = clone $route;
            $member = new RouteTarget(['route_id' => $route->id, 'instance_id' => $target->id, 'position' => 0]);
            $candidate->setRelation('targets', new Collection([$member->setRelation('instance', $target)]));
            $captured = app(NativeRouteTargetInput::class)->capture($candidate, [
                'mode' => 'target', 'instance_id' => $target->id, 'previous_target_instance_ids' => [$previous],
            ], $target);
            if ($captured['execution_secrets'] !== []) {
                throw self::unsupported();
            }

            return [
                'route_id' => $route->id, 'node_id' => $node->id, 'updated_at' => $route->getRawOriginal('updated_at'),
                'web_root' => $route->web_root,
                'plan' => [
                    'route_id' => $route->id, 'instance_id' => $target->id, 'previous_target_instance_ids' => [$previous],
                    'instance_updated_at' => $target->getRawOriginal('updated_at'), 'checkout_path' => $target->checkout_path,
                    'catalog_caddy_sha256' => hash('sha256', $before->content), 'route_target' => $captured['intent'],
                    'certificates' => $captured['certificates'], 'participant_node_ids' => $captured['participant_node_ids'],
                    'execution_secrets' => [],
                ],
            ];
        });
    }

    private static function unsupported(): ResourceOperationException
    {
        return new ResourceOperationException('route.rust_scope_unsupported', 'This handler requires an existing private development Route and one target on its serving Node.', 422);
    }
}
