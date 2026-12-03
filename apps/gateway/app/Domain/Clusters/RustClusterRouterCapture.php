<?php

declare(strict_types=1);

namespace App\Domain\Clusters;

use App\Domain\Gateway\GatewayServingHost;
use App\Domain\Nodes\RoleName;
use App\Domain\Operations\OperationRunBudgets;
use App\Domain\Routes\ClusterRouterReplacementStep;
use App\Domain\Routes\NativeClusterRouterIntent;
use App\Domain\Routes\NativeClusterRouterPublicationInput;
use App\Domain\Routes\NativeClusterRouterSteps;
use App\Domain\Routes\RouteReconciliationGuard;
use App\Domain\Routes\RouteRemovalGuard;
use App\Domain\Routes\StaleRouterAssignment;
use App\Domain\Shared\LifecycleStatus;
use App\Domain\Shared\ResourceOperationException;
use App\Domain\Shared\StoredInteger;
use App\Infrastructure\Caddy\Build\NodeCaddyBuildException;
use App\Infrastructure\Engine\RustReceiptPlan;
use App\Infrastructure\Logging\GatewayExceptionStatus;
use App\Models\Cluster;
use App\Models\Node;
use App\Models\NodeRole;
use App\Models\Operation;
use App\Models\Route;
use App\Support\ValidatedData;
use Illuminate\Database\Eloquent\Builder;
use Illuminate\Database\Eloquent\ModelNotFoundException;
use Illuminate\Support\Facades\DB;

/**
 * Private worker capture for Cluster Router admissions.
 * Never inserts Operations, emits broadcasts or commits NodeRole changes.
 */
