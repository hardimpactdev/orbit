<?php

declare(strict_types=1);

namespace App\Infrastructure\Routes;

use App\Domain\Instances\InstanceState;
use App\Domain\Operations\OperationVersions;
use App\Domain\Routes\NativeRouteTargetInput;
use App\Domain\Routes\RouteAssociationGuard;
use App\Domain\Routes\RouteProvenance;
use App\Domain\Routes\RoutePublication;
use App\Domain\Routes\RouteReconciliationGuard;
use App\Domain\Routes\RouteUpdateEngineFlow;
use App\Domain\Routes\RouteWebRoot;
use App\Domain\Shared\ResourceOperationException;
use App\Http\Requests\Routes\SetRouteTargetRequest;
use App\Infrastructure\Caddy\Build\NodeCaddyfileRenderer;
use App\Models\Instance;
use App\Models\Route;
use App\Models\RouteTarget;
use App\Support\ValidatedData;
use Illuminate\Support\Facades\DB;

final readonly class RustRouteTargetPlan
{
    /** @return array<string,mixed>|null */
    public function capture(SetRouteTargetRequest $request, int $id): ?array
    {
        if ($request->isTargetSet()) {
            return null;
        }

        return DB::transaction(function () use ($request, $id): ?array {
            $route = Route::query()->with('targets.instance.node')->findOrFail($id);
            $target = Instance::query()->with(['node', 'project'])->findOrFail($request->instanceId());
            $node = $target->node;
            if (! $route->isApp() || ! $route->sites_published || ! $route->hasWebRoot()
                || $route->publication !== RoutePublication::Private || $route->provenance !== RouteProvenance::Explicit
                || $route->cluster_id !== null || $node->cluster_id !== null || $route->node_id !== $node->id
                || $route->replaced_by_route_id !== null || $route->replaces_route_id !== null
                || $route->targets->count() !== 1 || ! is_string($node->tld)
                || ! str_ends_with($route->domain, '.'.$node->tld)) {
                return null;
            }

            RouteUpdateEngineFlow::assertNotFenced($route);
            $old = $route->targets->sole();
            RouteWebRoot::assertRetargetable($target);
            if ($old->instance_id !== $target->id) {
                if ($route->project_id !== $target->project_id) {
                    throw new ResourceOperationException('route.target_app_conflict', 'The Route target must belong to the Route Project.', 409);
                }
                if ($target->status !== InstanceState::Active) {
                    throw new ResourceOperationException('route.target_inactive', 'The Route target must be active.', 409);
                }
                app(RouteAssociationGuard::class)->assertTargetsDetachable($route);
                app(RouteReconciliationGuard::class)->assertRouteMutable($route);
            }

            $prior = app(NodeCaddyfileRenderer::class)->render($node);
            if (! $prior->buildable()) {
                return null;
            }

            $candidate = clone $route;
            $association = clone $old;
            $association->instance_id = $target->id;
            $association->setRelation('instance', $target);
            $candidate->setRelation('targets', $route->targets->map(static fn (RouteTarget $old): RouteTarget => $association));
            $intent = ['mode' => 'target', 'instance_id' => $target->id, 'previous_target_instance_ids' => [$old->instance_id]];
            $capture = app(NativeRouteTargetInput::class)->capture($candidate, $intent, $target);

            return [
                'route_id' => $route->id, 'node_id' => $node->id, 'updated_at' => $route->getRawOriginal('updated_at'),
                'web_root' => $route->web_root, 'operation_version' => OperationVersions::admit('route.target_set'),
                'plan' => [
                    ...$intent, 'route_id' => $route->id, 'node_ids' => [$node->id], 'access_node_ids' => [$node->id],
                    'target_instance_ids' => [$target->id], 'removed_instance_ids' => [], 'detached_instances' => [],
                    'instance_placements' => [['instance_id' => $target->id, 'node_id' => $node->id, 'production' => false]],
                    'public_process' => false, 'route_target' => $capture['intent'], 'certificates' => $capture['certificates'],
                    'participant_node_ids' => array_values(array_unique([$node->id, ...ValidatedData::integerList($capture['participant_node_ids'])])),
                    'execution_secrets' => $capture['execution_secrets'], 'catalog_caddy_sha256' => hash('sha256', $prior->content),
                    'instance_updated_at' => $target->getRawOriginal('updated_at'), 'checkout_path' => $target->checkout_path,
                ],
            ];
        });
    }
}
