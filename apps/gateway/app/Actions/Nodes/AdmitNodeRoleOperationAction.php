<?php

declare(strict_types=1);

namespace App\Actions\Nodes;

use App\Actions\Operations\StartOperationAction;
use App\Data\Nodes\NodeData;
use App\Domain\Analytics\AnalyticsRoleSettings;
use App\Domain\Analytics\AnalyticsRoleSettingsRepository;
use App\Domain\Analytics\AnalyticsStorageProcessGuard;
use App\Domain\Analytics\PlausibleProcess;
use App\Domain\Broadcasting\RecordEventBroadcaster;
use App\Domain\Broadcasting\RecordEventType;
use App\Domain\Clusters\ClusterRouterOperationLock;
use App\Domain\Engine\EngineTargetFence;
use App\Domain\Metrics\MetricsMutationFence;
use App\Domain\Nodes\ManagedNodeEligibility;
use App\Domain\Nodes\NativeNodeRoleAddInput;
use App\Domain\Nodes\NativeNodeRoleRelocateInput;
use App\Domain\Nodes\NativeNodeRoleRemovalInput;
use App\Domain\Nodes\NodeConvergePhaseDigest;
use App\Domain\Nodes\NodeRoleCertificateInput;
use App\Domain\Nodes\NodeRoleDirectInput;
use App\Domain\Nodes\NodeRoleMetricsInput;
use App\Domain\Nodes\NodeRolePublicationInput;
use App\Domain\Nodes\NodeRoleRelocateInput;
use App\Domain\Nodes\NodeRoleRemovalPlanner;
use App\Domain\Nodes\NodeRoleRemovalProjection;
use App\Domain\Nodes\NodeRoleRemoveInput;
use App\Domain\Nodes\NodeRoleRuntimeInput;
use App\Domain\Nodes\NodeRoleSettings;
use App\Domain\Nodes\NodeRoleValidationException;
use App\Domain\Nodes\RoleAssignmentException;
use App\Domain\Nodes\RoleName;
use App\Domain\Nodes\RoleRegistry;
use App\Domain\Nodes\RustNodeRoleRelocateAdmission;
use App\Domain\Operations\OperationIdempotency;
use App\Domain\Operations\OperationStore;
use App\Domain\Operations\RoutePublicationHolds;
use App\Domain\Operations\RouteWriteNodes;
use App\Domain\Processes\ProcessOwnershipClaim;
use App\Domain\Routes\RouteExecutionProof;
use App\Domain\Routes\RouteRemovalGuard;
use App\Domain\Routes\StaleRouterAssignment;
use App\Domain\Shared\LifecycleStatus;
use App\Domain\Shared\ResourceOperationException;
use App\Infrastructure\Engine\RustReceiptPlan;
use App\Infrastructure\Swamp\SwampDispatch;
use App\Models\Node;
use App\Models\NodeRole;
use App\Models\Operation;
use App\Models\Process;
use App\Support\ValidatedData;
use Illuminate\Support\Facades\DB;

