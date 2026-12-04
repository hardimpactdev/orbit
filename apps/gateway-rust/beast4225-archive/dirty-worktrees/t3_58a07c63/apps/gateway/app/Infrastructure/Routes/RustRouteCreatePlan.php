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
use App\Domain\Shared\LifecycleStatus;
use App\Domain\Shared\ResourceOperationException;
use App\Http\Requests\Routes\StoreRouteRequest;
use App\Infrastructure\Caddy\Build\NodeCaddyfileRenderer;
use App\Models\Instance;
use App\Models\Operation;
use App\Models\Route;
use App\Models\RouteTarget;
use Illuminate\Database\Eloquent\Collection;
use Illuminate\Support\Facades\DB;

/** Read-only planner for the isolated private create slice. Rust owns all admission writes. */
final readonly class RustRouteCreatePlan
{
    /** @return array<string,mixed>|null */
    public function capture(StoreRouteRequest $request): ?array
    {
        $data = $request->payload();

        return DB::transaction(function () use ($data): ?array {
            if ($data->instanceId === null || $data->webRoot !== null || $data->publication !== RoutePublication::Private) {
                return null;
            }

            $instance = Instance::query()->with(['node', 'project'])->findOrFail($data->instanceId);
            $node = $instance->node;
            if ($instance->status !== InstanceState::Active || $node->status !== LifecycleStatus::Active || $node->platform !== 'linux'
                || $node->cluster_id !== null || ! $instance->placedOnAppDev() || $instance->selected_php_version !== null
                || ! is_string($node->tld) || ! str_ends_with($data->domain, '.'.$node->tld)) {
                return null;
            }
            RouteTargetWebRoot::assertSupported($instance);
            app(ReservedPrivateHostname::class)->assertAvailable($data->domain);

            $existing = Route::query()->where('domain', $data->domain)->with('targets')->first();
            if ($existing instanceof Route && ($existing->status !== RouteStatus::Pending || $existing->sites_published
                || $existing->project_id !== $instance->project_id || $existing->node_id !== $node->id
                || $existing->kind !== RouteKind::App || $existing->publication !== RoutePublication::Private
                || $existing->provenance !== RouteProvenance::Explicit || $existing->cluster_id !== null || $existing->hasWebRoot()
                || $existing->replaces_route_id !== null || $existing->replaced_by_route_id !== null
                || $existing->targets->count() !== 1 || $existing->targets->first()?->instance_id !== $instance->id
                || $existing->targets->first()?->position !== 0
                || ! Operation::query()->where('kind', 'route.create')->where('target_type', 'route')->where('target_id', $existing->id)
                    ->where('status', 'failed')->where('input->route_publication_protocol', 3)->exists())) {
                return null;
            }
            if ($instance->routes()->whereNull('routes.web_root')
                ->where('routes.id', '!=', $existing?->id ?? 0)->exists()) {
                return null;
            }

            // Zero is a prospective identity. App certificate scopes use the Instance ID.
            // Neither the Route nor its target is saved by this planner.
            $route = $existing ?? (new Route)->forceFill([
                'id' => 0, 'project_id' => $instance->project_id, 'node_id' => $node->id, 'domain' => $data->domain,
                'kind' => RouteKind::App, 'publication' => RoutePublication::Private, 'provenance' => RouteProvenance::Explicit,
                'status' => RouteStatus::Pending, 'sites_published' => false,
            ]);
            $target = (new RouteTarget)->forceFill(['route_id' => $route->id, 'instance_id' => $instance->id, 'position' => 0]);
            $route->setRelation('targets', new Collection([$target->setRelation('instance', $instance)]));
            $plan = app(NativeRouteAdmission::class)->capture('route.create', $route,
                ['mode' => 'converge', 'created' => $existing === null, 'instance_id' => $instance->id], $node->id, signedCreate: true);
            $site = $plan['route_create'];
            if ($plan['execution_secrets'] !== [] || $site['site_nodes'] !== [$node->id]
                || count($site['caddy']) !== 1 || count($site['leaves']) !== 1 || count($site['probes']) !== 1) {
                return null;
            }
            foreach (['php_files', 'php_tests', 'php_reloads', 'links', 'url_lines', 'dns', 'lan', 'ingress_ports', 'env_files', 'ingress', 'awake'] as $outside) {
                if ($site[$outside] !== []) {
                    return null;
                }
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
                'pending_route_id' => $existing?->id,
                'catalog_caddy_sha256' => hash('sha256', $before->content),
                'allow_caddy_absent' => $before->blocks === [],
                'plan' => $plan,
            ];
        });
    }
}
