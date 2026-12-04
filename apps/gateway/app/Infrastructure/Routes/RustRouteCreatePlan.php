<?php

declare(strict_types=1);

namespace App\Infrastructure\Routes;

use App\Domain\Instances\InstanceState;
use App\Domain\Routes\NativeRouteCreatePlan;
use App\Domain\Routes\NativeRouteLifecycleInput;
use App\Domain\Routes\ReservedPrivateHostname;
use App\Domain\Routes\RouteExecutionProof;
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

            // Zero is a prospective identity. App certificate scopes use the Instance ID.
            // Neither the Route nor its target is saved by this planner.
            $route = (new Route)->forceFill([
                'id' => 0, 'project_id' => $instance->project_id, 'node_id' => $node->id, 'domain' => $data->domain,
                'kind' => RouteKind::App, 'publication' => RoutePublication::Private, 'provenance' => RouteProvenance::Explicit,
                'status' => RouteStatus::Pending, 'sites_published' => false,
            ]);
            $target = (new RouteTarget)->forceFill(['route_id' => $route->id, 'instance_id' => $instance->id, 'position' => 0]);
            $route->setRelation('targets', new Collection([$target->setRelation('instance', $instance)]));
            $intent = ['mode' => 'converge', 'created' => true, 'instance_id' => $instance->id];
            $captured = app(NativeRouteLifecycleInput::class)->capture($route, $intent);
            $site = app(NativeRouteCreatePlan::class)->build($route, $captured['intent']);
            $plan = [...$intent, 'route_lifecycle' => $captured['intent'], 'route_create' => $site,
                'certificates' => $captured['certificates'], 'participant_node_ids' => $captured['participant_node_ids'],
                'execution_secrets' => $captured['execution_secrets']];
            if ($plan['execution_secrets'] !== [] || $site['site_nodes'] !== [$node->id]
                || count(RouteExecutionProof::objects($site['caddy'])) !== 1 || count(RouteExecutionProof::objects($site['leaves'])) !== 1
                || count(RouteExecutionProof::objects($site['probes'])) !== 1) {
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
                'catalog_caddy_sha256' => hash('sha256', $before->content),
                'plan' => $plan,
            ];
        });
    }
}