/** Claims and records role intent atomically; it never installs or publishes a runtime. */
final readonly class AdmitNodeRoleOperationAction
{
    public function __construct(
        private StartOperationAction $operations,
        private OperationStore $store,
        private OperationIdempotency $idempotency,
        private AssignRoleAction $assign,
        private RoleRegistry $roles,
        private AnalyticsRoleSettingsRepository $analytics,
        private AnalyticsStorageProcessGuard $analyticsStorage,
        private RouteRemovalGuard $routes,
    ) {}

    /** @param  list<string>|null  $agentClients  the `clients` input of the `agent` role: the CLIs its routed client converge wires to the AI router */
    public function add(Node $node, RoleName $role, bool $converge = false, ?AnalyticsRoleSettings $analytics = null, ?string $requestId = null, bool $duringProvisioning = false, bool $full = false, ?array $agentClients = null): Operation
    {
        $kind = $converge ? 'node.role_converge' : 'node.role_add';
        if (($existing = $this->idempotency->replay($kind)) !== null) {
            return $existing;
        }

        return DB::transaction(function () use ($node, $role, $converge, $analytics, $requestId, $duringProvisioning, $kind, $full, $agentClients): Operation {
            $node = Node::query()->lockForUpdate()->findOrFail($node->id);
            if ($role === RoleName::Metrics) {
                MetricsMutationFence::assertAvailable();
            }
            if ($role === RoleName::Database && (! is_string($node->wireguard_ip) || $node->wireguard_ip === '')) {
                throw new ResourceOperationException('database.wireguard_ip_missing', 'The database role requires its recorded WireGuard address.', 422);
            }
            $light = $this->roles->definition($role)->recordOnly;
            // A record-only role has no host work to converge. The one input such a role holds, the agent role's `clients`, changes
            // through a convergence that records it.
            if ($light && $converge && ! ($role === RoleName::Agent && $agentClients !== null)) {
                throw new ResourceOperationException('validation.failed', "Role [{$role->value}] is only recorded by the Gateway and has no host work to converge.", 422);
            }
            if ($duringProvisioning || ($light ? $node->status !== LifecycleStatus::Active : ! app(ManagedNodeEligibility::class)->allows($node))) {
                throw new ResourceOperationException('operation.kind_unavailable', $light ? 'Roles can be changed only on an active node.' : 'Role work requires its exact managed Node worker.', 422);
            }
            if (! $this->roles->definition($role)->mutable) {
                throw new RoleAssignmentException("Role [{$role->value}] is protected from generic mutation.");
            }
            $this->assign->preflight($node, $role);
            $existing = $node->roles()->where('role', $role)->first();
            if ($converge && $existing === null) {
                throw new RoleAssignmentException("Role [{$role->value}] is not assigned; add it before convergence.");
            }
            if ($converge && ! $existing->canClaimConvergence()) {
                throw new RoleAssignmentException("Role [{$role->value}] cannot converge from status [{$existing->status->value}].");
            }
            if ($existing !== null && ! $converge && ! ($role === RoleName::Ingress && $existing->status === LifecycleStatus::Active)) {
                throw new RoleAssignmentException("Role [{$role->value}] is already assigned; explicit convergence is required.");
            }
            if ($light && $converge) {
                return $this->recordAgentClients($node, $existing, $agentClients ?? [], $requestId);
            }
            if ($light) {
                $operation = $this->recordLightAdd($node, $role, $requestId);
                if ($agentClients !== null && $operation->wasRecentlyCreated) {
                    app(RecordAgentClientsAction::class)->execute($node, $agentClients);
                }

                return $operation;
            }
            if ($role === RoleName::Analytics) {
                EngineTargetFence::processesFree(Process::query()->where('owner_type', Node::class)->where('owner_id', $node->id)
                    ->where('name', PlausibleProcess::NAME)->pluck('id')->all());
                app(ProcessOwnershipClaim::class)->forNode($node->id, PlausibleProcess::NAME);
                $analytics ??= $this->analytics->find($node);
                if ($analytics === null) {
                    throw new ResourceOperationException('analytics.settings_missing', 'The analytics role requires its storage Processes.', 422);
                }
                $this->analyticsStorage->assert($analytics->postgresProcessId, $analytics->clickhouseProcessId);
                $this->analytics->store($node, $analytics);
            }
            $beforePublications = app(NativeNodeRoleRemovalInput::class)->publications($node, $role);
            // Read before the admission clears the record; the Node row lock keeps every other admission out in between.
            $recorded = app(NodeConvergePhaseDigest::class)->recorded($node, $full);
            $operation = $this->operations->execute($kind, 'node', $node->id, $node->id,
                ['node_id' => $node->id, 'role' => $role->value, 'converge' => $converge], 'operator', $requestId,
                lockKey: OperationStore::lockKey('node', $node->id));
            if (! $operation->wasRecentlyCreated) {
                return $operation;
            }
            $assignment = $this->assign->execute($node, $role);
            $created = $assignment->wasRecentlyCreated;
            $created ? $assignment->startFirstAdd() : $assignment->claimConvergence();
            if ($role === RoleName::Gateway) {
                app(GrantGatewayRoleAccessAction::class)->execute($node);
            }
            if (! $converge || $role !== RoleName::Analytics) {
                app(NodeRoleRuntimeInput::class)->prepare($node, $assignment);
            }
            $snapshot = app(NodeRoleDirectInput::class)->capture($node->refresh(), $assignment, $created);
            $metrics = $snapshot['metrics_fleet'] === null ? null : ValidatedData::object($snapshot['metrics_fleet']);
            $metricsOwner = $metrics === null ? $node->id : ValidatedData::integer($metrics['metrics_node_id']);
            $runtime = ValidatedData::object($snapshot['runtime'] ?? []);
            $clickhouse = ValidatedData::object($runtime['clickhouse'] ?? []);
            $nativeInput = app(NativeNodeRoleAddInput::class)->capture($node, $assignment, $snapshot, $beforePublications, $operation);
            $nativeInput['intent'] = app(NodeConvergePhaseDigest::class)->stamp($nativeInput['intent'], $recorded);
            $this->store->change($operation, ['input' => [...$operation->input, '_role' => $snapshot,
                'native_role' => $nativeInput['intent'], 'execution_secrets' => $nativeInput['execution_secrets'],
                'participant_node_ids' => array_values(array_unique([$node->id,
                    ...$nativeInput['participant_node_ids'],
                    ...NodeRolePublicationInput::participants(ValidatedData::object($snapshot['publication'])),
                    ...NodeRoleCertificateInput::participants(ValidatedData::object($snapshot['certificates'])),
                    ...NodeRoleMetricsInput::participants($metrics),
                    ...(isset($clickhouse['node_id']) ? [ValidatedData::integer($clickhouse['node_id'])] : [])])),
                'metrics_runtime' => $snapshot['metrics_fleet'] === null ? null : ['$secret' => 'metrics.fleet_runtime', 'id' => $metricsOwner],
                'private_bindings' => ['metrics_runtime' => [
                    'owner_node_id' => $metricsOwner, 'read_node_ids' => $snapshot['metrics_fleet'] === null ? [] : [$metricsOwner], 'write_node_ids' => []]],
                'secret_hash' => ['$secret' => 'node.agent_secret_hash', 'id' => $node->id],
                'runtime_material' => ['$secret' => 'node.role_runtime', 'id' => $node->id]]]);

            return $operation;
        });
    }

    public function remove(Node $node, RoleName $role, bool $force = false, bool $purgeData = false, bool $offline = false, bool $deleted = false, ?string $requestId = null): Operation
    {
        if (($existing = $this->idempotency->replay('node.role_remove')) !== null) {
            return $existing;
        }
        if (! $force) {
            throw new NodeRoleValidationException('Use --force to remove this node role.', [
                'field' => 'force', 'reason' => 'destructive_consent_required', 'role' => $role->value,
            ]);
        }

        $admit = fn (): Operation => DB::transaction(function () use ($node, $role, $purgeData, $offline, $deleted, $requestId): Operation {
            $node = Node::query()->lockForUpdate()->findOrFail($node->id);
            if ($role === RoleName::Metrics) {
                MetricsMutationFence::assertAvailable();
            }
            if ($role === RoleName::Analytics) {
                // Its cleanup deletes the Plausible Process (NodeRoleRemovalProjection::recordCleanup).
                EngineTargetFence::processesFree(Process::query()->where('owner_type', Node::class)->where('owner_id', $node->id)
                    ->where('name', PlausibleProcess::NAME)->pluck('id')->all());
            }
            $this->guardMutable($node, $role, removing: true);
            if ($role === RoleName::Swamp) {
                throw new NodeRoleValidationException("Role [{$role->value}] runs the fleet's remaining Swamp work, so it can't be removed.", [
                    'reason' => 'swamp_self_removal', 'role' => $role->value,
                ]);
            }
            $recordOnly = $this->roles->definition($role)->recordOnly;
            if (! $recordOnly && ! app(ManagedNodeEligibility::class)->allows($node)) {
                throw new ResourceOperationException('operation.kind_unavailable', 'Role removal requires recorded SSH management.', 422);
            }
            $this->routes->assertRoleRemovable($node, $role);
            $assignment = $node->roles()->where('role', $role)->lockForUpdate()->firstOrFail();
            if ($role === RoleName::Router) {
                app(StaleRouterAssignment::class)->assertRemovable($assignment);
            } elseif (in_array($assignment->status, [LifecycleStatus::Provisioning, LifecycleStatus::Removing], true) && ! $assignment->isStaleClaim()) {
                throw new ResourceOperationException('node_role.claim_busy',
                    "Role [{$role->value}] is {$assignment->status->value}; remove it once that work ends or its claim is stale.",
                    409, details: ['role' => $role->value, 'reason' => 'claim_active', 'status' => $assignment->status->value]);
            }
            if ($role === RoleName::AppDev && $node->instances()->exists()) {
                throw new NodeRoleValidationException('The app-dev role cannot be removed while its Node owns Instances.', [
                    'reason' => 'instances_attached', 'role' => $role->value,
                ]);
            }
            NodeRoleRemoveInput::refuseOffline($offline, $deleted);
            $input = ['node_id' => $node->id, 'role' => $role->value, 'purge_data' => $purgeData, 'offline' => $offline];
            if ($recordOnly || $assignment->neverTouchedNode()) {
                return $this->recordRemoval($node, $assignment, $input, $requestId);
            }
            // The Rust engine runs the removal (docs/reference/node-provisioning.md#remove-a-role); nothing starts on Swamp.
            $operation = $this->operations->execute('node.role_remove', 'node', $node->id, $node->id, $input, 'operator', $requestId,
                lockKey: OperationStore::lockKey('node', $node->id), start: false);
            if (! $operation->wasRecentlyCreated) {
                return $operation;
            }
            $rust = app(NodeRoleRemovalPlanner::class);
            if (! $rust->engineAvailable()) {
                throw new ResourceOperationException('node.executor_unavailable', 'The Gateway engine cannot remove this role.', 409);
            }
            $native = app(NativeNodeRoleRemovalInput::class);
            $before = $native->publications($node, $role);
            $assignment->claimRemoval();
            $node->unsetRelation('roles');
            $snapshot = app(NodeRoleRemoveInput::class)->capture($node, $assignment, $purgeData, $offline, $deleted);
            $intent = $native->capture($node, $assignment, $before, purgeData: $purgeData);
            $plan = $rust->plan($node, $intent, $purgeData);
            $publishers = array_map(static fn (array $publication): int => ValidatedData::integer($publication['node_id']),
                RouteExecutionProof::objects($intent['publications']));
            if (! app(RoutePublicationHolds::class)->holdRun($operation, $publishers)) {
                throw new ResourceOperationException('route.publication_held', 'A Route write holds a Node this role publishes on. Remove the role again once it ends.', 409);
            }
            $this->bindRemoval($operation, $snapshot, $intent);
            app(RustReceiptPlan::class)->bindAcrossNodes($operation->refresh(), $plan['steps'], $plan['participants']);

            return $operation;
        });
        // A router row is checked under its Cluster's Router lock, so no Router set or unset is admitted meanwhile.
        $clusterId = $role === RoleName::Router ? $node->roles()->where('role', $role)->first()?->cluster_id : null;

        return is_int($clusterId) ? app(ClusterRouterOperationLock::class)->run($clusterId, $admit) : $admit();
    }

    /**
     * A change of the agent role's `clients` on its active assignment: a succeeded convergence that records the new selection. The
     * routed client converge reads it on its next pass (docs/decisions/0274-provision-routed-agent-clients-on-agent-nodes.md#r3-clients-input-and-client-profile).
     *
     * @param  list<string>  $clients
     */
    private function recordAgentClients(Node $node, NodeRole $assignment, array $clients, ?string $requestId): Operation
    {
        if ($assignment->status !== LifecycleStatus::Active) {
            throw new RoleAssignmentException("Role [agent] cannot converge from status [{$assignment->status->value}].");
        }

        return $this->operations->record('node.role_converge', 'node', $node->id, $node->id,
            ['node_id' => $node->id, 'role' => RoleName::Agent->value, 'converge' => true, 'clients' => $clients],
            ['node_id' => $node->id, 'role' => RoleName::Agent->value, 'clients' => $clients],
            'operator', $requestId, lockKey: OperationStore::lockKey('node', $node->id),
            with: static function () use ($node, $clients): array {
                app(RecordAgentClientsAction::class)->execute($node, $clients);

                return [];
            },
        );
    }

    /** A record-only role such as `agent` needs no host convergence, so the Gateway records the active assignment and a succeeded Operation at once. */
    private function recordLightAdd(Node $node, RoleName $role, ?string $requestId): Operation
    {
        return $this->operations->record(
            'node.role_add',
            'node',
            $node->id,
            $node->id,
            ['node_id' => $node->id, 'role' => $role->value, 'converge' => false],
            ['node_id' => $node->id, 'role' => $role->value, 'role_added' => true],
            'operator',
            $requestId,
            lockKey: OperationStore::lockKey('node', $node->id),
            with: function () use ($node, $role): array {
                $assignment = $this->assign->execute($node, $role);
                $assignment->markConvergenceActive();
                app(RecordEventBroadcaster::class)->broadcast(RecordEventType::NodeUpdated, $node->id, NodeData::fromModel($node->refresh())->toArray());

                return ['assignment_id' => $assignment->id];
            },
        );
    }

    /**
     * R1: a role that never touched the Node has nothing to withdraw, so the Gateway deletes the
     * assignment and its settings and records a succeeded Operation under the Node lock, which the success releases at once.
     * The caller holds the Node and assignment row locks.
     *
     * @param  array<string,mixed>  $input
     */
    private function recordRemoval(Node $node, NodeRole $assignment, array $input, ?string $requestId): Operation
    {
        $snapshot = $this->roles->definition($assignment->role)->recordOnly ? null : app(NodeRoleRuntimeInput::class)->removal($node, $assignment->role);
        $result = ['node_id' => $node->id, 'assignment_id' => $assignment->id, 'role' => $assignment->role->value,
            'role_removed' => true, 'offline' => false];
        $operation = $this->operations->record('node.role_remove', 'node', $node->id, $node->id, $input, $result, 'operator', $requestId,
            lockKey: OperationStore::lockKey('node', $node->id));
        if ($operation->wasRecentlyCreated) {
            NodeRoleRemovalProjection::recordCleanup(['node_id' => $node->id, 'role' => $assignment->role->value, 'runtime' => $snapshot, 'purge_data' => false]);
            $assignment->delete();
            app(RecordEventBroadcaster::class)->broadcast(RecordEventType::NodeUpdated, $node->id, NodeData::fromModel($node->refresh())->toArray());
        }

        return $operation;
    }

    public function relocate(Node $target, RoleName $role, bool $force = false, ?Node $from = null, ?string $requestId = null): Operation
    {
        if (($existing = $this->idempotency->replay('node.role_relocate')) !== null) {
            return $existing;
        }

        return DB::transaction(function () use ($target, $role, $force, $from, $requestId): Operation {
            $target = Node::query()->lockForUpdate()->findOrFail($target->id);
            if ($role === RoleName::Metrics) {
                MetricsMutationFence::assertAvailable();
            }
            $prepared = app(NodeRoleRelocateInput::class)->prepare($target, $role, $force, $from);
            $this->guardMutable($target, $role);
            $source = Node::query()->lockForUpdate()->findOrFail($prepared['source']->id);
            $assignment = NodeRole::query()->lockForUpdate()->findOrFail($prepared['assignment']->id);
            $rust = app(RustNodeRoleRelocateAdmission::class);
            $elect = $role === RoleName::Ingress && $rust->enabled();
            $operation = $this->operations->execute('node.role_relocate', 'node', $target->id, $target->id,
                ['node_id' => $target->id, 'role' => $role->value, 'source_node_id' => $source->id], 'operator', $requestId, start: ! $elect);
            if (! $operation->wasRecentlyCreated) {
                return $operation;
            }
            // The run writes Caddyfiles rendered during admission, also when it gives the Ingress back, so no Route write may change them meanwhile.
            if ($elect) {
                RouteWriteNodes::refuseBesideEngine($operation);
            }
            $heldNodes = $role === RoleName::Ingress ? NativeNodeRoleRelocateInput::heldNodes($target) : [];
            if ($role === RoleName::Ingress && ! app(RoutePublicationHolds::class)->holdRun($operation, $heldNodes)) {
                throw new ResourceOperationException('route.publication_held', 'A Route write holds a Node needed for Ingress relocation. Run the move again once it ends.', 409);
            }

            $native = app(NativeNodeRoleRelocateInput::class);
            $before = $native->before($target, $source, $role);
            // A retry finds the assignment on the target already: an earlier run may have switched private DNS.
            $retry = $assignment->node_id === $target->id;
            $assignment->update(['node_id' => $target->id]);
            $assignment->claimConvergence();
            app(NodeRoleSettings::class)->copyForTransfer($source->id, $target->id, $role);
            if ($role === RoleName::Gateway) {
                app(GrantGatewayRoleAccessAction::class)->execute($target);
            }
            app(NodeRoleRuntimeInput::class)->prepare($target, $assignment);
            $intent = $native->capture($target->refresh(), $source, $assignment, $before, $operation);
            $this->store->change($operation, ['input' => [...$operation->input, 'intent' => $intent,
                '_relocate' => ['assignment_id' => $assignment->id, 'role' => $role->value,
                    'source_node_id' => $source->id, 'target_node_id' => $target->id, 'retry' => $retry]]]);
            if ($elect && ! $rust->bind($operation, $target, $source, $heldNodes)) {
                app(SwampDispatch::class)->start($operation);
            }

            return $operation;
        });
    }

    /** @param array<string,mixed> $snapshot
     * @param  array<string,mixed>  $intent
     */
    private function bindRemoval(Operation $operation, array $snapshot, array $intent): void
    {
        $metrics = $snapshot['metrics_fleet'] === null ? null : ValidatedData::object($snapshot['metrics_fleet']);
        $owner = $metrics === null ? $operation->node_id : ValidatedData::integer($metrics['metrics_node_id']);
        $this->store->change($operation, ['input' => [...$operation->input, '_role_remove' => $snapshot, 'intent' => $intent,
            'participant_node_ids' => array_values(array_unique([$operation->node_id,
                ...NodeRolePublicationInput::participants(ValidatedData::object($snapshot['publication'])),
                ...NodeRoleCertificateInput::participants(ValidatedData::object($snapshot['certificates'])),
                ...NodeRoleMetricsInput::participants($metrics)])),
            'metrics_runtime' => $metrics === null ? null : ['$secret' => 'metrics.fleet_runtime', 'id' => $owner],
            'private_bindings' => ['metrics_runtime' => ['owner_node_id' => $owner, 'read_node_ids' => $metrics === null ? [] : [$owner], 'write_node_ids' => []]]]]);
    }

    private function guardMutable(Node $node, RoleName $role, bool $removing = false): void
    {
        if (! $node->exists || $node->status !== LifecycleStatus::Active) {
            throw new NodeRoleValidationException('Roles can be changed only on an active node.');
        }
        if (! ($removing ? $this->roles->removable($role) : $this->roles->definition($role)->mutable)) {
            throw new NodeRoleValidationException("Role [{$role->value}] is protected from generic mutation.");
        }
    }
}
