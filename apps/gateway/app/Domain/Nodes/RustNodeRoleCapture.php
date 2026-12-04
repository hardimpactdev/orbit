<?php

declare(strict_types=1);

namespace App\Domain\Nodes;

use App\Actions\Nodes\AssignRoleAction;
use App\Actions\Nodes\GrantGatewayRoleAccessAction;
use App\Domain\Analytics\AnalyticsRoleSettings;
use App\Domain\Analytics\AnalyticsRoleSettingsRepository;
use App\Domain\Analytics\AnalyticsStorageProcessGuard;
use App\Domain\Analytics\PlausibleProcess;
use App\Domain\Engine\EngineTargetFence;
use App\Domain\Gateway\GatewayServingHost;
use App\Domain\Metrics\MetricsMutationFence;
use App\Domain\Operations\OperationStore;
use App\Domain\Processes\ProcessOwnershipClaim;
use App\Domain\Routes\RouteRemovalGuard;
use App\Domain\Routes\StaleRouterAssignment;
use App\Domain\Shared\LifecycleStatus;
use App\Domain\Shared\ResourceOperationException;
use App\Infrastructure\Caddy\Build\NodeCaddyBuildException;
use App\Infrastructure\Logging\GatewayExceptionStatus;
use App\Models\Node;
use App\Models\NodeRole;
use App\Models\Operation;
use App\Models\Process;
use App\Support\ValidatedData;
use Illuminate\Database\Eloquent\ModelNotFoundException;
use Illuminate\Support\Facades\DB;

/**
 * Private worker capture for host-backed Node role admissions.
 * Never inserts Operations, emits broadcasts or dispatches Swamp runs.
 */
