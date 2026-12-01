<?php

declare(strict_types=1);

namespace App\Infrastructure\Routes;

use App\Domain\Instances\InstanceState;
use App\Domain\Routes\NativeRouteAdmission;
use App\Domain\Routes\ReservedPrivateHostname;
use App\Domain\Routes\RouteKind;
use App\Domain\Routes\RouteProvenance;
use App\Domain\Routes\RoutePublication;
use App\Domain\Routes\RouteStatus;
use App\Domain\Routes\RouteTargetWebRoot;
use App\Domain\Shared\ResourceOperationException;
use App\Http\Requests\Routes\StoreRouteRequest;
use App\Infrastructure\Caddy\Build\NodeCaddyfileRenderer;
use App\Models\Instance;
use App\Models\Route;
use App\Models\RouteTarget;
use Illuminate\Database\Eloquent\Collection;
use Illuminate\Support\Facades\DB;

/** Read-only planner for the isolated private create slice. Rust owns all admission writes. */
final readonly class RustRouteCreatePlan
{
    /** @return array<string,mixed> */
    public function capture(StoreRouteRequest $request): array
    {
        $data = $request->payload();

        return DB::transaction(function () use ($data): array {
            if ($data->instanceId === null || $data->webRoot !== null || $data->publication !== RoutePublication::Private) {
                throw new ResourceOperationException('route.rust_scope_unsupported', 'This handler requires a private Route on the Instance web root.', 422);
            }

            $instance = Instance::query()->with(['node', 'project'])->findOrFail($data->instanceId);
            $node = $instance->node;
            RouteTargetWebRoot::assertSupported($instance);
            app(ReservedPrivateHostname::class)->assertAvailable($data->domain);
            if ($instance->status !== InstanceState::Active || $node->cluster_id !== null || ! $instance->placedOnAppDev()
                || ! is_string($node->tld) || ! str_ends_with($data->domain, '.'.$node->tld)) {
                throw new ResourceOperationException('route.rust_scope_unsupported', 'This handler requires an active development Instance under its serving Node TLD.', 422);
            }

            // Zero is a prospective identity. App certificate scopes use the Instance ID.
            // Neither the Route nor its target is saved by this planner.
            $route = (new Route)->forceFill([
                'id' => 0, 'project_id' => $instance->project_id, 'node_id' => $node->id, 'domain' => $data->domain,
                'kind' => RouteKind::App, 'publication' => RoutePublication::Private, 'provenance' => RouteProvenance::Explicit,
                'status' => RouteStatus::Pending, 'sites_published' => false,
            ]);
            $target = (new RouteTarget)->forceFill(['route_id' => 0, 'instance_id' => $instance->id, 'position' => 0]);
            $route->setRelation('targets', new Collection([$target->setRelation('instance', $instance)]));
            $plan = app(NativeRouteAdmission::class)->capture('route.create', $route, ['mode' => 'converge', 'created' => true, 'instance_id' => $instance->id], $node->id);
            if ($plan['execution_secrets'] !== []) {
                throw new ResourceOperationException('route.rust_scope_unsupported', 'The private Route requires execution secrets.', 422);
            }

            $before = app(NodeCaddyfileRenderer::class)->render($node);
            if (! $before->buildable()) {
                throw new ResourceOperationException('caddy.render_failed', 'The current Caddy catalog could not be rendered.', 409);
            }

            return [
                'instance_id' => $instance->id,
                'instance_updated_at' => $instance->getRawOriginal('updated_at'),
                'node_id' => $node->id,
                'project_id' => $instance->project_id,
                'domain' => $data->domain,
                'catalog_caddy_sha256' => hash('sha256', $before->content),
                'plan' => $plan,
            ];
        });
    }
}
