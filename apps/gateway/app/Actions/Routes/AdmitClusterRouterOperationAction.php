<?php

declare(strict_types=1);

namespace App\Actions\Routes;

use App\Actions\Operations\StartOperationAction;
use App\Domain\Clusters\ClusterRouterOperationLock;
use App\Domain\Clusters\ClusterState;
use App\Domain\Clusters\RustRouterSetAdmission;
use App\Domain\Nodes\RoleName;
use App\Domain\Operations\OperationIdempotency;
use App\Domain\Operations\RoutePublicationHolds;
use App\Domain\Routes\ClusterRouterReplacementStep;
use App\Domain\Routes\NativeClusterRouterIntent;
use App\Domain\Routes\NativeClusterRouterProjection;
use App\Domain\Routes\NativeClusterRouterPublicationInput;
use App\Domain\Routes\NativeClusterRouterSteps;
use App\Domain\Routes\RouteReconciliationGuard;
use App\Domain\Routes\RouteRemovalGuard;
use App\Domain\Routes\StaleRouterAssignment;
use App\Domain\Shared\LifecycleStatus;
use App\Domain\Shared\ResourceOperationException;
use App\Domain\Shared\StoredInteger;
use App\Infrastructure\Clusters\RustRouterUnsetWriter;
use App\Infrastructure\Engine\RustReceiptPlan;
use App\Models\Cluster;
use App\Models\Node;
use App\Models\NodeRole;
use App\Models\Operation;
use App\Models\Route;
use Illuminate\Database\Eloquent\Builder;
use Illuminate\Support\Facades\DB;

/** Router validation and intent only. Swamp prepares the replacement and performs cutover. */
final readonly class AdmitClusterRouterOperationAction
{
    public function __construct(private StartOperationAction $operations, private RouteReconciliationGuard $routes, private RouteRemovalGuard $removal) {}

    public function set(Cluster $cluster, Node $node, ?string $requestId = null): Operation
    {

        return app(ClusterRouterOperationLock::class)->run($cluster->id, fn (): Operation => DB::transaction(function () use ($cluster, $node, $requestId): Operation {
            $cluster = Cluster::query()->lockForUpdate()->findOrFail($cluster->id);
            $node = Node::query()->lockForUpdate()->findOrFail($node->id);
            if ($node->cluster_id !== $cluster->id || $node->status !== LifecycleStatus::Active) {
                throw new ResourceOperationException('cluster.router_node_invalid', 'A Cluster Router must be an active member Node.', 409);
            }
            if (($existing = app(OperationIdempotency::class)->replay('cluster.router_set')) !== null) {
                return $existing;
            }
            $assignments = NodeRole::query()->where('cluster_id', $cluster->id)->where('role', RoleName::Router)->lockForUpdate()->get();
            $this->refuseStaleRemoval($cluster);
            $this->refuseRustTransition($cluster);
            foreach ($assignments as $assignment) {
                if ($assignment->node_id !== $node->id && in_array($assignment->status, [LifecycleStatus::Provisioning, LifecycleStatus::Failed, LifecycleStatus::Active], true)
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

            $input = ['cluster_id' => $cluster->id, 'node_id' => $node->id, 'candidate_role_id' => $candidate->id, 'old_role_id' => $current?->id,
                'old_node_id' => $current?->node_id, 'route_ids' => $routeIds, 'node_ids' => $nodeIds];
            $draft = new Operation()->forceFill(['kind' => 'cluster.router_set', 'node_id' => $node->id, 'input' => $input]);
            $intent = app(NativeClusterRouterIntent::class)->forOperation($draft);
            $input = [...$input, 'cluster_router' => $intent, ...app(NativeClusterRouterPublicationInput::class)->capture($draft, $intent)];
            $input['cluster_router_plan'] = app(NativeClusterRouterSteps::class)->build($input, false);
            $plan = $assignments->isEmpty() && $cluster->tld === null ? app(RustRouterSetAdmission::class)->plan($node, $input) : null;
            $operation = $this->operations->execute('cluster.router_set', 'cluster_router', $cluster->id, $node->id,
                $input, 'operator', $requestId, lockKey: $plan === null ? null : 'cluster_router:'.$cluster->id, start: $plan === null);
            if ($plan !== null && $operation->wasRecentlyCreated) {
                if (! app(RoutePublicationHolds::class)->holdRun($operation, [$node->id])) {
                    throw new ResourceOperationException('cluster.router_transition_conflict', 'A Route publication owns the candidate Node.', 409);
                }
                app(RustReceiptPlan::class)->bind($operation, $plan);
            }

            return $operation->refresh();
        }));
    }

    public function unset(Cluster $cluster, ?string $requestId = null): Operation
    {

        $lock = app(ClusterRouterOperationLock::class);
        $clusterId = $cluster->id;

        return $lock->run($clusterId, function () use ($lock, $clusterId, $requestId): Operation {
            if (($existing = app(OperationIdempotency::class)->replay('cluster.router_unset')) !== null) {
                return $existing;
            }
            $capture = fn (): array => $this->captureUnset($clusterId);
            $owned = app(RustRouterUnsetWriter::class)->select($lock, $clusterId, $requestId, $capture);
            if ($owned !== null) {
                return $owned;
            }

            return DB::transaction(function () use ($clusterId, $requestId, $capture): Operation {
                [$nodeId, $input] = $capture();
                // R1: a Router that left no site, certificate or LAN rule on any Node clears with no run.
                if (data_get($input, 'cluster_router_plan.check_nodes') === []) {
                    $result = ['ready' => true, 'selected' => true, 'cleanup_complete' => true];
                    $operation = $this->operations->record('cluster.router_unset', 'cluster_router', $clusterId, $nodeId, $input, $result, 'operator', $requestId);
                    if ($operation->wasRecentlyCreated) {
                        app(NativeClusterRouterProjection::class)->project($operation, ['status' => 'succeeded', 'result' => $result]);
                    }

                    return $operation->refresh();
                }

                return $this->operations->execute('cluster.router_unset', 'cluster_router', $clusterId, $nodeId, $input, 'operator', $requestId)->refresh();
            });
        });
    }

    /** @return array{int, array<string, mixed>} */
    private function captureUnset(int $clusterId): array
    {
        $cluster = Cluster::query()->lockForUpdate()->findOrFail($clusterId);
        $this->refuseStaleRemoval($cluster);
        $this->refuseRustTransition($cluster);
        $this->routes->assertClusterRouterMutable($cluster->id);
        $this->removal->assertRouterRemovable($cluster);
        if ($cluster->state === ClusterState::Active && $cluster->tld !== null) {
            throw new ResourceOperationException('cluster.active_router_required', 'Deactivate the TLD-bearing Cluster or remove its TLD before clearing its Router.', 409);
        }
        $assignments = NodeRole::query()->where('cluster_id', $cluster->id)->where('role', RoleName::Router)->lockForUpdate()->orderBy('id')->get();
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

        return [$nodeId, $input];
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
}