final readonly class RustClusterRouterCapture
{
    public function __construct(
        private RouteReconciliationGuard $routes,
        private RouteRemovalGuard $removal,
    ) {}

    /**
     * @param  array<string, mixed>  $request
     * @return array<string, mixed>
     */
    public function capture(array $request): array
    {
        $action = ValidatedData::string($request['action'] ?? '');
        try {
            return match ($action) {
                'set' => $this->captureSet($request),
                'unset' => $this->captureUnset($request),
                default => $this->error(400, 'operation.admission_invalid', 'The worker admission request is invalid.', []),
            };
        } catch (ModelNotFoundException) {
            return $this->error(404, 'http.404', 'Resource not found.', []);
        } catch (ResourceOperationException $exception) {
            return $this->error(
                GatewayExceptionStatus::for($exception),
                $exception->errorCode,
                $exception->getMessage(),
                [...NodeCaddyBuildException::detailsIn($exception), ...$exception->details],
            );
        }
    }

    /**
     * @param  array<string, mixed>  $request
     * @return array<string, mixed>
     */
    private function captureSet(array $request): array
    {
        $clusterId = ValidatedData::integer($request['cluster_id']);
        $nodeId = ValidatedData::integer($request['node_id']);

        return DB::transaction(function () use ($clusterId, $nodeId): array {
            DB::statement('SAVEPOINT rust_cluster_router_set_capture');
            try {
                $cluster = Cluster::query()->findOrFail($clusterId);
                $node = Node::query()->findOrFail($nodeId);
                if ($node->cluster_id !== $cluster->id || $node->status !== LifecycleStatus::Active) {
                    throw new ResourceOperationException('cluster.router_node_invalid', 'A Cluster Router must be an active member Node.', 409);
                }
                $assignments = NodeRole::query()->where('cluster_id', $cluster->id)->where('role', RoleName::Router)->get();
                $this->refuseStaleRemoval($cluster);
                $this->refuseRustTransition($cluster);
                foreach ($assignments as $assignment) {
                    if ($assignment->node_id !== $node->id
                        && in_array($assignment->status, [LifecycleStatus::Provisioning, LifecycleStatus::Failed, LifecycleStatus::Active], true)
                        && ClusterRouterReplacementStep::isReplacementProgress($assignment->failed_step)) {
                        throw new ResourceOperationException('cluster.router_transition_conflict', 'Another Cluster Router replacement is in progress.', 409);
                    }
                }
                $current = $assignments->first(static fn (NodeRole $row): bool => $row->status === LifecycleStatus::Active);
                $candidate = $assignments->first(static fn (NodeRole $row): bool => $row->node_id === $node->id);
                $candidate ??= NodeRole::query()->create(['node_id' => $node->id, 'cluster_id' => $cluster->id, 'role' => RoleName::Router, 'status' => LifecycleStatus::Provisioning]);
                if ($candidate->status !== LifecycleStatus::Active) {
                    $candidate->update(['status' => LifecycleStatus::Provisioning, 'error_code' => null,
                        ...($candidate->status === LifecycleStatus::Failed ? ['failed_step' => null] : [])]);
                }
                $routeIds = Route::query()->where('cluster_id', $cluster->id)->orderBy('id')->pluck('id')->map(StoredInteger::from(...))->values()->all();
                $workloadNodes = Node::query()->whereHas('instances.routeTargets', static fn (Builder $q): Builder => $q->whereIn('route_id', $routeIds))->pluck('id')->map(StoredInteger::from(...))->all();
                $nodeIds = array_values(array_unique([$node->id, ...$assignments->map(static fn (NodeRole $row): int => $row->node_id)->all(), ...$workloadNodes, ...$this->dnsNodeIds()]));

                $input = [
                    'cluster_id' => $cluster->id,
                    'node_id' => $node->id,
                    'candidate_role_id' => $candidate->id,
                    'old_role_id' => $current?->id,
                    'old_node_id' => $current?->node_id,
                    'route_ids' => $routeIds,
                    'node_ids' => $nodeIds,
                ];
                $draft = new Operation()->forceFill(['kind' => 'cluster.router_set', 'node_id' => $node->id, 'input' => $input]);
                $intent = app(NativeClusterRouterIntent::class)->forOperation($draft);
                $input = [...$input, 'cluster_router' => $intent, ...app(NativeClusterRouterPublicationInput::class)->capture($draft, $intent)];
                $input['cluster_router_plan'] = app(NativeClusterRouterSteps::class)->build($input, false);
                $plan = $assignments->isEmpty() && $cluster->tld === null ? app(RustRouterSetAdmission::class)->plan($node, $input) : null;

                return [
                    'ok' => true,
                    'cluster_id' => $cluster->id,
                    'node_id' => $node->id,
                    'input' => $input,
                    'rust_plan' => $plan === null ? null : RustReceiptPlan::stepRows($node->id, $plan),
                    'budget_seconds' => $plan === null ? null : OperationRunBudgets::executionSeconds('cluster.router_set', $input),
                    'caddy_config' => $this->caddyConfig(),
                ];
            } finally {
                DB::statement('ROLLBACK TO SAVEPOINT rust_cluster_router_set_capture');
                DB::statement('RELEASE SAVEPOINT rust_cluster_router_set_capture');
            }
        });
    }

    /**
     * @param  array<string, mixed>  $request
     * @return array<string, mixed>
     */
    private function captureUnset(array $request): array
    {
        $clusterId = ValidatedData::integer($request['cluster_id']);

        return DB::transaction(function () use ($clusterId): array {
            DB::statement('SAVEPOINT rust_cluster_router_unset_capture');
            try {
                $cluster = Cluster::query()->findOrFail($clusterId);
                $this->refuseStaleRemoval($cluster);
                $this->refuseRustTransition($cluster);
                $this->routes->assertClusterRouterMutable($cluster->id);
                $this->removal->assertRouterRemovable($cluster);
                if ($cluster->state === ClusterState::Active && $cluster->tld !== null) {
                    throw new ResourceOperationException('cluster.active_router_required', 'Deactivate the TLD-bearing Cluster or remove its TLD before clearing its Router.', 409);
                }
                $assignments = NodeRole::query()->where('cluster_id', $cluster->id)->where('role', RoleName::Router)->orderBy('id')->get();
                $nodeIds = array_values(array_unique([...$assignments->map(static fn (NodeRole $row): int => $row->node_id)->all(), ...$this->dnsNodeIds()]));
                $nodeId = $nodeIds[0] ?? $cluster->nodes()->orderBy('id')->value('id');
                if (! is_int($nodeId)) {
                    throw new ResourceOperationException('cluster.node_required', 'The Cluster requires a stored Node for this Operation.', 409);
                }

                $admitted = ['cluster_id' => $cluster->id, 'assignment_ids' => $assignments->modelKeys(), 'node_ids' => $nodeIds];
                $draft = new Operation()->forceFill(['kind' => 'cluster.router_unset', 'node_id' => $nodeId, 'input' => $admitted]);
                $intent = app(NativeClusterRouterIntent::class)->forOperation($draft);
                $input = [...$admitted, 'cluster_router' => $intent, ...app(NativeClusterRouterPublicationInput::class)->capture($draft, $intent)];
                $input['cluster_router_plan'] = app(NativeClusterRouterSteps::class)->build($input, true);

                return [
                    'ok' => true,
                    'cluster_id' => $cluster->id,
                    'node_id' => $nodeId,
                    'input' => $input,
                    'rust_plan' => null,
                    'caddy_config' => $this->caddyConfig(),
                ];
            } finally {
                DB::statement('ROLLBACK TO SAVEPOINT rust_cluster_router_unset_capture');
                DB::statement('RELEASE SAVEPOINT rust_cluster_router_unset_capture');
            }
        });
    }

    private function refuseRustTransition(Cluster $cluster): void
    {
        if (Operation::query()->where('lock_key', 'cluster_router:'.$cluster->id)->exists()) {
            throw new ResourceOperationException('cluster.router_transition_conflict', 'Another Cluster Router replacement is in progress.', 409);
        }
    }

    private function refuseStaleRemoval(Cluster $cluster): void
    {
        if (app(StaleRouterAssignment::class)->removalOpen($cluster->id)) {
            throw new ResourceOperationException('cluster.router_transition_conflict', 'A stale router assignment of the Cluster is being removed. Retry when its node:role:remove ends.', 409);
        }
    }

    /** @return list<int> */
    private function dnsNodeIds(): array
    {
        return array_values(Node::query()->whereHas('roles', static fn (Builder $query): Builder => $query->whereIn('role', [RoleName::Vpn, RoleName::Gateway]))->pluck('id')->map(StoredInteger::from(...))->all());
    }

    /** @return array{gateway_checkout: string, gateway_web: string, gateway_home: string, gateway_release_node: int|null, websocket_port: int} */
    private function caddyConfig(): array
    {
        return [
            'gateway_checkout' => rtrim(config()->string('orbit.gateway_checkout'), '/'),
            'gateway_web' => rtrim(config()->string('orbit.gateway_web'), '/'),
            'gateway_home' => config()->string('orbit.home'),
            'gateway_release_node' => app(GatewayServingHost::class)->nodeId(),
            'websocket_port' => config()->integer('orbit.websocket.port'),
        ];
    }

    /**
     * @param  array<string, mixed>  $details
     * @return array{error: array{status: int, code: string, message: string, details: array<string, mixed>}}
     */
    private function error(int $status, string $code, string $message, array $details): array
    {
        return [
            'error' => [
                'status' => $status,
                'code' => $code,
                'message' => $message,
                'details' => $details,
            ],
        ];
    }
}
