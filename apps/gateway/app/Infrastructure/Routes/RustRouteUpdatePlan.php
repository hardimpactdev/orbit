<?php

declare(strict_types=1);

namespace App\Infrastructure\Routes;

use App\Domain\Routes\NativeRouteUpdateInput;
use App\Domain\Routes\ReservedPrivateHostname;
use App\Domain\Routes\RouteProvenance;
use App\Domain\Routes\RoutePublication;
use App\Domain\Routes\RouteReplacementStep;
use App\Domain\Routes\RouteStatus;
use App\Domain\Routes\RouteUpdateEngineFlow;
use App\Domain\Shared\ResourceOperationException;
use App\Domain\WebSocket\WebSocketRouteSelection;
use App\Http\Requests\Routes\UpdateRouteRequest;
use App\Models\Route;
use App\Models\RouteTarget;
use Illuminate\Support\Facades\DB;

/** Read-only publication input for the selected, in-TLD private hostname change. */
final readonly class RustRouteUpdatePlan
{
    /** @return array<string,mixed> */
    public function capture(UpdateRouteRequest $request, int $id): array
    {
        $data = $request->payload();

        return DB::transaction(function () use ($data, $id): array {
            $route = Route::query()->with(['targets.instance.node', 'targets.instance.project'])->findOrFail($id);
            $instance = $route->targets->sole()->instance;
            $node = $instance->node;
            if ($data->domain === null || $data->domain === $route->domain || $data->publicationProvided || $data->webRootProvided
                || $route->publication !== RoutePublication::Private || $route->status !== RouteStatus::Active
                || $route->provenance !== RouteProvenance::Explicit || $route->hasWebRoot() || $route->cluster_id !== null
                || ! $instance->placedOnAppDev() || ! is_string($node->tld) || ! str_ends_with($data->domain, '.'.$node->tld)) {
                throw new ResourceOperationException('route.rust_scope_unsupported', 'This handler requires a private hostname change within the serving Node TLD.', 422);
            }
            app(ReservedPrivateHostname::class)->assertAvailable($data->domain);
            RouteUpdateEngineFlow::assertNotFenced($route);
            WebSocketRouteSelection::assertMutable($route);

            // A prospective identity lets the stock planner render without a database write.
            // Rust verifies the allocated ID still matches inside its transaction.
            $next = max((int) DB::table('sqlite_sequence')->where('name', 'routes')->value('seq'), (int) Route::query()->max('id')) + 1;
            $candidate = $route->replicate();
            $candidate->forceFill(['id' => $next, 'domain' => $data->domain, 'status' => RouteStatus::Pending, 'sites_published' => false,
                'replaces_route_id' => $route->id, 'replaced_by_route_id' => null, 'replacement_step' => RouteReplacementStep::Reserved]);
            $candidate->setRelation('targets', $route->targets->map(static function (RouteTarget $target) use ($next): RouteTarget {
                $prospective = clone $target;
                $prospective->route_id = $next;

                return $prospective;
            }));

            $intent = ['route_id' => $route->id, 'candidate_route_id' => $next, 'mode' => 'replace_domain', 'domain' => $data->domain,
                'publication' => 'private', 'web_root' => null, 'previous_web_root' => null, 'previous_publication' => 'private', 'allow_generated' => false,
                'node_ids' => [$node->id], 'access_node_ids' => [$node->id], 'target_instance_ids' => [$instance->id],
                'previous_target_instance_ids' => [$instance->id], 'removed_instance_ids' => [], 'public_process' => false,
                'instance_placements' => [['instance_id' => $instance->id, 'node_id' => $node->id, 'production' => false]]];
            $captured = app(NativeRouteUpdateInput::class)->capture($route, $intent, $candidate);
            if ($captured['execution_secrets'] !== [] || $captured['intent']['analytics_changes'] !== []) {
                throw new ResourceOperationException('route.rust_scope_unsupported', 'This hostname change requires work outside the private site plan.', 422);
            }

            return [
                'route_id' => $route->id, 'node_id' => $node->id, 'updated_at' => $route->getRawOriginal('updated_at'),
                'plan' => [...$intent, 'route_update' => $captured['intent'], 'certificates' => $captured['certificates'],
                    'participant_node_ids' => $captured['participant_node_ids'], 'execution_secrets' => []],
            ];
        });
    }
}