final readonly class RustNodeRoleCapture
{
    private const int PlaceholderOperationId = 999_999_999;

    public function __construct(
        private AssignRoleAction $assign,
        private RoleRegistry $roles,
        private AnalyticsRoleSettingsRepository $analytics,
        private AnalyticsStorageProcessGuard $analyticsStorage,
        private RouteRemovalGuard $routes,
    ) {}

    /**
     * @param  array<string, mixed>  $request
     * @return array<string, mixed>
     */
    public function capture(array $request): array
    {
        $action = ValidatedData::string($request['action'] ?? '');
        $roleValue = ValidatedData::string($request['role'] ?? '');
        $role = RoleName::tryFrom($roleValue);
        if ($role === null) {
            return $this->error(422, 'validation.failed', 'The request data is invalid.', ['role' => ['The selected role is invalid.']]);
        }

        try {
            return match ($action) {
                'add' => $this->captureAdd($request, $role),
                'remove' => $this->captureRemove($request, $role),
                'relocate' => $this->captureRelocate($request, $role),
                default => $this->error(400, 'operation.admission_invalid', 'The worker admission request is invalid.', []),
            };
        } catch (ModelNotFoundException) {
            return $this->error(404, 'http.404', 'Resource not found.', []);
        } catch (NodeRoleValidationException $exception) {
            return $this->error(422, 'validation.failed', $exception->getMessage(), $exception->details);
        } catch (RoleAssignmentException $exception) {
            return $this->error(422, 'validation.failed', $exception->getMessage(), ['field' => 'role', 'role' => $role->value]);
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
    private function captureAdd(array $request, RoleName $role): array
    {
        $nodeId = ValidatedData::integer($request['node_id']);
        $converge = (bool) ($request['converge'] ?? false);
        $full = (bool) ($request['full'] ?? false);
        $analyticsInput = null;
        if ($role === RoleName::Analytics && is_array($request['analytics'] ?? null)) {
            $raw = ValidatedData::object($request['analytics']);
            $analyticsInput = new AnalyticsRoleSettings(
                postgresProcessId: ValidatedData::integer($raw['postgres_process_id']),
                clickhouseProcessId: ValidatedData::integer($raw['clickhouse_process_id']),
            );
        }

        return DB::transaction(function () use ($nodeId, $role, $converge, $full, $analyticsInput): array {
            $node = Node::query()->lockForUpdate()->findOrFail($nodeId);
            if ($role === RoleName::Metrics) {
                MetricsMutationFence::assertAvailable();
            }
            if ($role === RoleName::Database && (! is_string($node->wireguard_ip) || $node->wireguard_ip === '')) {
                throw new ResourceOperationException('database.wireguard_ip_missing', 'The database role requires its recorded WireGuard address.', 422);
            }
            if (! app(ManagedNodeEligibility::class)->allows($node)) {
                throw new ResourceOperationException('operation.kind_unavailable', 'Role work requires its exact managed Node worker.', 422);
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
            if ($role === RoleName::Analytics) {
                EngineTargetFence::processesFree(Process::query()->where('owner_type', Node::class)->where('owner_id', $node->id)
                    ->where('name', PlausibleProcess::NAME)->pluck('id')->all());
                app(ProcessOwnershipClaim::class)->forNode($node->id, PlausibleProcess::NAME);
                $analytics = $analyticsInput ?? $this->analytics->find($node);
                if ($analytics === null) {
                    throw new ResourceOperationException('analytics.settings_missing', 'The analytics role requires its storage Processes.', 422);
                }
                $this->analyticsStorage->assert($analytics->postgresProcessId, $analytics->clickhouseProcessId);
                $this->analytics->store($node, $analytics);
            }
            if (Operation::query()->where('lock_key', OperationStore::lockKey('node', $node->id))->exists()) {
                throw new ResourceOperationException('operation.target_busy', 'Another Operation owns this target.', 409);
            }

            $beforePublications = app(NativeNodeRoleRemovalInput::class)->publications($node, $role);
            $recorded = app(NodeConvergePhaseDigest::class)->recorded($node, $full);

            if ($role === RoleName::Gateway) {
                app(GrantGatewayRoleAccessAction::class)->execute($node);
            }
            if (! $converge || $role !== RoleName::Analytics) {
                $provisional = $existing ?? new NodeRole([
                    'node_id' => $node->id,
                    'cluster_id' => $role === RoleName::Ingress ? $node->cluster_id : null,
                    'role' => $role,
                    'status' => LifecycleStatus::Provisioning,
                ]);
                app(NodeRoleRuntimeInput::class)->prepare($node, $provisional);
            }

            $placeholder = new Operation;
            $placeholder->forceFill([
                'id' => self::PlaceholderOperationId,
                'kind' => $converge ? 'node.role_converge' : 'node.role_add',
                'node_id' => $node->id,
                'target_type' => 'node',
                'target_id' => $node->id,
            ]);

            DB::statement('SAVEPOINT rust_role_capture');
            try {
                $assignment = $this->assign->execute($node, $role);
                $created = $assignment->wasRecentlyCreated;
                $created ? $assignment->startFirstAdd() : $assignment->claimConvergence();
                $snapshot = app(NodeRoleDirectInput::class)->capture($node->refresh(), $assignment, $created);
                $nativeInput = app(NativeNodeRoleAddInput::class)->capture($node, $assignment, $snapshot, $beforePublications, $placeholder);
                $nativeInput['intent'] = app(NodeConvergePhaseDigest::class)->stamp($nativeInput['intent'], $recorded);
                $tempAssignmentId = $assignment->id;
            } finally {
                DB::statement('ROLLBACK TO SAVEPOINT rust_role_capture');
                DB::statement('RELEASE SAVEPOINT rust_role_capture');
            }

            // GatewayPrivateDnsState::claim ran inside the savepoint; persist its idempotent claim now.
            $runtimeIntent = ValidatedData::object($nativeInput['intent']['runtime'] ?? []);
            app(GatewayPrivateDnsState::class)->claim($node->id, $runtimeIntent);

            $metrics = $snapshot['metrics_fleet'] === null ? null : ValidatedData::object($snapshot['metrics_fleet']);
            $metricsOwner = $metrics === null ? $node->id : ValidatedData::integer($metrics['metrics_node_id']);
            $runtime = ValidatedData::object($snapshot['runtime'] ?? []);
            $clickhouse = ValidatedData::object($runtime['clickhouse'] ?? []);
            $participants = array_values(array_unique([$node->id,
                ...$nativeInput['participant_node_ids'],
                ...NodeRolePublicationInput::participants(ValidatedData::object($snapshot['publication'])),
                ...NodeRoleCertificateInput::participants(ValidatedData::object($snapshot['certificates'])),
                ...NodeRoleMetricsInput::participants($metrics),
                ...(isset($clickhouse['node_id']) ? [ValidatedData::integer($clickhouse['node_id'])] : [])]));

            return [
                'ok' => true,
                'cluster_id' => $node->cluster_id,
                'temp_assignment_id' => $tempAssignmentId,
                'placeholder_operation_id' => self::PlaceholderOperationId,
                'caddy_config' => $this->caddyConfig(),
                'input' => [
                    'node_id' => $node->id,
                    'role' => $role->value,
                    'converge' => $converge,
                    '_role' => $snapshot,
                    'native_role' => $nativeInput['intent'],
                    'execution_secrets' => $nativeInput['execution_secrets'],
                    'participant_node_ids' => $participants,
                    'metrics_runtime' => $snapshot['metrics_fleet'] === null ? null : ['$secret' => 'metrics.fleet_runtime', 'id' => $metricsOwner],
                    'private_bindings' => ['metrics_runtime' => [
                        'owner_node_id' => $metricsOwner,
                        'read_node_ids' => $snapshot['metrics_fleet'] === null ? [] : [$metricsOwner],
                        'write_node_ids' => [],
                    ]],
                    'secret_hash' => ['$secret' => 'node.agent_secret_hash', 'id' => $node->id],
                    'runtime_material' => ['$secret' => 'node.role_runtime', 'id' => $node->id],
                ],
            ];
        });
    }

    /**
     * @param  array<string, mixed>  $request
     * @return array<string, mixed>
     */
    private function captureRemove(array $request, RoleName $role): array
    {
        $nodeId = ValidatedData::integer($request['node_id']);
        $force = (bool) ($request['force'] ?? false);
        $purgeData = (bool) ($request['purge_data'] ?? false);
        $offline = (bool) ($request['offline'] ?? false);
        if (! $force) {
            throw new NodeRoleValidationException('Use --force to remove this node role.', [
                'field' => 'force', 'reason' => 'destructive_consent_required', 'role' => $role->value,
            ]);
        }

        return DB::transaction(function () use ($nodeId, $role, $purgeData, $offline): array {
            $node = Node::query()->lockForUpdate()->findOrFail($nodeId);
            if ($role === RoleName::Metrics) {
                MetricsMutationFence::assertAvailable();
            }
            if ($role === RoleName::Analytics) {
                EngineTargetFence::processesFree(Process::query()->where('owner_type', Node::class)->where('owner_id', $node->id)
                    ->where('name', PlausibleProcess::NAME)->pluck('id')->all());
            }
            if ($node->status !== LifecycleStatus::Active) {
                throw new NodeRoleValidationException('Roles can be changed only on an active node.');
            }
            if (! $this->roles->removable($role)) {
                throw new NodeRoleValidationException("Role [{$role->value}] is protected from generic mutation.");
            }
            if ($role === RoleName::Swamp) {
                throw new NodeRoleValidationException("Role [{$role->value}] runs this removal's Swamp run, so it can't remove itself.", [
                    'reason' => 'swamp_self_removal', 'role' => $role->value,
                ]);
            }
            if (! app(ManagedNodeEligibility::class)->allows($node)) {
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
            NodeRoleRemoveInput::refuseOffline($offline, false);
            if (Operation::query()->where('lock_key', OperationStore::lockKey('node', $node->id))->exists()) {
                throw new ResourceOperationException('operation.target_busy', 'Another Operation owns this target.', 409);
            }

            if ($assignment->neverTouchedNode()) {
                $runtimeSnapshot = app(NodeRoleRuntimeInput::class)->removal($node, $assignment->role);
                NodeRoleRemovalProjection::recordCleanup([
                    'node_id' => $node->id,
                    'role' => $assignment->role->value,
                    'runtime' => $runtimeSnapshot,
                    'purge_data' => false,
                ]);

                return [
                    'ok' => true,
                    'record_only' => true,
                    'cluster_id' => $assignment->cluster_id,
                    'assignment_id' => $assignment->id,
                    'caddy_config' => $this->caddyConfig(),
                ];
            }

            $native = app(NativeNodeRoleRemovalInput::class);
            $before = $native->publications($node, $role);

            DB::statement('SAVEPOINT rust_role_remove_capture');
            try {
                $assignment->claimRemoval();
                $node->unsetRelation('roles');
                $snapshot = app(NodeRoleRemoveInput::class)->capture($node, $assignment, $purgeData, $offline, false);
                $intent = $native->capture($node, $assignment, $before, purgeData: $purgeData);
            } finally {
                DB::statement('ROLLBACK TO SAVEPOINT rust_role_remove_capture');
                DB::statement('RELEASE SAVEPOINT rust_role_remove_capture');
            }

            $metrics = $snapshot['metrics_fleet'] === null ? null : ValidatedData::object($snapshot['metrics_fleet']);
            $owner = $metrics === null ? $node->id : ValidatedData::integer($metrics['metrics_node_id']);
            $participants = array_values(array_unique([$node->id,
                ...NodeRolePublicationInput::participants(ValidatedData::object($snapshot['publication'])),
                ...NodeRoleCertificateInput::participants(ValidatedData::object($snapshot['certificates'])),
                ...NodeRoleMetricsInput::participants($metrics)]));

            return [
                'ok' => true,
                'record_only' => false,
                'cluster_id' => $assignment->cluster_id,
                'assignment_id' => $assignment->id,
                'caddy_config' => $this->caddyConfig(),
                'input' => [
                    'node_id' => $node->id,
                    'role' => $role->value,
                    'purge_data' => $purgeData,
                    'offline' => $offline,
                    '_role_remove' => $snapshot,
                    'intent' => $intent,
                    'participant_node_ids' => $participants,
                    'metrics_runtime' => $metrics === null ? null : ['$secret' => 'metrics.fleet_runtime', 'id' => $owner],
                    'private_bindings' => ['metrics_runtime' => [
                        'owner_node_id' => $owner,
                        'read_node_ids' => $metrics === null ? [] : [$owner],
                        'write_node_ids' => [],
                    ]],
                ],
            ];
        });
    }

    /**
     * @param  array<string, mixed>  $request
     * @return array<string, mixed>
     */
    private function captureRelocate(array $request, RoleName $role): array
    {
        $nodeId = ValidatedData::integer($request['node_id']);
        $force = (bool) ($request['force'] ?? false);
        $fromId = isset($request['from']) && is_int($request['from']) ? $request['from'] : null;

        return DB::transaction(function () use ($nodeId, $role, $force, $fromId): array {
            $target = Node::query()->lockForUpdate()->findOrFail($nodeId);
            if ($role === RoleName::Metrics) {
                MetricsMutationFence::assertAvailable();
            }
            $from = $fromId === null ? null : Node::query()->find($fromId);
            $prepared = app(NodeRoleRelocateInput::class)->prepare($target, $role, $force, $from);
            if ($target->status !== LifecycleStatus::Active) {
                throw new NodeRoleValidationException('Roles can be changed only on an active node.');
            }
            if (! $this->roles->definition($role)->mutable) {
                throw new NodeRoleValidationException("Role [{$role->value}] is protected from generic mutation.");
            }
            $source = Node::query()->lockForUpdate()->findOrFail($prepared['source']->id);
            $assignment = NodeRole::query()->lockForUpdate()->findOrFail($prepared['assignment']->id);
            $heldNodes = $role === RoleName::Ingress ? NativeNodeRoleRelocateInput::heldNodes($target) : [];
            $elect = $role === RoleName::Ingress && app(RustNodeRoleRelocateAdmission::class)->enabled();

            $native = app(NativeNodeRoleRelocateInput::class);
            $before = $native->before($target, $source, $role);
            $retry = $assignment->node_id === $target->id;

            // Prepare idempotent settings & runtime on the target after all preflight guards succeeded.
            app(NodeRoleSettings::class)->copyForTransfer($source->id, $target->id, $role);
            if ($role === RoleName::Gateway) {
                app(GrantGatewayRoleAccessAction::class)->execute($target);
            }
            $provisional = new NodeRole([
                'node_id' => $target->id,
                'cluster_id' => $assignment->cluster_id,
                'role' => $role,
                'status' => LifecycleStatus::Provisioning,
            ]);
            app(NodeRoleRuntimeInput::class)->prepare($target, $provisional);

            $placeholder = new Operation;
            $placeholder->forceFill([
                'id' => self::PlaceholderOperationId,
                'kind' => 'node.role_relocate',
                'node_id' => $target->id,
                'target_type' => 'node',
                'target_id' => $target->id,
            ]);

            DB::statement('SAVEPOINT rust_role_relocate_capture');
            try {
                $assignment->update(['node_id' => $target->id]);
                $assignment->claimConvergence();
                $intent = $native->capture($target->refresh(), $source, $assignment, $before, $placeholder);
            } finally {
                DB::statement('ROLLBACK TO SAVEPOINT rust_role_relocate_capture');
                DB::statement('RELEASE SAVEPOINT rust_role_relocate_capture');
            }

            return [
                'ok' => true,
                'assignment_id' => $assignment->id,
                'source_node_id' => $source->id,
                'target_node_id' => $target->id,
                'target_address' => $target->wireguard_ip,
                'source_has_router' => NodeRole::query()->where('node_id', $source->id)->where('role', RoleName::Router)->exists(),
                'held_nodes' => $heldNodes,
                'elect' => $elect,
                'placeholder_operation_id' => self::PlaceholderOperationId,
                'caddy_config' => $this->caddyConfig(),
                'input' => [
                    'node_id' => $target->id,
                    'role' => $role->value,
                    'source_node_id' => $source->id,
                    'intent' => $intent,
                    '_relocate' => [
                        'assignment_id' => $assignment->id,
                        'role' => $role->value,
                        'source_node_id' => $source->id,
                        'target_node_id' => $target->id,
                        'retry' => $retry,
                    ],
                ],
            ];
        });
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
